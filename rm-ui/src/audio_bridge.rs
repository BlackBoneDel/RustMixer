//! Bridge between the UI and the `rm-audio` engine (§0.5, §10 Steps 8-9).
//!
//! There is deliberately no COM or WASAPI call in `rm-ui`: this module
//! translates [`rm_audio::types::SessionEvent`] values into channel view models
//! and mirrors fader/mute writes into the engine's shared `AtomicF32` /
//! `AtomicU32` handles. Session discovery itself runs on the COM/MTA thread in
//! `rm-audio`; the UI only drains the bounded channel with `try_recv` on its
//! 20 Hz timer.
//!
//! `mirror_fader` / `mirror_mute` are the write direction: when the user moves
//! a fader the UI stores the value both in its own `ChannelViewModel` and in
//! the engine's [`ChannelState`] atomics, which is what the audio thread reads
//! with `Acquire`.

use crate::app::ChannelViewModel;
use rm_audio::types::{ChannelState, SessionEvent, SessionId};
use std::sync::atomic::Ordering;

/// Converts a [`SessionEvent::Appeared`] into a pending channel view model.
///
/// A brand-new session starts at unity gain, unmuted, on the Monitor Bus and
/// marked `pending` until a profile (if any) is matched in `rm-config`.
// §6.2 exception: read by the unit tests and by the Slint handlers,
// which `cargo clippy` does not analyse.
#[allow(dead_code)]
#[must_use]
pub fn pending_channel_from_event(event: &SessionEvent) -> Option<(SessionId, ChannelViewModel)> {
    match event {
        SessionEvent::Appeared {
            id,
            guid,
            display_name,
            exe_path,
            ..
        } => Some((
            *id,
            ChannelViewModel {
                session_id: Some(*id),
                session_guid: Some(guid.0.clone()),
                name: display_name.clone(),
                volume: 1.0,
                peak_l: 0.0,
                peak_r: 0.0,
                muted: false,
                clipped: false,
                pending: true,
                // §0.10: OBS (`obs64.exe`) is badged and kept off the Stream Bus.
                loop_warning: rm_audio::is_obs_executable(exe_path),
                has_error: false,
                bus: rm_audio::types::BusKind::Monitor,
                exclusive: false,
                plugin_id: String::new(),
                plugin_bypassed: false,
                visible: true,
            },
        )),
        _ => None,
    }
}

/// Mirrors a UI fader move into the engine's shared channel state.
///
/// The write uses `Release` ordering, matching the audio thread's `Acquire`
/// read in `rm_audio::engine` (§3.1). Values are clamped to `0.0..=1.0`.
pub fn mirror_fader(state: &ChannelState, volume: f32) {
    state
        .fader_volume
        .store(volume.clamp(0.0, 1.0), Ordering::Release);
}

/// Mirrors a UI mute toggle into the engine's shared channel state (`1` = muted).
pub fn mirror_mute(state: &ChannelState, muted: bool) {
    state
        .muted
        .store(u32::from(muted), Ordering::Release);
}

/// Mirrors a UI visibility toggle into the engine's shared channel state
/// (`1` = visible in the strip row, `0` = hidden; §3.1 `ChannelState::visible`).
pub fn mirror_visible(state: &ChannelState, visible: bool) {
    state.visible.store(u32::from(visible), Ordering::Release);
}

/// Returns the channel's current visible flag (`1` = visible).
// §6.2 exception: read by the unit tests and by the Slint handlers,
// which `cargo clippy` does not analyse.
#[allow(dead_code)]
#[must_use]
pub fn is_visible(state: &ChannelState) -> bool {
    state.visible.load(Ordering::Acquire) != 0
}

#[cfg(test)]
// Test code relaxes the production lint policy for readability (§6.2 allows
// local `#[allow]` with a justification); tests use `expect` / `unwrap`
// (§4.1 permits them under `#[cfg(test)]`).
#[allow(
    clippy::arithmetic_side_effects,
    clippy::expect_used,
    clippy::missing_docs_in_private_items,
    clippy::panic,
    clippy::unwrap_used
)]
mod tests {
    use super::pending_channel_from_event;
    use rm_audio::types::{BusKind, ChannelProfile, SessionEvent, SessionGuid, SessionId};

    #[test]
    fn appeared_event_becomes_a_pending_channel() {
        let id = SessionId::from_guid_str("spotify.exe");
        let event = SessionEvent::Appeared {
            id,
            guid: SessionGuid("spotify.exe|1|{g}".to_owned()),
            pid: 4242,
            display_name: "Spotify".to_owned(),
            exe_path: r"C:\Program Files\Spotify\Spotify.exe".to_owned(),
        };
        let (event_id, channel) = pending_channel_from_event(&event).expect("channel");
        assert_eq!(event_id, id);
        assert_eq!(channel.name, "Spotify");
        assert!(channel.pending);
        assert_eq!(channel.volume, 1.0);
        assert!(!channel.muted);
        assert_eq!(channel.bus, BusKind::Monitor);
    }

    #[test]
    fn obs_appearance_is_marked_as_a_loop_warning() {
        let id = SessionId::from_guid_str("obs");
        let event = SessionEvent::Appeared {
            id,
            guid: SessionGuid("obs|1|{g}".to_owned()),
            pid: 5,
            display_name: "OBS Studio".to_owned(),
            exe_path: r"C:\Program Files\obs-studio\bin\64bit\obs64.exe".to_owned(),
        };
        let (_id, channel) = pending_channel_from_event(&event).expect("channel");
        assert!(channel.loop_warning);
        assert_eq!(channel.bus, BusKind::Monitor);
    }

    #[test]
    fn fader_and_mute_writes_are_clamped_and_visible_to_the_audio_thread() {
        use super::{is_visible, mirror_fader, mirror_mute};
        use std::sync::atomic::Ordering;
        use rm_audio::types::ChannelState;

        let state = ChannelState::new(
            SessionId::from_guid_str("g"),
            SessionGuid("g".to_owned()),
            7,
            "App",
            "",
            BusKind::Monitor,
        );
        mirror_fader(&state, 0.42);
        assert!((state.fader_volume.load(Ordering::Acquire) - 0.42).abs() < 1e-6);
        mirror_fader(&state, 3.0);
        assert_eq!(state.fader_volume.load(Ordering::Acquire), 1.0);
        mirror_fader(&state, -1.0);
        assert_eq!(state.fader_volume.load(Ordering::Acquire), 0.0);
        mirror_mute(&state, true);
        assert_eq!(state.muted.load(Ordering::Acquire), 1);
        mirror_mute(&state, false);
        assert_eq!(state.muted.load(Ordering::Acquire), 0);
        assert!(is_visible(&state));
    }

    #[test]
    fn non_appeared_events_are_ignored_by_the_bridge() {
        let id = SessionId::from_guid_str("x");
        assert!(pending_channel_from_event(&SessionEvent::Disappeared { id }).is_none());
        assert!(pending_channel_from_event(&SessionEvent::CrashRecovered).is_none());
        assert!(pending_channel_from_event(&SessionEvent::AutoConfigured {
            id,
            profile: ChannelProfile::for_session(SessionGuid("x".to_owned())),
        })
        .is_none());
    }
}
