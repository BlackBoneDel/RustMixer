//! Bridge between the UI and the `rm-audio` engine (§0.5, §10 Steps 8-9).
//!
//! Placeholder for the Product 1 baseline. There is deliberately no COM or
//! WASAPI call in `rm-ui`: when the engine starts exposing live sessions, this
//! module will translate [`rm_audio::types::SessionEvent`] values into
//! [`crate::app::ChannelViewModel`] entries and forward fader/mute changes back
//! to the engine's `AtomicF32` / `AtomicU32` fields.
//!
//! // TODO (rm-ui): connect the SessionEvent receiver and the engine control handles in Step 9 of §10.
//! // handles in Step 9 of §10.

use crate::app::ChannelViewModel;
use rm_audio::types::{SessionEvent, SessionId};

/// Converts a [`SessionEvent::Appeared`] into a pending channel view model.
///
/// A brand-new session starts at unity gain, unmuted, on the Monitor Bus and
/// marked `pending` until a profile (if any) is matched in `rm-config`.
#[must_use]
pub fn pending_channel_from_event(event: &SessionEvent) -> Option<(SessionId, ChannelViewModel)> {
    match event {
        SessionEvent::Appeared {
            id,
            display_name,
            ..
        } => Some((
            *id,
            ChannelViewModel {
                name: display_name.clone(),
                volume: 1.0,
                peak_l: 0.0,
                peak_r: 0.0,
                muted: false,
                clipped: false,
                pending: true,
                loop_warning: false,
                has_error: false,
                bus: rm_audio::types::BusKind::Monitor,
            },
        )),
        _ => None,
    }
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
