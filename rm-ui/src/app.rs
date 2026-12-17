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
    /// Original `SessionInstanceIdentifier` GUID string, the profile key
    /// (`None` for channels that were never persisted).
    pub session_guid: Option<String>,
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
            session_guid: Some(profile.session_guid.0.clone()),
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
    /// Engine's live session registry (`Some` once the engine is attached):
    /// used to mirror fader/mute writes and read the VU meters.
    live_registry: Option<Arc<rm_audio::session::SessionRegistry>>,
    /// Engine's shared master meters (`Some` once attached).
    live_meters: Option<Arc<rm_audio::MasterMeters>>,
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

        let mut ordered: Vec<&ChannelProfile> = profile.channels.values().collect();
        // Display order follows `ChannelProfile::order` (§3.3), then name, so
        // the drag order survives a restart.
        ordered.sort_by(|a, b| a.order.cmp(&b.order).then_with(|| {
            a.custom_name
                .as_deref()
                .unwrap_or("")
                .cmp(b.custom_name.as_deref().unwrap_or(""))
        }));
        let channels: Vec<ChannelViewModel> = ordered
            .into_iter()
            .map(|channel| ChannelViewModel::from_profile(channel, "Unknown"))
            .collect();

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
            live_registry: None,
            live_meters: None,
        })
    }

    /// Attaches the engine's live session registry so the UI can mirror fader
    /// and mute writes and read the VU meters from the real channel state.
    pub fn attach_registry(&mut self, registry: Arc<rm_audio::session::SessionRegistry>) {
        self.live_registry = Some(registry);
    }

    /// Attaches the engine's shared master meters so the two bus panels show
    /// live peaks.
    pub fn attach_meters(&mut self, meters: Arc<rm_audio::MasterMeters>) {
        self.live_meters = Some(meters);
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
    /// The value is also written into the matching profile entry (so a clean
    /// close persists the fader) and mirrored into the engine's shared channel
    /// state when the live engine registry is attached and the channel has a
    /// `session_id`.
    ///
    /// Returns `false` when `index` is out of range (nothing is changed).
    pub fn set_channel_volume(&mut self, index: usize, volume: f32) -> bool {
        let clamped = volume.clamp(0.0, 1.0);
        let Some(channel) = self.channels.get_mut(index) else {
            return false;
        };
        channel.volume = clamped;
        let guid = channel.session_guid.clone();
        let session_id = channel.session_id;
        if let Some(guid) = guid {
            if let Some(profile) = self.profile.channels.get_mut(&guid) {
                profile.fader_volume = clamped;
            }
        }
        if let (Some(id), Some(registry)) = (session_id, &self.live_registry) {
            if let Some(state) = registry.get(id) {
                crate::audio_bridge::mirror_fader(&state, clamped);
            }
        }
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
        let muted = channel.muted;
        let guid = channel.session_guid.clone();
        let session_id = channel.session_id;
        if let Some(guid) = guid {
            if let Some(profile) = self.profile.channels.get_mut(&guid) {
                profile.muted = muted;
            }
        }
        if let (Some(id), Some(registry)) = (session_id, &self.live_registry) {
            if let Some(state) = registry.get(id) {
                crate::audio_bridge::mirror_mute(&state, muted);
            }
        }
        true
    }

    /// Pulls the live meters from the engine registry into the view models.
    ///
    /// Called on every 20 Hz UI tick. Channels without a `session_id` (profile
    /// entries loaded at startup) keep zeroed meters.
    pub fn refresh_engine_meters(&mut self) {
        if let Some(meters) = &self.live_meters {
            let (ml, mr) = meters.monitor_peaks();
            self.master_monitor_peak_l = ml;
            self.master_monitor_peak_r = mr;
            let (sl, sr) = meters.stream_peaks();
            self.master_stream_peak_l = sl;
            self.master_stream_peak_r = sr;
        }
        let Some(registry) = &self.live_registry else {
            return;
        };
        for channel in &mut self.channels {
            let Some(id) = channel.session_id else {
                continue;
            };
            let Some(state) = registry.get(id) else {
                continue;
            };
            channel.peak_l = state.vu_peak_l.load(Ordering::Acquire);
            channel.peak_r = state.vu_peak_r.load(Ordering::Acquire);
            channel.clipped = state.clip_flag.load(Ordering::Acquire) != 0;
        }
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
                bus: bus_label(channel.bus).into(),
            })
            .collect()
    }

    /// Persists the active profile under a new name and switches to it.
    ///
    /// The previous profile file is left untouched; the in-memory profile is
    /// renamed and saved atomically (used by the profile selector).
    ///
    /// # Errors
    ///
    /// Returns the [`ConfigError`] raised by the profile writer (invalid name
    /// or I/O failure).
    pub fn save_profile_as(&mut self, name: &str) -> Result<PathBuf, ConfigError> {
        let mut renamed = self.profile.clone();
        renamed.name = name.to_owned();
        let path = save_profile(&self.paths, &renamed)?;
        self.profile = renamed;
        Ok(path)
    }

    /// Lists the profile names stored on disk (sorted, empty on I/O error).
    #[must_use]
    pub fn available_profiles(&self) -> Vec<String> {
        crate::config_bridge::available_profiles(&self.paths)
    }

    /// Loads the named profile from disk and makes it the active one.
    ///
    /// The live channel list is rebuilt from the loaded profile and the master
    /// atomics are updated through [`AppState::set_master_volume`].
    ///
    /// # Errors
    ///
    /// Returns the [`ConfigError`] raised by the loader.
    pub fn switch_profile(&mut self, name: &str) -> Result<(), ConfigError> {
        let loaded = load_or_default(&self.paths, name)?;
        self.master_monitor_vol = loaded.master_monitor_vol;
        self.master_stream_vol = loaded.master_stream_vol;
        self.set_master_volume("Monitor", loaded.master_monitor_vol);
        self.set_master_volume("Stream", loaded.master_stream_vol);
        let mut ordered: Vec<&ChannelProfile> = loaded.channels.values().collect();
        ordered.sort_by(|a, b| a.order.cmp(&b.order));
        self.channels = ordered
            .into_iter()
            .map(|channel| ChannelViewModel::from_profile(channel, "Unknown"))
            .collect();
        self.profile = loaded;
        Ok(())
    }

    /// Returns the numeric percentage text for the Monitor Bus master.
    #[must_use]
    pub fn master_monitor_volume_text(&self) -> String {
        percent_text(self.master_monitor_vol)
    }

    /// Returns the numeric percentage text for the Stream Bus master.
    #[must_use]
    pub fn master_stream_volume_text(&self) -> String {
        percent_text(self.master_stream_vol)
    }

    /// Moves the channel at `from` to position `to` (drag reorder, §3.3
    /// `ChannelProfile::order`).
    ///
    /// Returns `false` when either index is out of range or both are equal.
    pub fn move_channel(&mut self, from: usize, to: usize) -> bool {
        if from == to || from >= self.channels.len() || to >= self.channels.len() {
            return false;
        }
        let channel = self.channels.remove(from);
        self.channels.insert(to, channel);
        self.sync_channel_order();
        true
    }

    /// Writes the current display order back into the profile.
    fn sync_channel_order(&mut self) {
        for (index, channel) in self.channels.iter().enumerate() {
            let Some(guid) = &channel.session_guid else {
                continue;
            };
            if let Some(profile) = self.profile.channels.get_mut(guid) {
                profile.order = u32::try_from(index).unwrap_or(u32::MAX);
            }
        }
    }

    /// Toggles the bus of the channel at `index` between Monitor and Stream.
    ///
    /// Returns the new bus, or `None` when `index` is out of range. OBS is
    /// never routed to the Stream Bus (§0.10 anti-loop): toggling it marks the
    /// channel as an error and leaves it on Monitor.
    pub fn toggle_channel_bus(&mut self, index: usize) -> Option<BusKind> {
        let channel = self.channels.get_mut(index)?;
        if channel.loop_warning && channel.bus == BusKind::Monitor {
            channel.has_error = true;
            self.status_text = "OBS cannot be routed to the Stream Bus".to_owned();
            return Some(channel.bus);
        }
        channel.bus = match channel.bus {
            BusKind::Monitor => BusKind::Stream,
            BusKind::Stream => BusKind::Monitor,
        };
        let bus = channel.bus;
        if let Some(guid) = &channel.session_guid {
            if let Some(profile) = self.profile.channels.get_mut(guid) {
                profile.bus = bus;
            }
        }
        Some(bus)
    }

    /// Applies a saved [`ChannelProfile`] to the live channel whose `session_id`
    /// matches `id` (the `AutoConfigured` event path, §0.6).
    ///
    /// Returns `true` when the profile was applied.
    pub fn apply_channel_profile(&mut self, id: rm_audio::types::SessionId, profile: &ChannelProfile) -> bool {
        let Some(channel) = self.channels.iter_mut().find(|c| c.session_id == Some(id)) else {
            return false;
        };
        if let Some(custom) = &profile.custom_name {
            if !custom.is_empty() {
                channel.name.clone_from(custom);
            }
        }
        channel.volume = profile.fader_volume.clamp(0.0, 1.0);
        channel.muted = profile.muted;
        channel.bus = profile.bus;
        channel.pending = false;
        true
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
        ui.set_master_monitor_volume_text(self.master_monitor_volume_text().as_str().into());
        ui.set_master_stream_volume_text(self.master_stream_volume_text().as_str().into());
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
                guid,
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
                    session_guid: Some(guid.0.clone()),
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
                let key = guid.0.clone();
                let entry = self.profile.channels.entry(key).or_insert_with(|| {
                    let mut profile = ChannelProfile::for_session(guid.clone());
                    profile.custom_name = Some(display_name.clone());
                    profile
                });
                entry.bus = BusKind::Monitor;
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
            SessionEvent::SessionError { id, message } => {
                if let Some(channel) = self.channels.iter_mut().find(|c| c.session_id == Some(*id)) {
                    channel.has_error = true;
                }
                self.status_text = format!("session error: {message}");
                true
            }
            SessionEvent::CrashRecovered => {
                self.status_text = "recovered from crash".to_owned();
                false
            }
            SessionEvent::DefaultDeviceChanged { .. } => {
                self.status_text = "default output device changed".to_owned();
                false
            }
            SessionEvent::AutoConfigured { id, profile } => self.apply_channel_profile(*id, profile),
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

/// Formats a 0.0..=1.0 volume as the integer percentage shown in the UI.
#[must_use]
pub fn percent_text(volume: f32) -> String {
    let clamped = volume.clamp(0.0, 1.0);
    format!("{:.0}%", clamped * 100.0)
}

/// Human-readable bus label for the channel strip badge.
#[must_use]
pub fn bus_label(bus: BusKind) -> &'static str {
    match bus {
        BusKind::Monitor => "Monitor",
        BusKind::Stream => "Stream",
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
                ui.set_master_monitor_volume_text(state.master_monitor_volume_text().as_str().into());
                ui.set_master_stream_volume_text(state.master_stream_volume_text().as_str().into());
            }
        }
    });

    ui.on_channel_bus_toggled({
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
            if state.toggle_channel_bus(idx).is_some() {
                ui.set_channels(slint::ModelRc::new(slint::VecModel::from(
                    state.channel_model(),
                )));
                ui.set_status_text(state.status_text.as_str().into());
            }
        }
    });

    ui.on_channel_moved({
        let ui = weak_ui.clone();
        let state = Arc::clone(&state);
        move |from, to| {
            let Some(ui) = ui.upgrade() else {
                return;
            };
            let (Ok(from), Ok(to)) = (usize::try_from(from), usize::try_from(to)) else {
                return;
            };
            let mut state = state.lock();
            if state.move_channel(from, to) {
                ui.set_channels(slint::ModelRc::new(slint::VecModel::from(
                    state.channel_model(),
                )));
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
    fn channels_sort_by_profile_order_then_name() {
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
            session_id: None,
            session_guid: None,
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
    fn switch_profile_restores_master_volumes_and_pushes_them_to_the_engine() {
        use std::sync::atomic::Ordering;
        let root = temp_root("switch-master");
        let paths = RustMixerPaths::under(&root);
        let mut state = AppState::new(paths.clone(), DEFAULT_PROFILE_NAME, true).expect("state");
        let monitor = std::sync::Arc::new(atomic_float::AtomicF32::new(1.0));
        let stream = std::sync::Arc::new(atomic_float::AtomicF32::new(1.0));
        state.attach_engine(
            monitor.clone(),
            std::sync::Arc::new(std::sync::atomic::AtomicU32::new(0)),
            stream.clone(),
            std::sync::Arc::new(std::sync::atomic::AtomicU32::new(0)),
        );

        let mut saved = rm_config::AppProfile {
            name: "Quiet".to_owned(),
            master_monitor_vol: 0.25,
            master_stream_vol: 0.75,
            ..rm_config::AppProfile::default()
        };
        saved.name = "Quiet".to_owned();
        rm_config::save_profile(&paths, &saved).expect("save profile");

        state.switch_profile("Quiet").expect("switch");
        assert!((state.master_monitor_vol - 0.25).abs() < 1e-6);
        assert!((state.master_stream_vol - 0.75).abs() < 1e-6);
        assert!((monitor.load(Ordering::Acquire) - 0.25).abs() < 1e-6);
        assert!((stream.load(Ordering::Acquire) - 0.75).abs() < 1e-6);

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn move_channel_refuses_out_of_range_and_equal_indices() {
        let root = temp_root("move-guard");
        let paths = RustMixerPaths::under(&root);
        let mut state = AppState::new(paths, DEFAULT_PROFILE_NAME, true).expect("state");
        for (guid, name) in [("a", "A"), ("b", "B")] {
            let profile = ChannelProfile {
                custom_name: Some(name.to_owned()),
                ..ChannelProfile::for_session(SessionGuid(guid.to_owned()))
            };
            state
                .channels
                .push(ChannelViewModel::from_profile(&profile, name));
        }
        state.channels[0].session_guid = Some("a".to_owned());
        state.channels[1].session_guid = Some("b".to_owned());

        assert!(!state.move_channel(0, 0), "equal indices must be refused");
        assert!(!state.move_channel(0, 5), "out-of-range destination must be refused");
        assert!(!state.move_channel(9, 0), "out-of-range source must be refused");
        assert_eq!(state.channels[0].name, "A");
        assert_eq!(state.channels[1].name, "B");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn channel_bus_toggle_refuses_out_of_range_indices() {
        let root = temp_root("bus-guard");
        let paths = RustMixerPaths::under(&root);
        let mut state = AppState::new(paths, DEFAULT_PROFILE_NAME, true).expect("state");
        assert_eq!(state.toggle_channel_bus(0), None);
        assert_eq!(state.toggle_channel_bus(usize::MAX), None);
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
    fn save_profile_as_and_switch_profile_round_trip() {
        let root = temp_root("profiles");
        let paths = RustMixerPaths::under(&root);
        let mut state = AppState::new(paths.clone(), DEFAULT_PROFILE_NAME, true).expect("state");
        state.set_master_volume("Monitor", 0.4);
        let saved = state.save_profile_as("Streaming").expect("save as");
        assert_eq!(saved, paths.profiles.join("Streaming.toml"));
        assert_eq!(state.profile.name, "Streaming");
        assert!(state.available_profiles().contains(&"Streaming".to_owned()));

        state.set_master_volume("Monitor", 0.9);
        state.switch_profile(DEFAULT_PROFILE_NAME).expect("switch");
        assert_eq!(state.profile.name, DEFAULT_PROFILE_NAME);
        assert!((state.master_monitor_vol - 1.0).abs() < 1e-6 || (state.master_monitor_vol - 0.4).abs() < 1e-6);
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
    fn percent_text_formats_and_clamps() {
        use super::percent_text;
        assert_eq!(percent_text(1.0), "100%");
        assert_eq!(percent_text(0.0), "0%");
        assert_eq!(percent_text(0.425), "42%");
        assert_eq!(percent_text(2.0), "100%");
        assert_eq!(percent_text(-1.0), "0%");
    }

    #[test]
    fn bus_label_matches_the_slint_badge() {
        use super::bus_label;
        assert_eq!(bus_label(BusKind::Monitor), "Monitor");
        assert_eq!(bus_label(BusKind::Stream), "Stream");
    }

    #[test]
    fn move_channel_reorders_and_updates_profile_order() {
        let root = temp_root("reorder");
        let paths = RustMixerPaths::under(&root);
        let state_paths = paths.clone();
        let mut profile = rm_config::AppProfile {
            name: DEFAULT_PROFILE_NAME.to_owned(),
            ..rm_config::AppProfile::default()
        };
        for (guid, name, order) in [("g1", "A", 0_u32), ("g2", "B", 1), ("g3", "C", 2)] {
            let mut channel = ChannelProfile::for_session(SessionGuid(guid.to_owned()));
            channel.custom_name = Some(name.to_owned());
            channel.order = order;
            profile.channels.insert(guid.to_owned(), channel);
        }
        rm_config::save_profile(&paths, &profile).expect("save");

        let mut state = AppState::new(state_paths, DEFAULT_PROFILE_NAME, false).expect("state");
        assert!(state.move_channel(0, 2));
        let names: Vec<&str> = state.channels.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names, vec!["B", "C", "A"]);
        assert_eq!(state.profile.channels["g2"].order, 0);
        assert_eq!(state.profile.channels["g1"].order, 2);

        assert!(!state.move_channel(0, 0));
        assert!(!state.move_channel(0, 9));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn toggle_channel_bus_swaps_bus_and_blocks_obs_from_stream() {
        let root = temp_root("bus");
        let paths = RustMixerPaths::under(&root);
        let mut state = AppState::new(paths, DEFAULT_PROFILE_NAME, true).expect("state");
        state.channels.push(ChannelViewModel {
            session_id: None,
            session_guid: Some("g1".to_owned()),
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
        state.channels.push(ChannelViewModel {
            session_id: None,
            session_guid: Some("g2".to_owned()),
            name: "OBS".to_owned(),
            volume: 1.0,
            peak_l: 0.0,
            peak_r: 0.0,
            muted: false,
            clipped: false,
            pending: false,
            loop_warning: true,
            has_error: false,
            bus: BusKind::Monitor,
        });
        assert_eq!(state.toggle_channel_bus(0), Some(BusKind::Stream));
        assert_eq!(state.toggle_channel_bus(0), Some(BusKind::Monitor));
        // OBS cannot be routed to the Stream Bus (§0.10).
        assert_eq!(state.toggle_channel_bus(1), Some(BusKind::Monitor));
        assert!(state.channels[1].has_error);
        assert!(state.toggle_channel_bus(9).is_none());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn appeared_event_adds_a_pending_channel_and_auto_configure_applies_profile() {
        use rm_audio::types::{SessionEvent, SessionId};
        let root = temp_root("events");
        let paths = RustMixerPaths::under(&root);
        let mut state = AppState::new(paths, DEFAULT_PROFILE_NAME, true).expect("state");
        let id = SessionId::from_guid_str("session-1");
        let event = SessionEvent::Appeared {
            id,
            guid: SessionGuid("session-1".to_owned()),
            pid: 99,
            display_name: "Spotify".to_owned(),
            exe_path: r"C:\Spotify\Spotify.exe".to_owned(),
        };
        assert!(state.apply_session_event(&event));
        assert!(!state.apply_session_event(&event));
        assert_eq!(state.channels.len(), 1);
        assert!(state.channels[0].pending);
        assert!(state.profile.channels.contains_key("session-1"));

        let mut profile = ChannelProfile::for_session(SessionGuid("session-1".to_owned()));
        profile.fader_volume = 0.3;
        profile.muted = true;
        profile.bus = BusKind::Stream;
        profile.custom_name = Some("Stream Music".to_owned());
        let configured = SessionEvent::AutoConfigured { id, profile };
        assert!(state.apply_session_event(&configured));
        assert!(!state.channels[0].pending);
        assert!((state.channels[0].volume - 0.3).abs() < 1e-6);
        assert!(state.channels[0].muted);
        assert_eq!(state.channels[0].bus, BusKind::Stream);
        assert_eq!(state.channels[0].name, "Stream Music");

        let gone = SessionEvent::Disappeared { id };
        assert!(state.apply_session_event(&gone));
        assert!(state.channels.is_empty());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn channel_fader_and_mute_writes_reach_the_live_engine_state() {
        use rm_audio::session::{SessionDescriptor, SessionRegistry};
        use rm_audio::types::{BusKind as AudioBus, SessionGuid as AudioGuid, SessionId};
        use std::sync::atomic::Ordering;

        let root = temp_root("mirror");
        let paths = RustMixerPaths::under(&root);
        let mut state = AppState::new(paths, DEFAULT_PROFILE_NAME, true).expect("state");
        let registry = std::sync::Arc::new(SessionRegistry::new());
        let descriptor = SessionDescriptor::from_com("g-live", 42, "Spotify", "");
        let live = registry.insert(&descriptor, AudioBus::Monitor);

        let mut profile = ChannelProfile::for_session(SessionGuid("g-live".to_owned()));
        profile.custom_name = Some("Spotify".to_owned());
        state.channels.push(ChannelViewModel::from_profile(&profile, "Spotify"));
        state.channels[0].session_guid = Some("g-live".to_owned());
        state.channels[0].session_id = Some(SessionId::from_guid_str("g-live"));
        state.profile.channels.insert("g-live".to_owned(), profile);
        state.attach_registry(std::sync::Arc::clone(&registry));

        assert!(state.set_channel_volume(0, 0.4));
        assert!((live.fader_volume.load(Ordering::Acquire) - 0.4).abs() < 1e-6);
        assert!(state.toggle_channel_mute(0));
        assert_eq!(live.muted.load(Ordering::Acquire), 1);
        assert!(state.toggle_channel_mute(0));
        assert_eq!(live.muted.load(Ordering::Acquire), 0);

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn toggle_channel_bus_is_persisted_in_the_profile_entry() {
        let root = temp_root("bus-persist");
        let paths = RustMixerPaths::under(&root);
        let mut state = AppState::new(paths, DEFAULT_PROFILE_NAME, true).expect("state");
        let profile = ChannelProfile::for_session(SessionGuid("g1".to_owned()));
        state.channels.push(ChannelViewModel::from_profile(&profile, "Spotify"));
        state.channels[0].session_guid = Some("g1".to_owned());
        state.profile.channels.insert("g1".to_owned(), profile);

        assert_eq!(state.toggle_channel_bus(0), Some(BusKind::Stream));
        assert_eq!(state.profile.channels["g1"].bus, BusKind::Stream);
        assert_eq!(state.toggle_channel_bus(0), Some(BusKind::Monitor));
        assert_eq!(state.profile.channels["g1"].bus, BusKind::Monitor);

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
