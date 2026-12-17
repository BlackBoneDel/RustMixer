//! Application state and the Slint event loop (Product 1 baseline).
//!
//! [`AppState`] owns the UI-side view model: the profile paths, the active
//! [`AppProfile`], the channel list shown in the window and the master bus
//! values. The Slint callbacks delegate to the `&mut self` transition methods
//! on [`AppState`], which keeps the generated UI code separated from the state
//! transitions and makes the transitions testable without a window.
//!
//! The audio bridge (`audio_bridge`) and the profile bridge (`config_bridge`)
//! feed this state in the next steps (§10 Steps 8-9).

use crate::ui::{ChannelModel, MainWindow};
use anyhow::Context;
use parking_lot::Mutex;
use std::sync::atomic::{AtomicU32, Ordering};
use rm_config::types::{BusKind, ChannelProfile, RustMixerPaths};
use rm_config::{
    backup_profile_on_close, load_or_default, prune_on_startup, save_profile, AppProfile,
    ConfigError,
};
use std::path::PathBuf;
use std::sync::Arc;

/// Name of the profile loaded at startup unless a different one is requested.
pub const DEFAULT_PROFILE_NAME: &str = "Default";

/// One channel as presented to the Slint view model.
#[derive(Debug, Clone, PartialEq)]
pub struct ChannelViewModel {
    /// Engine-side session identifier when the channel comes from a live
    /// session (`None` for profile-only entries loaded at startup).
    pub session_id: Option<rm_audio::types::SessionId>,
    /// Name shown on the strip (custom name or process display name).
    pub name: String,
    /// Fader volume, linear 0.0..=1.0.
    pub volume: f32,
    /// Left peak level, linear 0.0..=1.0 (converted to dBFS for display).
    pub peak_l: f32,
    /// Right peak level, linear 0.0..=1.0.
    pub peak_r: f32,
    /// Mute state.
    pub muted: bool,
    /// Clip flag (peak >= -0.1 dBFS within the last 500 ms).
    pub clipped: bool,
    /// True while the channel has not been auto-configured from a profile.
    pub pending: bool,
    /// True when the channel was flagged as a loop risk (`obs64.exe`).
    pub loop_warning: bool,
    /// True when the channel is in an error state.
    pub has_error: bool,
    /// Bus the channel is routed to.
    pub bus: BusKind,
}

impl ChannelViewModel {
    /// Builds a view model from a persisted [`ChannelProfile`].
    #[must_use]
    pub fn from_profile(profile: &ChannelProfile, fallback_name: &str) -> Self {
        let name = profile
            .custom_name
            .clone()
            .unwrap_or_else(|| fallback_name.to_owned());
        Self {
            session_id: None,
            name,
            volume: profile.fader_volume,
            peak_l: 0.0,
            peak_r: 0.0,
            muted: profile.muted,
            clipped: false,
            pending: false,
            loop_warning: false,
            has_error: false,
            bus: profile.bus,
        }
    }
}

/// Set when `set_channels` must be pushed to the window again.
///
/// The 20 Hz refresh timer stays silent in the common case (no channel change)
/// and the timer closure never needs to inspect the channel list.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ChannelsRefresh {
    /// The channel model must be republished during this tick.
    pending: bool,
}

impl ChannelsRefresh {
    /// Creates the flag in the idle state.
    #[must_use]
    pub const fn idle() -> Self {
        Self { pending: false }
    }

    /// Marks the channel model as changed.
    pub const fn mark_dirty(&mut self) {
        self.pending = true;
    }

    /// Consumes the flag, returning `true` once per change.
    pub const fn take(&mut self) -> bool {
        let was_pending = self.pending;
        self.pending = false;
        was_pending
    }
}

/// UI-side application state.
#[derive(Debug)]
pub struct AppState {
    /// Canonical file system paths (`profiles`, `backups`, `logs`).
    pub paths: RustMixerPaths,
    /// Active profile, persisted on clean close.
    pub profile: AppProfile,
    /// Channels in display order (index 0 is leftmost).
    pub channels: Vec<ChannelViewModel>,
    /// Master volume of the Monitor Bus, linear 0.0..=1.0.
    pub master_monitor_vol: f32,
    /// Master volume of the Stream Bus, linear 0.0..=1.0.
    pub master_stream_vol: f32,
    /// Runtime mute of the Monitor Bus (not persisted: the profile schema has
    /// no master mute field).
    pub master_monitor_muted: bool,
    /// Runtime mute of the Stream Bus (not persisted, see above).
    pub master_stream_muted: bool,
    /// Left peak of the Monitor Bus master, linear 0.0..=1.0.
    pub master_monitor_peak_l: f32,
    /// Right peak of the Monitor Bus master, linear 0.0..=1.0.
    pub master_monitor_peak_r: f32,
    /// Left peak of the Stream Bus master, linear 0.0..=1.0.
    pub master_stream_peak_l: f32,
    /// Right peak of the Stream Bus master, linear 0.0..=1.0.
    pub master_stream_peak_r: f32,
    /// Stream Bus availability (runtime-gated on the Windows build, §11.11).
    pub stream_bus_enabled: bool,
    /// Short user-facing status line.
    pub status_text: String,
    /// Engine's shared master Monitor Bus volume (`Some` once the engine is
    /// attached). Written with `Release` so the audio thread reads it with
    /// `Acquire` (§3.1).
    shared_master_monitor_vol: Option<Arc<atomic_float::AtomicF32>>,
    /// Engine's shared master Monitor Bus mute flag (`Some` once attached).
    shared_master_monitor_muted: Option<Arc<AtomicU32>>,
    /// Engine's shared master Stream Bus volume (`Some` once attached).
    shared_master_stream_vol: Option<Arc<atomic_float::AtomicF32>>,
    /// Engine's shared master Stream Bus mute flag (`Some` once attached).
    shared_master_stream_muted: Option<Arc<AtomicU32>>,
}

impl AppState {
    /// Builds the state from `paths`, loading (or defaulting) `profile_name`.
    ///
    /// The backup directories are pruned at startup according to the profile's
    /// [`rm_config::BackupConfig`] (age and file-count limits, §0.8). Pruning
    /// failures are logged and never abort startup.
    ///
    /// # Errors
    ///
    /// Returns the [`ConfigError`] raised by the profile loader when the
    /// profile file exists but cannot be read or parsed. A missing profile is
    /// not an error: a default one is created in memory.
    pub fn new(
        paths: RustMixerPaths,
        profile_name: &str,
        stream_bus_enabled: bool,
    ) -> Result<Self, ConfigError> {
        let profile = load_or_default(&paths, profile_name)?;
        prune_on_startup(&paths, &profile.backup);

        let mut channels: Vec<ChannelViewModel> = profile
            .channels
            .values()
            .map(|channel| ChannelViewModel::from_profile(channel, "Unknown"))
            .collect();
        channels.sort_by(|a, b| a.name.cmp(&b.name));

        Ok(Self {
            paths,
            master_monitor_vol: profile.master_monitor_vol,
            master_stream_vol: profile.master_stream_vol,
            master_monitor_muted: false,
            master_stream_muted: false,
            master_monitor_peak_l: 0.0,
            master_monitor_peak_r: 0.0,
            master_stream_peak_l: 0.0,
            master_stream_peak_r: 0.0,
            profile,
            channels,
            stream_bus_enabled,
            status_text: "ready".to_owned(),
            shared_master_monitor_vol: None,
            shared_master_monitor_muted: None,
            shared_master_stream_vol: None,
            shared_master_stream_muted: None,
        })
    }

    /// Attaches the engine's shared master atomics so UI fader and mute writes
    /// reach the audio thread (§0.5: UI writes `Release`, audio reads `Acquire`).
    pub fn attach_engine(
        &mut self,
        monitor_volume: Arc<atomic_float::AtomicF32>,
        monitor_muted: Arc<AtomicU32>,
        stream_volume: Arc<atomic_float::AtomicF32>,
        stream_muted: Arc<AtomicU32>,
    ) {
        self.shared_master_monitor_vol = Some(monitor_volume);
        self.shared_master_monitor_muted = Some(monitor_muted);
        self.shared_master_stream_vol = Some(stream_volume);
        self.shared_master_stream_muted = Some(stream_muted);
    }

    /// Sets the fader of the channel at `index`, clamping to 0.0..=1.0.
    ///
    /// Returns `false` when `index` is out of range (nothing is changed).
    pub fn set_channel_volume(&mut self, index: usize, volume: f32) -> bool {
        let clamped = volume.clamp(0.0, 1.0);
        let Some(channel) = self.channels.get_mut(index) else {
            return false;
        };
        channel.volume = clamped;
        true
    }

    /// Toggles the mute state of the channel at `index`.
    ///
    /// Returns `false` when `index` is out of range.
    pub fn toggle_channel_mute(&mut self, index: usize) -> bool {
        let Some(channel) = self.channels.get_mut(index) else {
            return false;
        };
        channel.muted = !channel.muted;
        true
    }

    /// Sets the master volume of `bus` (`"Monitor"` or `"Stream"`), clamped.
    ///
    /// Returns `false` for an unknown bus name.
    pub fn set_master_volume(&mut self, bus: &str, volume: f32) -> bool {
        let clamped = volume.clamp(0.0, 1.0);
        match bus {
            "Monitor" => {
                self.master_monitor_vol = clamped;
                if let Some(shared) = &self.shared_master_monitor_vol {
                    shared.store(clamped, Ordering::Release);
                }
                true
            }
            "Stream" => {
                self.master_stream_vol = clamped;
                if let Some(shared) = &self.shared_master_stream_vol {
                    shared.store(clamped, Ordering::Release);
                }
                true
            }
            _ => false,
        }
    }

    /// Toggles the master mute state of `bus` (`"Monitor"` or `"Stream"`).
    ///
    /// Returns `false` for an unknown bus name.
    pub fn toggle_master_mute(&mut self, bus: &str) -> bool {
        match bus {
            "Monitor" => {
                self.master_monitor_muted = !self.master_monitor_muted;
                if let Some(shared) = &self.shared_master_monitor_muted {
                    shared.store(u32::from(self.master_monitor_muted), Ordering::Release);
                }
                true
            }
            "Stream" => {
                self.master_stream_muted = !self.master_stream_muted;
                if let Some(shared) = &self.shared_master_stream_muted {
                    shared.store(u32::from(self.master_stream_muted), Ordering::Release);
                }
                true
            }
            _ => false,
        }
    }

    /// Returns the display label of the Monitor Bus device.
    #[must_use]
    pub fn monitor_device_label(&self) -> String {
        self.profile
            .monitor_device_id
            .clone()
            .unwrap_or_else(|| "(system default)".to_owned())
    }

    /// Returns the display label of the Stream Bus device.
    #[must_use]
    pub fn stream_device_label(&self) -> String {
        self.profile
            .stream_device_id
            .clone()
            .unwrap_or_else(|| "(not configured)".to_owned())
    }

    /// Converts the channel list into the Slint model.
    #[must_use]
    pub fn channel_model(&self) -> Vec<ChannelModel> {
        self.channels
            .iter()
            .map(|channel| ChannelModel {
                name: channel.name.as_str().into(),
                volume: channel.volume,
                peak_l: channel.peak_l,
                peak_r: channel.peak_r,
                muted: channel.muted,
                clipped: channel.clipped,
                pending: channel.pending,
                loop_warning: channel.loop_warning,
                has_error: channel.has_error,
            })
            .collect()
    }

    /// Republishes the meter values and master levels to the window.
    ///
    /// Called on the 20 Hz UI refresh timer. The audio thread writes the
    /// `AtomicF32` meters without notifying the UI, so this is where the UI
    /// picks them up (`refresh_channels` republishes the channel model only
    /// when the channel list actually changed).
    pub fn refresh_meters(&self, ui: &MainWindow, refresh_channels: bool) {
        ui.set_master_monitor_peak_l(self.master_monitor_peak_l);
        ui.set_master_monitor_peak_r(self.master_monitor_peak_r);
        ui.set_master_stream_peak_l(self.master_stream_peak_l);
        ui.set_master_stream_peak_r(self.master_stream_peak_r);
        if refresh_channels {
            ui.set_channels(slint::ModelRc::new(slint::VecModel::from(
                self.channel_model(),
            )));
        }
    }

    /// Copies the whole view state into the Slint window properties.
    pub fn sync_to_window(&self, ui: &MainWindow) {
        ui.set_monitor_device(self.monitor_device_label().as_str().into());
        ui.set_stream_device(self.stream_device_label().as_str().into());
        ui.set_stream_bus_enabled(self.stream_bus_enabled);
        ui.set_status_text(self.status_text.as_str().into());
        ui.set_master_monitor_volume(self.master_monitor_vol);
        ui.set_master_monitor_muted(self.master_monitor_muted);
        ui.set_master_stream_volume(self.master_stream_vol);
        ui.set_master_stream_muted(self.master_stream_muted);
        ui.set_master_monitor_peak_l(self.master_monitor_peak_l);
        ui.set_master_monitor_peak_r(self.master_monitor_peak_r);
        ui.set_master_stream_peak_l(self.master_stream_peak_l);
        ui.set_master_stream_peak_r(self.master_stream_peak_r);
        ui.set_channels(slint::ModelRc::new(slint::VecModel::from(
            self.channel_model(),
        )));
    }

    /// Applies one [`rm_audio::types::SessionEvent`] from the engine's bounded
    /// `SessionEvent` channel to the UI state.
    ///
    /// Returns `true` when the channel list changed and the window must be
    /// republished. Events that do not imply a channel change return `false`.
    /// `Appeared` adds a pending channel (deduplicated by `SessionId` via the
    /// order in which events arrive); `Disappeared` removes it; the remaining
    /// variants only update the status line.
    pub fn apply_session_event(&mut self, event: &rm_audio::types::SessionEvent) -> bool {
        use rm_audio::types::SessionEvent;
        match event {
            SessionEvent::Appeared {
                id,
                display_name,
                exe_path,
                ..
            } => {
                if self.channels.iter().any(|c| c.session_id == Some(*id)) {
                    return false;
                }
                let loop_warning = rm_audio::is_obs_executable(exe_path);
                self.channels.push(ChannelViewModel {
                    session_id: Some(*id),
                    name: display_name.clone(),
                    volume: 1.0,
                    peak_l: 0.0,
                    peak_r: 0.0,
                    muted: false,
                    clipped: false,
                    pending: true,
                    loop_warning,
                    has_error: false,
                    bus: BusKind::Monitor,
                });
                self.status_text = format!("new session: {display_name}");
                true
            }
            SessionEvent::Disappeared { id } => {
                let before = self.channels.len();
                self.channels.retain(|c| c.session_id != Some(*id));
                self.channels.len() != before
            }
            SessionEvent::ObsLoopWarning { .. } => {
                self.status_text = "OBS detected: loop warning".to_owned();
                false
            }
            SessionEvent::SessionError { message, .. } => {
                self.status_text = format!("session error: {message}");
                false
            }
            SessionEvent::CrashRecovered => {
                self.status_text = "recovered from crash".to_owned();
                false
            }
            SessionEvent::DefaultDeviceChanged { .. } => {
                self.status_text = "default output device changed".to_owned();
                false
            }
            SessionEvent::AutoConfigured { .. } => false,
        }
    }

    /// Persists the active profile and writes the session backup on a clean
    /// close (§0.8, §0.9: "clean close keeps volumes as they are").
    ///
    /// # Errors
    ///
    /// Returns the [`ConfigError`] raised by the profile writer.
    pub fn save_on_close(&self) -> Result<PathBuf, ConfigError> {
        if self.profile.backup.auto_backup_on_close {
            backup_profile_on_close(&self.paths, &self.profile, std::time::SystemTime::now())?;
        }
        save_profile(&self.paths, &self.profile)
    }
}

/// Wires every Slint callback of `ui` to the shared [`AppState`].
///
/// All callbacks are synchronous and lock a `parking_lot::Mutex` (no poisoning,
/// no blocking I/O). No callback can panic (§4.6): every index conversion is
/// fallible and every bus name is validated.
pub fn wire_callbacks(ui: &MainWindow, state: Arc<Mutex<AppState>>) {
    let weak_ui = ui.as_weak();

    ui.on_channel_volume_changed({
        let ui = weak_ui.clone();
        let state = Arc::clone(&state);
        move |index, volume| {
            let Some(ui) = ui.upgrade() else {
                return;
            };
            let Ok(idx) = usize::try_from(index) else {
                return;
            };
            let mut state = state.lock();
            if state.set_channel_volume(idx, volume) {
                ui.set_channels(slint::ModelRc::new(slint::VecModel::from(
                    state.channel_model(),
                )));
            }
        }
    });

    ui.on_channel_mute_toggled({
        let ui = weak_ui.clone();
        let state = Arc::clone(&state);
        move |index| {
            let Some(ui) = ui.upgrade() else {
                return;
            };
            let Ok(idx) = usize::try_from(index) else {
                return;
            };
            let mut state = state.lock();
            if state.toggle_channel_mute(idx) {
                ui.set_channels(slint::ModelRc::new(slint::VecModel::from(
                    state.channel_model(),
                )));
            }
        }
    });

    ui.on_master_volume_changed({
        let ui = weak_ui.clone();
        let state = Arc::clone(&state);
        move |bus, volume| {
            let Some(ui) = ui.upgrade() else {
                return;
            };
            let mut state = state.lock();
            if state.set_master_volume(bus.as_str(), volume) {
                ui.set_master_monitor_volume(state.master_monitor_vol);
                ui.set_master_stream_volume(state.master_stream_vol);
            }
        }
    });

    ui.on_master_mute_toggled({
        let ui = weak_ui.clone();
        let state = Arc::clone(&state);
        move |bus| {
            let Some(ui) = ui.upgrade() else {
                return;
            };
            let mut state = state.lock();
            if state.toggle_master_mute(bus.as_str()) {
                ui.set_master_monitor_muted(state.master_monitor_muted);
                ui.set_master_stream_muted(state.master_stream_muted);
            }
        }
    });

    ui.on_quit_requested({
        let ui = weak_ui;
        let state = Arc::clone(&state);
        move || {
            let Some(ui) = ui.upgrade() else {
                return;
            };
            let save_result = state.lock().save_on_close();
            if let Err(error) = save_result {
                tracing::error!(%error, "failed to save profile on close");
            }
            let _ = ui.hide();
        }
    });
}

/// Resolves the default [`RustMixerPaths`] from `%LOCALAPPDATA%`.
///
/// # Errors
///
/// Returns an error when the `LOCALAPPDATA` environment variable is not set.
pub fn default_paths() -> anyhow::Result<RustMixerPaths> {
    RustMixerPaths::from_env().context("resolving %LOCALAPPDATA%\\RustMixer")
}

#[cfg(test)]
// Test code relaxes the production lint policy for readability (§6.2 allows
// local `#[allow]` with a justification); tests use `expect` / `unwrap`
// (§4.1 permits them under `#[cfg(test)]`) and do arithmetic on small values.
#[allow(
    clippy::arithmetic_side_effects,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::missing_docs_in_private_items,
    clippy::panic,
    clippy::unwrap_used
)]
mod tests {
    use super::{AppState, ChannelViewModel, DEFAULT_PROFILE_NAME};
    use rm_config::types::{BusKind, ChannelProfile, RustMixerPaths, SessionGuid};

    /// A fresh, unique scratch directory under the system temp directory.
    fn temp_root(tag: &str) -> std::path::PathBuf {
        let unique = format!(
            "rm-ui-app-test-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos())
        );
        let root = std::env::temp_dir().join(unique);
        std::fs::create_dir_all(&root).expect("create temp root");
        root
    }

    #[test]
    fn fresh_state_uses_defaults() {
        let root = temp_root("fresh");
        let paths = RustMixerPaths::under(&root);
        let state = AppState::new(paths, DEFAULT_PROFILE_NAME, true).expect("state");
        assert_eq!(state.profile.name, DEFAULT_PROFILE_NAME);
        assert_eq!(state.master_monitor_vol, 1.0);
        assert_eq!(state.master_stream_vol, 1.0);
        assert!(!state.master_monitor_muted);
        assert!(state.channels.is_empty());
        assert!(state.stream_bus_enabled);
        assert_eq!(state.monitor_device_label(), "(system default)");
        assert_eq!(state.stream_device_label(), "(not configured)");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn channels_sort_by_display_name() {
        let root = temp_root("sort");
        let paths = RustMixerPaths::under(&root);
        let mut profile = rm_config::AppProfile {
            name: DEFAULT_PROFILE_NAME.to_owned(),
            ..rm_config::AppProfile::default()
        };
        for (guid, name) in [("g1", "Zed"), ("g2", "Alpha"), ("g3", "Mid")] {
            let mut channel = ChannelProfile::for_session(SessionGuid(guid.to_owned()));
            channel.custom_name = Some(name.to_owned());
            profile.channels.insert(guid.to_owned(), channel);
        }
        rm_config::save_profile(&paths, &profile).expect("save");

        let state = AppState::new(paths, DEFAULT_PROFILE_NAME, false).expect("state");
        let names: Vec<&str> = state.channels.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names, vec!["Alpha", "Mid", "Zed"]);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn channel_transitions_clamp_and_report_out_of_range() {
        let root = temp_root("transitions");
        let paths = RustMixerPaths::under(&root);
        let mut state = AppState::new(paths, DEFAULT_PROFILE_NAME, true).expect("state");
        state.channels.push(ChannelViewModel {
            name: "Spotify".to_owned(),
            volume: 1.0,
            peak_l: 0.0,
            peak_r: 0.0,
            muted: false,
            clipped: false,
            pending: false,
            loop_warning: false,
            has_error: false,
            bus: BusKind::Monitor,
        });

        assert!(state.set_channel_volume(0, 0.25));
        assert_eq!(state.channels[0].volume, 0.25);
        assert!(state.set_channel_volume(0, 5.0));
        assert_eq!(state.channels[0].volume, 1.0);
        assert!(state.set_channel_volume(0, -3.0));
        assert_eq!(state.channels[0].volume, 0.0);
        // Out of range: no panic, no change.
        assert!(!state.set_channel_volume(1, 0.5));
        assert!(!state.set_channel_volume(usize::MAX, 0.5));

        assert!(state.toggle_channel_mute(0));
        assert!(state.channels[0].muted);
        assert!(state.toggle_channel_mute(0));
        assert!(!state.channels[0].muted);
        assert!(!state.toggle_channel_mute(9));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn master_volume_accepts_only_known_buses() {
        let root = temp_root("master");
        let paths = RustMixerPaths::under(&root);
        let mut state = AppState::new(paths, DEFAULT_PROFILE_NAME, true).expect("state");
        assert!(state.set_master_volume("Monitor", 0.3));
        assert_eq!(state.master_monitor_vol, 0.3);
        assert!(state.set_master_volume("Stream", 2.0));
        assert_eq!(state.master_stream_vol, 1.0);
        assert!(!state.set_master_volume("Rear", 0.5));
        assert!(state.toggle_master_mute("Monitor"));
        assert!(state.master_monitor_muted);
        assert!(!state.master_stream_muted);
        assert!(state.toggle_master_mute("Stream"));
        assert!(state.master_stream_muted);
        assert!(!state.toggle_master_mute("Rear"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn save_on_close_writes_profile_and_backup_snapshot() {
        let root = temp_root("close");
        let paths = RustMixerPaths::under(&root);
        let state = AppState::new(paths.clone(), DEFAULT_PROFILE_NAME, true).expect("state");
        let saved = state.save_on_close().expect("save");
        assert_eq!(saved, paths.profiles.join("Default.toml"));
        assert!(saved.exists());
        let backups = std::fs::read_dir(&paths.backup_sessions)
            .expect("read backups")
            .filter_map(Result::ok)
            .count();
        assert_eq!(backups, 1);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn save_on_close_skips_backup_when_disabled() {
        let root = temp_root("close-nobackup");
        let paths = RustMixerPaths::under(&root);
        let mut state = AppState::new(paths.clone(), DEFAULT_PROFILE_NAME, true).expect("state");
        state.profile.backup.auto_backup_on_close = false;
        let saved = state.save_on_close().expect("save");
        assert!(saved.exists());
        assert!(!paths.backup_sessions.exists());
        let _ = std::fs::remove_dir_all(&root);
    }
}
