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

use crate::dsp_editor::{DspEditor, EDITOR_MAX_GAIN_DB, EDITOR_MIN_GAIN_DB};
// `as_weak`, `show` and `hide` come from this trait in the real Slint. The
// Linux verification stub declares them as inherent methods, so the import
// looks unused there; on Windows it is required.
use crate::ui::{
    ChannelModel, DspModel, EqBandModel, HiddenChannelModel, MainWindow, SliderModel, StageModel,
};
use anyhow::Context;
use parking_lot::Mutex;
use rm_config::types::{BusKind, ChannelProfile, RustMixerPaths};
use rm_config::{
    backup_profile_on_close, delete_profile, export_profile, load_or_default, prune_on_startup,
    save_profile, AppProfile, ConfigError,
};
#[allow(unused_imports)]
use slint::ComponentHandle;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};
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
    /// Left peak level, linear 0.0..=1.0 as read from the engine's
    /// `AtomicF32`; converted to dBFS by [`linear_to_dbfs`] when the Slint
    /// model is built (§0.6).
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
    /// True while this channel owns exclusive mode (Product 3).
    pub exclusive: bool,
    /// Plugin slot summary for the channel strip: the selected plugin id
    /// (empty when none) and whether it is bypassed (feature `clap-plugins`).
    pub plugin_id: String,
    /// True when the channel's plugin is bypassed.
    pub plugin_bypassed: bool,
    /// Whether the channel is shown in the strip row (`ChannelProfile::visible`
    /// / `ChannelState::visible`, §3.1, §3.3). A hidden channel keeps playing
    /// and mixing; it is only left out of the strip row.
    pub visible: bool,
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
            exclusive: false,
            plugin_id: String::new(),
            plugin_bypassed: false,
            visible: profile.visible,
        }
    }
}

/// Translated window labels for the active profile language (§0.6, §6.4).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UiLabels {
    /// Title of the Monitor Bus panel (`bus.monitor`).
    pub monitor_bus: String,
    /// Title of the Stream Bus panel (`bus.stream`).
    pub stream_bus: String,
    /// Replaces the device label when process loopback is unavailable.
    pub stream_unavailable: String,
    /// Short mute button label when unmuted (`channel.mute`).
    pub mute: String,
    /// Mute button label when muted (`channel.muted`).
    pub muted: String,
    /// Badge shown while a channel is pending (`channel.pending`).
    pub pending: String,
    /// Badge shown for the OBS loop warning (`channel.loop-warning`).
    pub loop_warning: String,
    /// Fallback name for a channel with no display name (`channel.unknown`).
    pub unknown: String,
    /// Label of the hidden-channels row in Settings (`settings.hidden-channels`).
    pub hidden_channels: String,
    /// Label of the "show again" action (`settings.show`).
    pub show_channel: String,
    /// Template of the notice shown for a newly detected app
    /// (`channel.new-session`); `{name}` is replaced by the app name (§0.6
    /// "Option C": pending state + non-intrusive notification).
    pub new_session: String,
}

/// Engine-side hooks for Monitor Bus output device changes (§3.1, §3.3).
///
/// Wrapped in a newtype so [`AppState`] can keep deriving [`Debug`].
#[derive(Clone)]
pub struct DeviceRestartSink {
    /// `AudioEngine::on_default_device_changed`: default device moved.
    on_default_changed: DefaultDeviceHandler,
    /// `AudioEngine::set_monitor_device`: explicit device chosen by the user.
    set_monitor: MonitorDeviceSetter,
    /// `AudioEngine::set_stream_device`: Stream Bus device chosen by the user
    /// (`None` = the `"RustMixer Stream"` virtual device, §0.10).
    set_stream: StreamDeviceSetter,
}

/// Applies a system-default-device change; returns `true` when the engine asked
/// the render client to restart.
type DefaultDeviceHandler = Arc<dyn Fn(&str) -> bool + Send + Sync>;

/// Points the Monitor Bus at an explicit endpoint id (empty = system default).
type MonitorDeviceSetter = Arc<dyn Fn(&str) + Send + Sync>;

/// Points the Stream Bus at an explicit endpoint id, or at the virtual device
/// when `None`.
type StreamDeviceSetter = Arc<dyn Fn(Option<&str>) + Send + Sync>;

impl DeviceRestartSink {
    /// Wraps the default-device handler; the explicit setter is a no-op.
    #[must_use]
    pub fn new(handler: impl Fn(&str) -> bool + Send + Sync + 'static) -> Self {
        Self {
            on_default_changed: Arc::new(handler),
            set_monitor: Arc::new(|_| {}),
            set_stream: Arc::new(|_| {}),
        }
    }

    /// Adds the explicit Monitor Bus device setter.
    #[must_use]
    pub fn with_monitor_setter(mut self, setter: impl Fn(&str) + Send + Sync + 'static) -> Self {
        self.set_monitor = Arc::new(setter);
        self
    }

    /// Forwards a default-device change; returns `true` when the engine
    /// restarted its render client.
    #[must_use]
    pub fn restart(&self, device_id: &str) -> bool {
        (self.on_default_changed)(device_id)
    }

    /// Adds the Stream Bus device setter.
    #[must_use]
    pub fn with_stream_setter(
        mut self,
        setter: impl Fn(Option<&str>) + Send + Sync + 'static,
    ) -> Self {
        self.set_stream = Arc::new(setter);
        self
    }

    /// Forwards an explicit Monitor Bus device choice (empty = system default).
    pub fn set_monitor(&self, device_id: &str) {
        (self.set_monitor)(device_id);
    }

    /// Forwards a Stream Bus device choice (`None` = `"RustMixer Stream"`).
    pub fn set_stream(&self, device_id: Option<&str>) {
        (self.set_stream)(device_id);
    }
}

/// Converts a device id typed by the user into the profile representation:
/// an empty (or whitespace-only) id means "use the default device" (`None`).
#[must_use]
pub fn non_empty_device_id(device_id: &str) -> Option<String> {
    if device_id.is_empty() {
        None
    } else {
        Some(device_id.to_owned())
    }
}

impl std::fmt::Debug for DeviceRestartSink {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("DeviceRestartSink")
    }
}

/// Engine-side setter that receives a committed DSP configuration for one
/// session (`AudioEngine::set_channel_dsp_config`).
///
/// Wrapped in a newtype so [`AppState`] can keep deriving [`Debug`].
#[derive(Clone)]
pub struct DspSink(Arc<dyn Fn(rm_audio::types::SessionId, rm_dsp::types::DspConfig) + Send + Sync>);

impl std::fmt::Debug for DspSink {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("DspSink")
    }
}

impl DspSink {
    /// Wraps a closure that forwards the configuration to the audio engine.
    pub fn new(
        sink: impl Fn(rm_audio::types::SessionId, rm_dsp::types::DspConfig) + Send + Sync + 'static,
    ) -> Self {
        Self(Arc::new(sink))
    }

    /// Publishes `config` for `id`.
    pub fn publish(&self, id: rm_audio::types::SessionId, config: rm_dsp::types::DspConfig) {
        (self.0)(id, config);
    }
}

/// Engine-side plugin manager handle (feature `clap-plugins`): `Some` once
/// the engine is attached in a build with the feature.
#[cfg(feature = "clap-plugins")]
pub type PluginManagerHandle = Arc<rm_audio::plugins::PluginManager>;

/// Provider of chat transports (feature `chat`): production uses
/// [`rm_chat::TcpTransportFactory`]; tests inject a scripted factory so the
/// connect/disconnect paths run without a network.
#[cfg(feature = "chat")]
#[derive(Clone)]
pub struct ChatTransportProvider(Arc<dyn Fn() -> Box<dyn rm_chat::TransportFactory> + Send + Sync>);

#[cfg(feature = "chat")]
impl std::fmt::Debug for ChatTransportProvider {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ChatTransportProvider")
    }
}

#[cfg(feature = "chat")]
impl ChatTransportProvider {
    /// Wraps a closure that builds a fresh transport factory per session.
    pub fn new(
        provider: impl Fn() -> Box<dyn rm_chat::TransportFactory> + Send + Sync + 'static,
    ) -> Self {
        Self(Arc::new(provider))
    }

    /// The production provider: opens a plain TCP transport per session.
    #[must_use]
    pub fn tcp() -> Self {
        Self::new(|| Box::new(rm_chat::TcpTransportFactory))
    }

    /// Builds one transport factory.
    pub fn factory(&self) -> Box<dyn rm_chat::TransportFactory> {
        (self.0)()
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
    /// Notice raised by the latest event that deserves attention (a newly
    /// detected app, a recovered profile). Shown as a dismissible banner
    /// above the status line; never a modal dialog (§0.6 "Option C", §4.6).
    pub notice: Option<String>,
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
    /// Per-channel DSP configuration keyed by session GUID, shared with the
    /// profile entries. Every channel in the editor reads and writes here, so
    /// a session that appears later inherits the saved DSP chain.
    dsp_configs: std::collections::HashMap<String, rm_dsp::types::DspConfig>,
    /// Draft currently open in the DSP editor panel (`None` when closed).
    dsp_editor: Option<DspEditor>,
    /// Last validation error shown in the DSP panel (empty when none).
    dsp_error: String,
    /// Engine setter used to publish committed DSP configurations (`Some`
    /// once the engine is attached).
    live_dsp_sink: Option<DspSink>,
    /// Product 3 exclusive-mode handle (`Some` once the engine is attached in
    /// a build with the `exclusive-mode` feature).
    live_exclusive: Option<Arc<rm_audio::exclusive::ExclusiveMode>>,
    /// Mirror of the exclusive owner for the view model (`None` when normal
    /// mixing is active).
    exclusive_owner: Option<rm_audio::ExclusiveOwner>,
    /// Product 3 plugin manager shared with the mixer (feature `clap-plugins`,
    /// `None` until [`AppState::attach_plugin_manager`]).
    #[cfg(feature = "clap-plugins")]
    live_plugins: Option<PluginManagerHandle>,
    /// New default render endpoint reported by `DefaultDeviceChanged`
    /// (`None` until the endpoint changes during the run).
    monitor_device_changed_to: Option<String>,
    /// Engine hook that restarts the Monitor render client when the default
    /// output device changes (`None` until [`AppState::attach_device_restart_sink`]).
    device_restart_sink: Option<DeviceRestartSink>,
    /// Sender for background update-check threads (Settings → Update).
    update_tx: Option<
        crossbeam_channel::Sender<Result<Option<crate::updater::UpdateInfo>, String>>,
    >,
    /// Receiver drained by the UI timer for finished update checks.
    update_rx: Option<
        crossbeam_channel::Receiver<Result<Option<crate::updater::UpdateInfo>, String>>,
    >,
    /// Newer release found by the background check, when any.
    available_update: Option<crate::updater::UpdateInfo>,
    /// Product 3 chat bridge (feature `chat`; `None` in default builds).
    #[cfg(feature = "chat")]
    chat_bridge: Option<Arc<Mutex<crate::chat::ChatBridge>>>,
    /// Transport provider used by [`AppState::connect_chat`] (defaults to the
    /// production TCP factory; tests inject a scripted one).
    #[cfg(feature = "chat")]
    chat_transport: ChatTransportProvider,
    /// `true` while the Settings overlay is open (§0.6).
    settings_open: bool,
    /// Status line of the Settings panel (success or validation message).
    settings_status: String,
    /// Draft profile name typed in the Settings panel.
    settings_profile_name: String,
    /// Output device ids typed in the Settings panel (empty = default device).
    settings_monitor_device: String,
    /// Stream Bus device id typed in the Settings panel (empty = virtual device).
    settings_stream_device: String,
    /// Path the Settings panel exports the active profile to (empty until typed).
    settings_export_path: String,
    /// Diagnostic WAV recording preference edited in the Settings panel.
    diagnostic_wav: bool,
    /// Set when a Settings edit changed `HotkeyMap`: the UI thread reloads the
    /// `global-hotkey` registrations on its next timer tick.
    settings_hotkeys_dirty: bool,
    /// `Some(reason)` when the active profile on disk was broken and defaults
    /// were substituted at startup (§4.5).
    profile_recovery: Option<ProfileRecovery>,
    /// Where the `logs/crash.log` entry of the last crash recovery was written
    /// (§0.9), once [`AppState::record_crash_recovery`] ran.
    crash_recovery_log: Option<PathBuf>,
}

/// Why the active profile was replaced by defaults at startup (§4.5, §0.8).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProfileRecovery {
    /// Loader error, rendered as a human-readable sentence.
    pub reason: String,
    /// Where the broken profile file was moved, when it could be preserved.
    pub preserved_at: Option<PathBuf>,
    /// Crash dump written to `backups\crash\` when the broken profile was
    /// set aside (§0.9), when it could be written.
    pub crash_dump: Option<PathBuf>,
}

// §6.2 exception: several accessors of this model are called by the unit
// tests and by the Slint handlers only, which `cargo clippy` does not analyse
// (no `--all-targets`).
#[allow(dead_code)]
impl AppState {
    /// Builds the state from `paths`, loading (or defaulting) `profile_name`.
    ///
    /// The backup directories are pruned at startup according to the profile's
    /// [`rm_config::BackupConfig`] (age and file-count limits, §0.8). Pruning
    /// failures are logged and never abort startup.
    ///
    /// A profile that exists but cannot be read or parsed does **not** fail
    /// (§4.5, §9.2): the broken file is set aside as
    /// `<name>.toml.corrupt-<timestamp>`, defaults are used, and the reason is
    /// shown on the status line. Only an invalid `profile_name` is an error. A
    /// missing profile is not an error either: a default one is created in
    /// memory.
    ///
    /// # Errors
    ///
    /// Returns [`ConfigError::InvalidProfileName`] when `profile_name` cannot
    /// be used as a file name.
    pub fn new(
        paths: RustMixerPaths,
        profile_name: &str,
        stream_bus_enabled: bool,
    ) -> Result<Self, ConfigError> {
        let loaded =
            rm_config::load_or_recover(&paths, profile_name, std::time::SystemTime::now())?;
        let profile = loaded.profile;
        let channel_count = profile.channels.len();
        // §0.9: when the broken profile was set aside, keep a crash dump next
        // to it so the failure can be inspected after the fact. The dump is
        // best-effort: a failure is logged and startup continues.
        let profile_recovery = loaded.recovered_from.map(|reason| {
            let crash_dump = loaded.preserved_at.as_ref().and_then(|broken| {
                let now = std::time::SystemTime::now();
                let body =
                    rm_config::crash_recovery_log_entry(&reason, Some(broken), channel_count, now);
                match rm_config::write_crash_dump(&paths, &body, now) {
                    Ok(path) => Some(path),
                    Err(error) => {
                        tracing::warn!(%error, "crash dump for the broken profile was not written");
                        None
                    },
                }
            });
            ProfileRecovery {
                reason,
                preserved_at: loaded.preserved_at,
                crash_dump,
            }
        });
        let recovery_notice = profile_recovery.as_ref().map(|recovery| {
            let reason = recovery.reason.as_str();
            match &recovery.preserved_at {
                Some(path) => format!(
                "profile could not be loaded ({reason}); defaults restored, broken file kept as {}",
                path.file_name().map_or_else(
                    || path.display().to_string(),
                    |name| name.to_string_lossy().into_owned()
                )
            ),
                None => format!("profile could not be loaded ({reason}); defaults restored"),
            }
        });
        prune_on_startup(&paths, &profile.backup);

        let mut ordered: Vec<&ChannelProfile> = profile.channels.values().collect();
        // Display order follows `ChannelProfile::order` (§3.3), then name, so
        // the drag order survives a restart.
        ordered.sort_by(|a, b| {
            a.order.cmp(&b.order).then_with(|| {
                a.custom_name
                    .as_deref()
                    .unwrap_or("")
                    .cmp(b.custom_name.as_deref().unwrap_or(""))
            })
        });
        let channels: Vec<ChannelViewModel> = ordered
            .into_iter()
            .map(|channel| ChannelViewModel::from_profile(channel, "Unknown"))
            .collect();
        let dsp_configs = dsp_map_from_profile(&profile);
        let settings_monitor_device = profile.monitor_device_id.clone().unwrap_or_default();
        let settings_stream_device = profile.stream_device_id.clone().unwrap_or_default();
        let status_text = recovery_notice.clone().unwrap_or_else(|| {
            crate::i18n::translate_or(
                crate::config_bridge::effective_language(&profile),
                "app.status-ready",
                "ready",
            )
        });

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
            status_text,
            notice: recovery_notice.clone(),
            shared_master_monitor_vol: None,
            shared_master_monitor_muted: None,
            shared_master_stream_vol: None,
            shared_master_stream_muted: None,
            live_registry: None,
            live_meters: None,
            dsp_configs,
            dsp_editor: None,
            dsp_error: String::new(),
            live_dsp_sink: None,
            live_exclusive: None,
            exclusive_owner: None,
            monitor_device_changed_to: None,
            device_restart_sink: None,
            update_tx: None,
            update_rx: None,
            available_update: None,
            #[cfg(feature = "clap-plugins")]
            live_plugins: None,
            #[cfg(feature = "chat")]
            chat_bridge: None,
            #[cfg(feature = "chat")]
            chat_transport: ChatTransportProvider::tcp(),
            settings_open: false,
            settings_status: String::new(),
            settings_profile_name: profile_name.to_owned(),
            settings_monitor_device,
            settings_stream_device,
            settings_export_path: String::new(),
            diagnostic_wav: false,
            settings_hotkeys_dirty: false,
            profile_recovery,
            crash_recovery_log: None,
        })
    }

    /// Attaches the engine's live session registry so the UI can mirror fader
    /// and mute writes and read the VU meters from the real channel state.
    pub fn attach_registry(&mut self, registry: Arc<rm_audio::session::SessionRegistry>) {
        self.live_registry = Some(registry);
    }

    /// Attaches the engine hook that restarts the Monitor render client on
    /// `DefaultDeviceChanged` (§3.1).
    pub fn attach_device_restart_sink(&mut self, sink: DeviceRestartSink) {
        self.device_restart_sink = Some(sink);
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

    /// Shows or hides the channel at `index` in the strip row.
    ///
    /// The choice is stored in the profile (`ChannelProfile::visible`) and
    /// mirrored into the engine's `ChannelState::visible` when the live
    /// registry is attached. Hiding a channel never mutes it: it only removes
    /// the strip from the window.
    ///
    /// Returns `false` when `index` is out of range.
    pub fn set_channel_visible(&mut self, index: usize, visible: bool) -> bool {
        let Some(channel) = self.channels.get_mut(index) else {
            return false;
        };
        channel.visible = visible;
        let guid = channel.session_guid.clone();
        let session_id = channel.session_id;
        if let Some(guid) = guid {
            if let Some(profile) = self.profile.channels.get_mut(&guid) {
                profile.visible = visible;
            }
        }
        if let (Some(id), Some(registry)) = (session_id, &self.live_registry) {
            if let Some(state) = registry.get(id) {
                crate::audio_bridge::mirror_visible(&state, visible);
            }
        }
        true
    }

    /// Number of channels that are currently hidden from the strip row.
    #[must_use]
    pub fn hidden_channel_count(&self) -> usize {
        self.channels
            .iter()
            .filter(|channel| !channel.visible)
            .count()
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
            },
            "Stream" => {
                self.master_stream_vol = clamped;
                if let Some(shared) = &self.shared_master_stream_vol {
                    shared.store(clamped, Ordering::Release);
                }
                true
            },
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
            },
            "Stream" => {
                self.master_stream_muted = !self.master_stream_muted;
                if let Some(shared) = &self.shared_master_stream_muted {
                    shared.store(u32::from(self.master_stream_muted), Ordering::Release);
                }
                true
            },
            _ => false,
        }
    }

    /// Sets the Monitor Bus output device of the active profile (§3.3
    /// `AppProfile::monitor_device_id`) and asks the engine to render to it.
    ///
    /// An empty (or whitespace-only) `device_id` selects the system default
    /// device. The saved device is applied at startup and wins over
    /// `DefaultDeviceChanged` notifications.
    pub fn set_monitor_device(&mut self, device_id: &str) {
        let trimmed = device_id.trim();
        self.profile.monitor_device_id = non_empty_device_id(trimmed);
        self.monitor_device_changed_to = None;
        if let Some(sink) = &self.device_restart_sink {
            sink.set_monitor(trimmed);
        }
        self.persist_device_choice("monitor");
        // §9.2: the status line reports that the output endpoint was changed
        // (the new endpoint may still be missing; the engine retries silently).
        let label = self.monitor_device_label();
        self.status_text = format!(
            "{}: {label}",
            self.translate("bus.monitor-changed", "monitor device changed")
        );
    }

    /// Sets the Stream Bus output device of the active profile (§3.3
    /// `AppProfile::stream_device_id`).
    ///
    /// An empty (or whitespace-only) `device_id` selects the `"RustMixer
    /// Stream"` virtual device (the documented `None`). The running engine is
    /// told through the device sink, which restarts the Stream Bus thread on
    /// the new endpoint; without an engine the profile value is applied by the
    /// next start.
    pub fn set_stream_device(&mut self, device_id: &str) {
        let trimmed = device_id.trim();
        self.profile.stream_device_id = non_empty_device_id(trimmed);
        if let Some(sink) = &self.device_restart_sink {
            sink.set_stream(non_empty_device_id(trimmed).as_deref());
        }
        tracing::info!(device = %trimmed, "Stream Bus device stored in the profile");
        self.persist_device_choice("stream");
        let label = self.stream_device_label();
        self.status_text = format!(
            "{}: {label}",
            self.translate("bus.stream-changed", "stream device changed")
        );
    }

    /// Writes the active profile after an output device was chosen (§3.3).
    ///
    /// The device is part of the profile, so it has to reach the file right
    /// away: a crash before the next regular save must not lose the choice. A
    /// failure is logged and the in-memory choice stays in effect.
    fn persist_device_choice(&self, bus: &str) {
        if let Err(error) = save_profile(&self.paths, &self.profile) {
            tracing::warn!(%error, bus, "output device choice was not saved to the profile");
        }
    }

    /// Deletes the named profile file (§3.3, §0.8) and returns the profile
    /// names that remain.
    ///
    /// The active profile is never deleted: the profile the mixer runs with
    /// must stay on disk for the next start.
    ///
    /// # Errors
    ///
    /// - [`ConfigError::InvalidProfileName`] when `name` cannot be a file name.
    /// - [`ConfigError::WriteError`] when the file exists but cannot be
    ///   removed.
    pub fn delete_profile_named(&mut self, name: &str) -> Result<Vec<String>, ConfigError> {
        if name == self.profile.name {
            return Err(ConfigError::InvalidProfileName {
                name: format!("{name:?} (the active profile cannot be deleted)"),
            });
        }
        delete_profile(&self.paths, name)?;
        Ok(self.available_profiles())
    }

    /// Writes the active profile to `target` as TOML (or JSON for a `.json`
    /// target) and returns the path written (§0.1 "exportación de perfiles").
    ///
    /// # Errors
    ///
    /// Returns the [`ConfigError`] raised by the exporter.
    pub fn export_active_profile(&self, target: &std::path::Path) -> Result<PathBuf, ConfigError> {
        export_profile(&self.profile, target)?;
        Ok(target.to_path_buf())
    }

    /// Returns the display label of the Monitor Bus device.
    #[must_use]
    pub fn monitor_device_label(&self) -> String {
        if let Some(device) = self.profile.monitor_device_id.clone() {
            return device;
        }
        if let Some(device) = &self.monitor_device_changed_to {
            return device.clone();
        }
        crate::i18n::translate_or(
            self.language(),
            "bus.monitor-placeholder",
            "(system default)",
        )
    }

    /// Returns the display label of the Stream Bus device.
    #[must_use]
    pub fn stream_device_label(&self) -> String {
        self.profile.stream_device_id.clone().unwrap_or_else(|| {
            crate::i18n::translate_or(
                self.language(),
                "bus.stream-placeholder",
                "(not configured)",
            )
        })
    }

    /// Raises a non-intrusive notice (§0.6 "Option C", §4.6).
    ///
    /// The notice is mirrored on the status line so it is visible even where
    /// the banner is not (Mini mode), and is shown as a dismissible banner by
    /// [`AppState::publish_notice`].
    pub fn push_notice(&mut self, text: String) {
        self.status_text = text.clone();
        self.notice = Some(text);
    }

    /// Dismisses the current notice (the banner's close button).
    ///
    /// Returns `true` when there was a notice to dismiss.
    pub fn dismiss_notice(&mut self) -> bool {
        self.notice.take().is_some()
    }

    /// Gathers the inputs of the Beta Test report from the live state
    /// (Settings → "Beta Test").
    #[must_use]
    pub fn beta_context(&self) -> crate::beta_report::BetaContext {
        let mut features: Vec<String> = Vec::new();
        if cfg!(feature = "process-loopback") {
            features.push("process-loopback".to_owned());
        }
        if cfg!(feature = "ipc-api") {
            features.push("ipc-api".to_owned());
        }
        if cfg!(feature = "chat") {
            features.push("chat".to_owned());
        }
        if cfg!(feature = "soundboard") {
            features.push("soundboard".to_owned());
        }
        if cfg!(feature = "exclusive-mode") {
            features.push("exclusive-mode".to_owned());
        }
        if cfg!(feature = "clap-plugins") {
            features.push("clap-plugins".to_owned());
        }
        if cfg!(feature = "diagnostics") {
            features.push("diagnostics".to_owned());
        }
        crate::beta_report::BetaContext {
            paths: self.paths.clone(),
            profile_name: self.profile.name.clone(),
            language: self.language().to_owned(),
            portable: std::env::var(crate::cli::PORTABLE_ENV)
                .is_ok_and(|value| crate::cli::env_enables_portable(&value)),
            stream_bus_enabled: self.stream_bus_enabled,
            engine_attached: self.live_registry.is_some(),
            default_device_handler_registered: self.device_restart_sink.is_some(),
            monitor_device_label: self.monitor_device_label(),
            stream_device_label: self.stream_device_label(),
            channel_names: self.channels.iter().map(|c| c.name.clone()).collect(),
            features,
        }
    }

    /// Runs the Beta Test: writes the Markdown report to the logs folder and
    /// points the Settings status line at it.
    ///
    /// # Errors
    ///
    /// Returns `Err` with a human-readable message when the report cannot be
    /// written.
    pub fn run_beta_test(&mut self) -> Result<std::path::PathBuf, String> {
        let context = self.beta_context();
        let written = crate::beta_report::write_beta_report(&context, None)?;
        self.settings_status = self.translate(
            "settings.beta-test-done",
            "Beta Test report written to the logs folder",
        );
        Ok(written)
    }

    /// Wires the background update-check channel (created by `main` right
    /// after the window is shown).
    pub fn attach_update_channel(
        &mut self,
        tx: crossbeam_channel::Sender<Result<Option<crate::updater::UpdateInfo>, String>>,
        rx: crossbeam_channel::Receiver<Result<Option<crate::updater::UpdateInfo>, String>>,
    ) {
        self.update_tx = Some(tx);
        self.update_rx = Some(rx);
    }

    /// Takes a finished background update check, if one has landed.
    #[must_use]
    pub fn take_update_result(
        &mut self,
    ) -> Option<Result<Option<crate::updater::UpdateInfo>, String>> {
        let rx = self.update_rx.as_ref()?;
        rx.try_recv().ok()
    }

    /// Applies a finished update check: a newer release raises the notice
    /// banner and arms the Update button; every outcome updates the Settings
    /// status line.
    pub fn apply_update_result(
        &mut self,
        result: Result<Option<crate::updater::UpdateInfo>, String>,
    ) {
        match result {
            Ok(Some(info)) => {
                self.settings_status = self.translate(
                    "settings.update-available",
                    "A new version is available — press Update",
                );
                self.notice = Some(format!(
                    "{}: {}",
                    self.translate(
                        "settings.update-available",
                        "A new version is available — press Update",
                    ),
                    info.version
                ));
                self.available_update = Some(info);
            },
            Ok(None) => {
                self.settings_status =
                    self.translate("settings.update-current", "You are on the latest version");
            },
            Err(_) => {
                self.settings_status = self.translate(
                    "settings.update-failed",
                    "Update check failed (offline?)",
                );
            },
        }
    }

    /// Settings → Update: opens the release page when a newer version is
    /// already known, otherwise starts a background check whose result the
    /// UI timer applies.
    pub fn request_update_check(&mut self) {
        if let Some(info) = &self.available_update {
            match crate::updater::open_release_page(&info.url) {
                Ok(()) => {
                    self.settings_status = self.translate(
                        "settings.update-opening",
                        "Opening the download page…",
                    );
                },
                Err(_) => {
                    self.settings_status = self.translate(
                        "settings.update-failed",
                        "Update check failed (offline?)",
                    );
                },
            }
            return;
        }
        let Some(tx) = self.update_tx.clone() else {
            self.settings_status = self.translate(
                "settings.update-failed",
                "Update check failed (offline?)",
            );
            return;
        };
        self.settings_status =
            self.translate("settings.update-checking", "Checking for updates…");
        let current = env!("CARGO_PKG_VERSION").to_owned();
        std::thread::spawn(move || {
            let _ = tx.send(crate::updater::check_for_update(&current));
        });
    }

    /// Returns the current notice text, if any.
    #[must_use]
    pub fn notice_text(&self) -> Option<&str> {
        self.notice.as_deref()
    }

    /// Returns the `logs/crash.log` file that holds the crash-recovery entry,
    /// if one was written (§0.9).
    #[must_use]
    pub fn crash_recovery_log(&self) -> Option<&std::path::Path> {
        self.crash_recovery_log.as_deref()
    }

    /// Records the recovery from an unclean previous run (§0.9, §4.7).
    ///
    /// The spec asks for two things on crash recovery: an entry in
    /// `logs/crash.log` and `SessionEvent::CrashRecovered` shown in the UI.
    /// This writes the JSON entry (which mentions the profile recovery of
    /// §4.5 when the profile was also broken), returns the session event so the
    /// caller feeds it through [`AppState::apply_session_event`], and remembers
    /// the log path so the status line can point at it.
    ///
    /// # Errors
    ///
    /// Returns the [`ConfigError`] raised when `logs/crash.log` cannot be
    /// created or appended to. The event is still worth showing, so the caller
    /// should emit it either way.
    pub fn record_crash_recovery(
        &mut self,
        now: std::time::SystemTime,
    ) -> Result<PathBuf, ConfigError> {
        let reason = self.profile_recovery.as_ref().map_or_else(
            || "previous run did not close cleanly".to_owned(),
            |recovery| format!("previous run did not close cleanly; {}", recovery.reason),
        );
        let preserved = self
            .profile_recovery
            .as_ref()
            .and_then(|recovery| recovery.preserved_at.clone());
        let entry = rm_config::crash_recovery_log_entry(
            &reason,
            preserved.as_deref(),
            self.channels.len(),
            now,
        );
        let path = rm_config::append_crash_recovery_log(&self.paths, &entry)?;
        self.crash_recovery_log = Some(path.clone());
        Ok(path)
    }

    /// Describes a profile that was replaced by defaults at startup, if any.
    #[must_use]
    pub fn profile_recovery(&self) -> Option<&ProfileRecovery> {
        self.profile_recovery.as_ref()
    }

    /// Publishes the notice banner state to the window.
    pub fn publish_notice(&self, ui: &MainWindow) {
        ui.set_notice_visible(self.notice.is_some());
        ui.set_notice_text(self.notice.clone().unwrap_or_default().into());
    }

    /// Effective BCP-47 language tag of the active profile (`"en"` / `"es"`).
    #[must_use]
    pub fn language(&self) -> &'static str {
        crate::config_bridge::effective_language(&self.profile)
    }

    /// Translates `key` for the active profile language, falling back to
    /// `fallback` when the catalog does not define it.
    #[must_use]
    pub fn translate(&self, key: &str, fallback: &str) -> String {
        crate::i18n::translate_or(self.language(), key, fallback)
    }

    /// Window labels translated for the active profile language.
    #[must_use]
    pub fn ui_labels(&self) -> UiLabels {
        let language = self.language();
        let tr = |key: &str, fallback: &str| crate::i18n::translate_or(language, key, fallback);
        UiLabels {
            monitor_bus: tr("bus.monitor", "Monitor Bus"),
            stream_bus: tr("bus.stream", "Stream Bus"),
            stream_unavailable: tr(
                "bus.stream-unavailable",
                "Stream: unavailable on this Windows build",
            ),
            mute: tr("channel.mute", "M"),
            muted: tr("channel.muted", "Muted"),
            pending: tr("channel.pending", "pending"),
            loop_warning: tr("channel.loop-warning", "! LOOP"),
            unknown: tr("channel.unknown", "Unknown"),
            new_session: tr(
                "channel.new-session",
                "New app: {name} — not configured yet",
            ),
            hidden_channels: tr("settings.hidden-channels", "Hidden channels"),
            show_channel: tr("settings.show", "Show"),
        }
    }

    /// Builds the non-intrusive notice for a newly detected app (§0.6).
    ///
    /// Uses the translated `channel.new-session` template of the active
    /// language; the app name is inserted verbatim (it is not translatable).
    #[must_use]
    pub fn new_session_notice(&self, display_name: &str) -> String {
        let template = self.ui_labels().new_session;
        template.replace("{name}", display_name)
    }

    /// Converts the channel list into the Slint model.
    #[must_use]
    pub fn channel_model(&self) -> Vec<ChannelModel> {
        let labels = self.ui_labels();
        self.channels
            .iter()
            // Hidden channels (`visible = false`) keep mixing but are left out
            // of the strip row.
            .filter(|channel| channel.visible)
            .map(|channel| ChannelModel {
                name: channel.name.as_str().into(),
                volume: channel.volume,
                peak_l: linear_to_dbfs(channel.peak_l),
                peak_r: linear_to_dbfs(channel.peak_r),
                muted: channel.muted,
                clipped: channel.clipped,
                pending: channel.pending,
                loop_warning: channel.loop_warning,
                has_error: channel.has_error,
                bus: bus_label(channel.bus).into(),
                exclusive: channel.exclusive,
                plugin_id: channel.plugin_id.as_str().into(),
                plugin_bypassed: channel.plugin_bypassed,
                visible: channel.visible,
            })
            .map(|mut model| {
                if model.name.as_str() == "Unknown" {
                    model.name = labels.unknown.as_str().into();
                }
                model
            })
            .collect()
    }

    // ======================================================================
    // PRODUCT 3 — EXCLUSIVE MODE
    // ======================================================================

    /// Attaches the engine's exclusive-mode handle so the UI toggles reach the
    /// render thread (`AudioEngine::exclusive_mode`).
    pub fn attach_exclusive_mode(&mut self, mode: Arc<rm_audio::exclusive::ExclusiveMode>) {
        self.exclusive_owner = mode.owner();
        self.sync_exclusive_flags();
        self.live_exclusive = Some(mode);
    }

    /// Returns `true` while a session owns the output exclusively.
    #[must_use]
    pub fn exclusive_active(&self) -> bool {
        self.exclusive_owner.is_some()
    }

    /// Returns the display label of the exclusive owner (empty when inactive).
    #[must_use]
    pub fn exclusive_owner_label(&self) -> String {
        self.exclusive_owner
            .as_ref()
            .map(|owner| owner.label.clone())
            .unwrap_or_default()
    }

    /// Gives exclusive output to the channel at `index`.
    ///
    /// Returns `false` when `index` is out of range, the channel has no live
    /// session, or the engine handle is not attached.
    pub fn enter_exclusive(&mut self, index: usize) -> bool {
        let Some(mode) = self.live_exclusive.as_ref().map(Arc::clone) else {
            return false;
        };
        let Some(channel) = self.channels.get(index) else {
            return false;
        };
        let Some(session_id) = channel.session_id else {
            return false;
        };
        let label = channel.name.clone();
        let _ = mode.enter(session_id, &label);
        self.exclusive_owner = mode.owner();
        self.sync_exclusive_flags();
        self.status_text = format!("exclusive mode: {label}");
        true
    }

    /// Leaves exclusive mode.
    ///
    /// Returns `true` when an owner was active before the call (leaving an
    /// inactive handle is a no-op that still returns `false`).
    pub fn leave_exclusive(&mut self) -> bool {
        let Some(mode) = &self.live_exclusive else {
            return false;
        };
        let was_active = mode.leave();
        self.exclusive_owner = None;
        self.sync_exclusive_flags();
        if was_active {
            self.status_text = "exclusive mode off".to_owned();
        }
        was_active
    }

    /// Toggles exclusive mode for the channel at `index`: a channel that
    /// already owns the output releases it, any other channel takes it.
    ///
    /// Returns `true` when the handle changed.
    pub fn toggle_channel_exclusive(&mut self, index: usize) -> bool {
        let owns = self
            .channels
            .get(index)
            .and_then(|channel| channel.session_id)
            .is_some_and(|id| {
                self.live_exclusive
                    .as_ref()
                    .is_some_and(|mode| mode.owns(id))
            });
        if owns {
            self.leave_exclusive()
        } else {
            self.enter_exclusive(index)
        }
    }

    /// Mirrors the current exclusive owner into the per-channel view flags.
    fn sync_exclusive_flags(&mut self) {
        let owner_id = self.exclusive_owner.as_ref().map(|owner| owner.session_id);
        for channel in &mut self.channels {
            channel.exclusive = owner_id.is_some() && channel.session_id == owner_id;
        }
    }

    // ======================================================================
    // PRODUCT 3 — CHANNEL PLUGINS (feature `clap-plugins`)
    // ======================================================================

    /// Attaches the engine's plugin manager so the UI plugin controls reach
    /// the channel mailboxes (`AudioEngine::plugin_manager`).
    #[cfg(feature = "clap-plugins")]
    pub fn attach_plugin_manager(&mut self, manager: PluginManagerHandle) {
        self.live_plugins = Some(manager);
    }

    /// Returns the plugin ids the host offers, as `(id, label)` pairs in the
    /// manager's scan order. Empty when no plugin manager is attached.
    #[must_use]
    pub fn plugin_choices(&self) -> Vec<(String, String)> {
        #[cfg(not(feature = "clap-plugins"))]
        {
            return Vec::new();
        }
        #[cfg(feature = "clap-plugins")]
        self.live_plugins
            .as_ref()
            .map(|manager| {
                manager
                    .scan()
                    .into_iter()
                    .map(|descriptor| {
                        let label = format!("{} ({})", descriptor.name, descriptor.format.as_str());
                        (descriptor.id, label)
                    })
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Selects `plugin_id` for the channel at `index` (empty clears the slot).
    ///
    /// Returns `true` when the request was applied. The plugin is instantiated
    /// on this (UI) thread and shipped to the audio thread through the
    /// channel's mailbox, so the render loop never calls the host.
    pub fn set_channel_plugin(&mut self, index: usize, plugin_id: &str) -> bool {
        #[cfg(not(feature = "clap-plugins"))]
        {
            let _ = (index, plugin_id);
            false
        }
        #[cfg(feature = "clap-plugins")]
        {
            let Some(manager) = self.live_plugins.clone() else {
                self.status_text = "plugin manager unavailable".to_owned();
                return false;
            };
            let Some(channel) = self.channels.get_mut(index) else {
                return false;
            };
            let Some(session_id) = channel.session_id else {
                self.status_text = "channel has no live session".to_owned();
                return false;
            };
            match manager.select(session_id, plugin_id) {
                Ok(Some(descriptor)) => {
                    channel.plugin_id = descriptor.id.clone();
                    channel.plugin_bypassed = false;
                    self.status_text = format!("plugin: {}", descriptor.name);
                    true
                },
                Ok(None) => {
                    channel.plugin_id.clear();
                    channel.plugin_bypassed = false;
                    self.status_text = "plugin cleared".to_owned();
                    true
                },
                Err(error) => {
                    self.status_text = format!("plugin error: {error}");
                    false
                },
            }
        }
    }

    /// Returns `true` when the channel at `index` has a plugin selected.
    #[must_use]
    pub fn channel_has_plugin(&self, index: usize) -> bool {
        self.channels
            .get(index)
            .is_some_and(|channel| !channel.plugin_id.is_empty())
    }

    /// Bypasses (`true`) or re-enables (`false`) the plugin on the channel at
    /// `index`. Returns `true` when a plugin is loaded and the flag was posted
    /// to the channel mailbox.
    pub fn set_channel_plugin_bypassed(&mut self, index: usize, bypassed: bool) -> bool {
        #[cfg(not(feature = "clap-plugins"))]
        {
            let _ = (index, bypassed);
            false
        }
        #[cfg(feature = "clap-plugins")]
        {
            let Some(manager) = self.live_plugins.clone() else {
                return false;
            };
            let Some(channel) = self.channels.get_mut(index) else {
                return false;
            };
            if channel.plugin_id.is_empty() {
                return false;
            }
            let Some(session_id) = channel.session_id else {
                return false;
            };
            if !manager.set_bypassed(session_id, bypassed) {
                return false;
            }
            channel.plugin_bypassed = bypassed;
            self.status_text = if bypassed {
                "plugin bypassed".to_owned()
            } else {
                "plugin enabled".to_owned()
            };
            true
        }
    }

    /// Cycles the channel's plugin slot: no plugin -> each plugin the host
    /// offers -> clear. This is the action behind the channel strip's plugin
    /// badge (a click has no room for a picker in the strip).
    pub fn cycle_channel_plugin(&mut self, index: usize) -> bool {
        let choices = self.plugin_choices();
        let current = self
            .channels
            .get(index)
            .map(|channel| channel.plugin_id.clone())
            .unwrap_or_default();
        let next = if current.is_empty() {
            choices
                .first()
                .map(|(id, _)| Some(id.clone()))
                .unwrap_or(None)
        } else {
            choices
                .iter()
                .position(|(id, _)| *id == current)
                .and_then(|position| choices.get(position + 1).map(|(id, _)| id.clone()))
        };
        if !self.plugin_feature_enabled() {
            return false;
        }
        match next {
            Some(id) => self.set_channel_plugin(index, id.as_str()),
            None => {
                let had = self.clear_channel_plugin(index);
                if had {
                    true
                } else {
                    self.status_text = "no plugins available".to_owned();
                    false
                }
            },
        }
    }

    /// Toggles the bypass flag of the plugin on the channel at `index`.
    pub fn toggle_channel_plugin_bypass(&mut self, index: usize) -> bool {
        let target = self
            .channels
            .get(index)
            .is_some_and(|channel| !channel.plugin_bypassed);
        self.set_channel_plugin_bypassed(index, target)
    }

    /// Clears the plugin on the channel at `index`.
    ///
    /// Returns `true` when a plugin was selected before the call.
    pub fn clear_channel_plugin(&mut self, index: usize) -> bool {
        #[cfg(not(feature = "clap-plugins"))]
        {
            let _ = index;
            false
        }
        #[cfg(feature = "clap-plugins")]
        {
            let Some(channel) = self.channels.get_mut(index) else {
                return false;
            };
            if channel.plugin_id.is_empty() {
                return false;
            }
            let session_id = channel.session_id;
            if let (Some(manager), Some(session_id)) = (self.live_plugins.clone(), session_id) {
                let _ = manager.clear(session_id);
            }
            channel.plugin_id.clear();
            channel.plugin_bypassed = false;
            self.status_text = "plugin cleared".to_owned();
            true
        }
    }

    /// Returns the plugin ids offered by the host joined as a display string.
    /// Without the `clap-plugins` feature the label says so, so a default
    /// build's plugin strip is visibly disabled.
    #[must_use]
    pub fn plugin_status_label(&self) -> String {
        #[cfg(not(feature = "clap-plugins"))]
        {
            "plugins disabled in this build".to_owned()
        }
        #[cfg(feature = "clap-plugins")]
        {
            let choices = self.plugin_choices();
            if choices.is_empty() {
                return "no plugins".to_owned();
            }
            choices
                .iter()
                .map(|(id, _)| id.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        }
    }

    /// Returns `true` when the build includes the `clap-plugins` feature.
    #[must_use]
    pub fn plugin_feature_enabled(&self) -> bool {
        #[cfg(feature = "clap-plugins")]
        {
            true
        }
        #[cfg(not(feature = "clap-plugins"))]
        {
            false
        }
    }

    // ======================================================================
    // PRODUCT 3 — TWITCH CHAT (feature `chat`)
    // ======================================================================

    /// Attaches the shared chat bridge (feature `chat`). The bridge lives in
    /// `rm-chat`'s own Tokio thread; the audio engine never sees it.
    #[cfg(feature = "chat")]
    pub fn attach_chat_bridge(&mut self, bridge: Arc<Mutex<crate::chat::ChatBridge>>) {
        self.chat_bridge = Some(bridge);
    }

    /// Returns the shared chat bridge, or `None` when none is attached.
    #[cfg(feature = "chat")]
    #[must_use]
    pub fn chat_bridge(&self) -> Option<Arc<Mutex<crate::chat::ChatBridge>>> {
        self.chat_bridge.as_ref().map(Arc::clone)
    }

    /// Polls the chat bridge (drains events into the transcript) and reports
    /// whether the chat view needs republishing.
    #[cfg(feature = "chat")]
    pub fn poll_chat(&mut self) -> bool {
        let Some(bridge) = &self.chat_bridge else {
            return false;
        };
        bridge.lock().poll()
    }

    /// Replaces the chat transport provider (tests inject a scripted factory
    /// so connect/disconnect never touch the network).
    #[cfg(feature = "chat")]
    pub fn set_chat_transport(&mut self, provider: ChatTransportProvider) {
        self.chat_transport = provider;
    }

    /// Connects the chat to `channel` using the configured transport provider.
    ///
    /// Returns `false` when no bridge is attached or the connection request
    /// was rejected (the bridge's status line carries the reason).
    #[cfg(feature = "chat")]
    pub fn connect_chat(&mut self, channel: &str) -> bool {
        let Some(bridge) = &self.chat_bridge else {
            self.status_text = "chat unavailable".to_owned();
            return false;
        };
        let factory = self.chat_transport.factory();
        let mut guard = bridge.lock();
        let connected = guard.connect(channel, factory);
        let status = guard.status().to_owned();
        drop(guard);
        self.status_text = status;
        connected
    }

    /// Disconnects the chat, if connected. Returns `true` when a session was
    /// running.
    #[cfg(feature = "chat")]
    pub fn disconnect_chat(&mut self) -> bool {
        let Some(bridge) = &self.chat_bridge else {
            return false;
        };
        let mut guard = bridge.lock();
        let stopped = guard.disconnect();
        let status = guard.status().to_owned();
        drop(guard);
        if stopped {
            self.status_text = status;
        }
        stopped
    }

    // ======================================================================
    // PRODUCT 3 — DSP EDITOR
    // ======================================================================

    /// Attaches the engine's DSP configuration setter so committed edits reach
    /// the audio thread through `AudioEngine::set_channel_dsp_config`.
    pub fn attach_dsp_sink(&mut self, sink: DspSink) {
        self.live_dsp_sink = Some(sink);
    }

    /// Returns the DSP configuration of the channel at `index`.
    ///
    /// Channels that were never edited carry [`rm_dsp::types::DspConfig::default()`].
    #[must_use]
    pub fn channel_dsp_config(&self, index: usize) -> Option<rm_dsp::types::DspConfig> {
        let guid = self.channels.get(index)?.session_guid.as_deref()?;
        Some(self.dsp_configs.get(guid).copied().unwrap_or_default())
    }

    /// Returns the saved DSP chain for the session identified by `guid`
    /// (`DspConfig::default()` for channels that were never edited).
    #[must_use]
    pub fn dsp_config_for_guid(&self, guid: &str) -> rm_dsp::types::DspConfig {
        self.dsp_configs.get(guid).copied().unwrap_or_default()
    }

    /// Opens the DSP editor for the channel at `index`.
    ///
    /// Returns `false` when `index` is out of range. Re-opening with unsaved
    /// edits discards them (the panel is modal: opening a channel replaces the
    /// previous draft).
    pub fn open_dsp_editor(&mut self, index: usize) -> bool {
        let Some(config) = self.channel_dsp_config(index) else {
            return false;
        };
        self.dsp_editor = Some(DspEditor::new(index, config));
        self.dsp_error.clear();
        true
    }

    /// Closes the DSP editor, discarding unsaved edits.
    pub fn close_dsp_editor(&mut self) {
        self.dsp_editor = None;
        self.dsp_error.clear();
    }

    /// Returns the open DSP editor, if any.
    #[must_use]
    pub fn dsp_editor(&self) -> Option<&DspEditor> {
        self.dsp_editor.as_ref()
    }

    /// Returns the last validation error shown in the DSP panel.
    #[must_use]
    pub fn dsp_error(&self) -> &str {
        &self.dsp_error
    }

    /// Toggles a DSP stage in the open editor.
    ///
    /// Returns `false` when the editor is closed, the stage name is unknown or
    /// the stage toggle is not applicable.
    pub fn dsp_toggle_stage(&mut self, stage: &str, enabled: bool) -> bool {
        let Some(editor) = self.dsp_editor.as_mut() else {
            return false;
        };
        match editor.set_stage_enabled(stage, enabled) {
            Ok(()) => {
                self.dsp_error.clear();
                true
            },
            Err(error) => {
                self.dsp_error = error.to_string();
                false
            },
        }
    }

    /// Sets one numeric DSP parameter in the open editor.
    ///
    /// The value is clamped to the stage range; NaN, infinite values and
    /// unknown names are rejected.
    pub fn dsp_set_param(&mut self, param: &str, value: f32) -> bool {
        let Some(editor) = self.dsp_editor.as_mut() else {
            return false;
        };
        match editor.set_param(param, value) {
            Ok(()) => {
                self.dsp_error.clear();
                true
            },
            Err(error) => {
                self.dsp_error = error.to_string();
                false
            },
        }
    }

    /// Edits one field of an EQ band in the open editor.
    pub fn dsp_set_eq_band(&mut self, band: usize, field: &str, value: f32) -> bool {
        let Some(editor) = self.dsp_editor.as_mut() else {
            return false;
        };
        match editor.set_eq_band(band, field, value) {
            Ok(()) => {
                self.dsp_error.clear();
                true
            },
            Err(error) => {
                self.dsp_error = error.to_string();
                false
            },
        }
    }

    /// Discards the edits of the open editor (restores the baseline).
    pub fn dsp_reset(&mut self) -> bool {
        let Some(editor) = self.dsp_editor.as_mut() else {
            return false;
        };
        editor.reset();
        self.dsp_error.clear();
        true
    }

    /// Validates the open draft, stores it in the profile entry, publishes it
    /// to the engine (when attached) and closes the panel.
    ///
    /// Returns `false` (leaving the editor open and the previous configuration
    /// untouched) when the editor is closed or `rm-dsp` rejects the draft.
    pub fn dsp_commit(&mut self) -> bool {
        let Some(editor) = self.dsp_editor.as_ref() else {
            return false;
        };
        let sample_rate = rm_audio::types::SAMPLE_RATE_HZ;
        let validated = match editor.validated(sample_rate) {
            Ok(config) => *config,
            Err(error) => {
                self.dsp_error = error.to_string();
                return false;
            },
        };
        let index = editor.channel_index();
        let Some(channel) = self.channels.get(index) else {
            self.dsp_error = "channel no longer exists".to_owned();
            return false;
        };
        let guid = channel.session_guid.clone();
        let session_id = channel.session_id;
        if let Some(guid) = guid {
            self.dsp_configs.insert(guid.clone(), validated);
            if let Some(profile) = self.profile.channels.get_mut(&guid) {
                profile.dsp = validated;
            }
        }
        if let (Some(id), Some(sink)) = (session_id, &self.live_dsp_sink) {
            sink.publish(id, validated);
        }
        if let Some(editor) = self.dsp_editor.as_mut() {
            editor.mark_committed();
        }
        self.dsp_editor = None;
        self.dsp_error.clear();
        self.status_text = "DSP applied".to_owned();
        true
    }

    /// Builds the Slint view-model of the open DSP editor.
    ///
    /// Returns the default (empty) model when the editor is closed.
    #[must_use]
    pub fn dsp_model(&self) -> DspModel {
        let Some(editor) = &self.dsp_editor else {
            return DspModel::default();
        };
        let draft = editor.draft();
        let stages = vec![
            stage_model("gain", "Gain", editor.stage_enabled("gain")),
            stage_model("gate", "Gate", draft.gate_enabled),
            stage_model("deesser", "De-esser", draft.deesser_enabled),
            stage_model("eq", "EQ", draft.eq_enabled),
            stage_model("compressor", "Compressor", draft.comp_enabled),
            stage_model("limiter", "Limiter", draft.limiter_enabled),
        ];
        let sliders = vec![
            slider_model(
                "gain_db",
                "Gain (dB)",
                draft.gain_db,
                EDITOR_MIN_GAIN_DB,
                EDITOR_MAX_GAIN_DB,
                "dB",
            ),
            slider_model(
                "gate_threshold_db",
                "Gate thresh",
                draft.gate_threshold_db,
                -96.0,
                0.0,
                "dB",
            ),
            slider_model(
                "comp_threshold_db",
                "Comp thresh",
                draft.comp_threshold_db,
                -96.0,
                0.0,
                "dB",
            ),
            slider_model(
                "comp_ratio",
                "Comp ratio",
                draft.comp_ratio,
                1.0,
                100.0,
                ":1",
            ),
            slider_model(
                "limiter_ceiling_db",
                "Limiter ceil",
                draft.limiter_ceiling_db,
                -60.0,
                0.0,
                "dB",
            ),
            slider_model(
                "ducking_reduction_db",
                "Ducking red",
                draft.ducking_reduction_db,
                -60.0,
                0.0,
                "dB",
            ),
        ];
        let eq_bands: Vec<EqBandModel> = draft
            .eq_bands
            .iter()
            .enumerate()
            .map(|(index, band)| EqBandModel {
                label: format!("Band {}", index + 1).as_str().into(),
                freq: band.freq_hz,
                freq_text: format!("{:.0} Hz", band.freq_hz).as_str().into(),
                gain: band.gain_db,
                gain_text: format!("{:+.1} dB", band.gain_db).as_str().into(),
                enabled: band.enabled,
            })
            .collect();
        DspModel {
            dirty: editor.is_dirty(),
            error_text: self.dsp_error.as_str().into(),
            stages: slint::ModelRc::new(slint::VecModel::from(stages)),
            sliders: slint::ModelRc::new(slint::VecModel::from(sliders)),
            eq_bands: slint::ModelRc::new(slint::VecModel::from(eq_bands)),
        }
    }

    /// Publishes the DSP panel state to the window (`set_dsp_*` properties).
    pub fn refresh_dsp_panel(&self, ui: &MainWindow) {
        let Some(editor) = &self.dsp_editor else {
            ui.set_dsp_active(false);
            ui.set_dsp_channel_name("".into());
            return;
        };
        let name = self
            .channels
            .get(editor.channel_index())
            .map_or_else(String::new, |channel| channel.name.clone());
        ui.set_dsp_active(true);
        ui.set_dsp_channel_name(name.as_str().into());
        ui.set_dsp(self.dsp_model());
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
        ordered.sort_by_key(|channel| channel.order);
        self.channels = ordered
            .into_iter()
            .map(|channel| ChannelViewModel::from_profile(channel, "Unknown"))
            .collect();
        self.dsp_configs = dsp_map_from_profile(&loaded);
        self.dsp_editor = None;
        self.dsp_error.clear();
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

    /// Returns the dBFS peak read-out of the Monitor Bus master (§0.6).
    #[must_use]
    pub fn master_monitor_peak_text(&self) -> String {
        dbfs_text(linear_to_dbfs(self.master_monitor_peak_l))
    }

    /// Returns the dBFS peak read-out of the Stream Bus master (§0.6).
    #[must_use]
    pub fn master_stream_peak_text(&self) -> String {
        dbfs_text(linear_to_dbfs(self.master_stream_peak_l))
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
    pub fn apply_channel_profile(
        &mut self,
        id: rm_audio::types::SessionId,
        profile: &ChannelProfile,
    ) -> bool {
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
        channel.visible = profile.visible;
        channel.pending = false;
        if let Some(registry) = &self.live_registry {
            if let Some(state) = registry.get(id) {
                crate::audio_bridge::mirror_visible(&state, profile.visible);
            }
        }
        if let Some(guid) = &channel.session_guid {
            self.dsp_configs.insert(guid.clone(), profile.dsp);
        }
        true
    }

    /// Republishes the meter values and master levels to the window.
    ///
    /// Called on the 20 Hz UI refresh timer. The audio thread writes the
    /// `AtomicF32` meters without notifying the UI, so this is where the UI
    /// picks them up (`refresh_channels` republishes the channel model only
    /// when the channel list actually changed).
    pub fn refresh_meters(&self, ui: &MainWindow, refresh_channels: bool) {
        // §0.6: the Slint meter properties carry dBFS, not the linear peaks the
        // engine stores in its `AtomicF32`s.
        ui.set_master_monitor_peak_l(linear_to_dbfs(self.master_monitor_peak_l));
        ui.set_master_monitor_peak_r(linear_to_dbfs(self.master_monitor_peak_r));
        ui.set_master_stream_peak_l(linear_to_dbfs(self.master_stream_peak_l));
        ui.set_master_stream_peak_r(linear_to_dbfs(self.master_stream_peak_r));
        ui.set_master_monitor_peak_text(self.master_monitor_peak_text().as_str().into());
        ui.set_master_stream_peak_text(self.master_stream_peak_text().as_str().into());
        if refresh_channels {
            ui.set_channels(slint::ModelRc::new(slint::VecModel::from(
                self.channel_model(),
            )));
        }
        self.publish_labels(ui);
        self.publish_theme(ui);
        self.publish_view_mode(ui);
        ui.set_exclusive_active(self.exclusive_active());
        ui.set_exclusive_owner(self.exclusive_owner_label().as_str().into());
        ui.set_plugin_enabled(self.plugin_feature_enabled());
        ui.set_plugin_status(self.plugin_status_label().as_str().into());
        self.publish_notice(ui);
        if self.settings_open {
            self.publish_settings(ui);
        }
    }

    // ======================================================================
    // SETTINGS PANEL (§0.6, §0.8, §0.11)
    // ======================================================================

    /// Opens the Settings overlay and returns the refreshed draft.
    pub fn open_settings(&mut self) {
        self.settings_open = true;
        self.settings_profile_name = self.profile.name.clone();
        self.settings_monitor_device = self.profile.monitor_device_id.clone().unwrap_or_default();
        self.settings_stream_device = self.profile.stream_device_id.clone().unwrap_or_default();
        if self.settings_export_path.is_empty() {
            self.settings_export_path = self.default_export_path().display().to_string();
        }
        self.settings_status = self.translate("settings.status", "Settings applied");
    }

    /// Returns the path proposed for "export active profile" (§0.1):
    /// `exports\<profile name>.toml` under the RustMixer data directory.
    #[must_use]
    pub fn default_export_path(&self) -> PathBuf {
        self.paths
            .base
            .join("exports")
            .join(format!("{}.toml", self.profile.name))
    }

    /// Closes the Settings overlay.
    pub fn close_settings(&mut self) {
        self.settings_open = false;
    }

    /// Switches the theme of the active profile (`"Dark"` / `"Light"` /
    /// `"System"` / `"Custom"`).
    ///
    /// Returns `false` for an unknown label (no change). A `Custom` choice
    /// keeps the palette path currently stored in the profile.
    pub fn set_theme_choice(&mut self, label: &str) -> bool {
        let path = crate::settings::theme_path(&self.profile.ui_theme).to_owned();
        let Some(theme) = crate::settings::parse_theme_choice(label, &path) else {
            return false;
        };
        self.profile.ui_theme = theme;
        self.settings_status = self.translate("settings.status", "Settings applied");
        true
    }

    /// Stores the `palette.toml` path of the `Custom` theme.
    ///
    /// Switching from another theme to `Custom` through the theme row also
    /// creates the `Custom` variant with this path; the path is trimmed and an
    /// empty value falls back to the default palette file name.
    pub fn set_theme_path(&mut self, path: &str) -> bool {
        let trimmed = path.trim();
        let palette_toml_path = if trimmed.is_empty() {
            crate::settings::DEFAULT_PALETTE_FILE.to_owned()
        } else {
            trimmed.to_owned()
        };
        match &mut self.profile.ui_theme {
            rm_config::types::UiTheme::Custom {
                palette_toml_path: current,
            } => {
                *current = palette_toml_path;
            },
            other => {
                *other = rm_config::types::UiTheme::Custom { palette_toml_path };
            },
        }
        true
    }

    /// Switches the UI language of the active profile (`"en"` / `"es"`).
    ///
    /// Returns `false` for an unsupported tag (no change) so a stray callback
    /// argument cannot leave the profile with a language the UI cannot load.
    pub fn set_ui_language(&mut self, language: &str) -> bool {
        let supported = crate::config_bridge::SUPPORTED_LANGUAGES.contains(&language);
        if !supported {
            return false;
        }
        self.profile.ui_language = language.to_owned();
        self.status_text = self.translate("app.status-ready", "ready");
        self.settings_status = self.translate("settings.status", "Settings applied");
        true
    }

    /// Switches the view mode from the panel choice name (`"FullColumn"` /
    /// `"Compact"` / `"Mini"`).
    ///
    /// Returns `false` for an unknown name.
    pub fn set_view_mode_choice(&mut self, name: &str) -> bool {
        let Some(mode) = crate::settings::parse_view_mode(name) else {
            return false;
        };
        self.set_view_mode(mode);
        self.settings_status = self.translate("settings.status", "Settings applied");
        true
    }

    /// Toggles `BackupConfig::auto_backup_on_close` (§0.8).
    pub fn toggle_backup_auto(&mut self) -> bool {
        self.profile.backup.auto_backup_on_close = !self.profile.backup.auto_backup_on_close;
        self.settings_status = self.translate("settings.status", "Settings applied");
        true
    }

    /// Steps `BackupConfig::max_age_days` by `delta` (±1) and clamps it to
    /// `BACKUP_DAYS_MIN..=BACKUP_DAYS_MAX` (§0.8 "Umbral configurable").
    pub fn step_backup_days(&mut self, delta: i32) -> u32 {
        self.profile.backup.max_age_days = crate::settings::stepped_u32(
            self.profile.backup.max_age_days,
            delta,
            crate::settings::BACKUP_DAYS_MIN,
            crate::settings::BACKUP_DAYS_MAX,
        );
        self.settings_status = self.translate("settings.status", "Settings applied");
        self.profile.backup.max_age_days
    }

    /// Steps `BackupConfig::max_files` by `delta` (±1) and clamps it to
    /// `BACKUP_FILES_MIN..=BACKUP_FILES_MAX` (§0.8 "Umbral configurable").
    pub fn step_backup_files(&mut self, delta: i32) -> u32 {
        self.profile.backup.max_files = crate::settings::stepped_u32(
            self.profile.backup.max_files,
            delta,
            crate::settings::BACKUP_FILES_MIN,
            crate::settings::BACKUP_FILES_MAX,
        );
        self.settings_status = self.translate("settings.status", "Settings applied");
        self.profile.backup.max_files
    }

    /// Toggles diagnostic WAV recording (`AudioEngineConfig::diagnostic_wav`).
    ///
    /// Returns the new value. The engine handle created at startup keeps the
    /// configuration it was built with; `rustmixer.exe` reads the preference
    /// from `RUSTMIXER_DIAGNOSTIC_WAV` (see [`crate::cli::engine_config`]) and
    /// the Settings panel stores the same preference in the profile so the
    /// status line can report whether the `diagnostics` feature is compiled
    /// in.
    pub fn toggle_diagnostic_wav(&mut self) -> bool {
        let enabled = !self.diagnostic_wav;
        self.diagnostic_wav = enabled;
        self.settings_status = if enabled {
            self.translate(
                "settings.diag-enabled",
                "diagnostic WAV recording enabled (needs the 'diagnostics' feature)",
            )
        } else {
            self.translate(
                "settings.diag-disabled",
                "diagnostic WAV recording disabled",
            )
        };
        enabled
    }

    /// Updates one global hotkey binding (`HotkeyMap` slot identified by `key`).
    ///
    /// An empty binding clears the slot. Returns `false` for an unknown key.
    pub fn set_hotkey(&mut self, key: &str, binding: &str) -> bool {
        let changed = crate::settings::set_hotkey_binding(&mut self.profile.hotkeys, key, binding);
        if changed {
            self.settings_hotkeys_dirty = true;
            self.settings_status = self.translate("settings.status", "Settings applied");
        }
        changed
    }

    /// Sets the Monitor Bus output device from the Settings panel (§3.3).
    ///
    /// An empty id selects the system default device. The choice is stored in
    /// the profile and forwarded to the engine, which restarts the render
    /// client on the new endpoint.
    pub fn set_settings_monitor_device(&mut self, device_id: &str) {
        self.set_monitor_device(device_id);
        self.settings_monitor_device = self.profile.monitor_device_id.clone().unwrap_or_default();
        self.settings_status = self.translate("settings.status", "Settings applied");
    }

    /// Sets the Stream Bus output device from the Settings panel (§3.3).
    ///
    /// An empty id selects the `"RustMixer Stream"` virtual device.
    pub fn set_settings_stream_device(&mut self, device_id: &str) {
        self.set_stream_device(device_id);
        self.settings_stream_device = self.profile.stream_device_id.clone().unwrap_or_default();
        self.settings_status = self.translate("settings.status", "Settings applied");
    }

    /// Stores the path the Settings panel exports the active profile to.
    pub fn set_settings_export_path(&mut self, path: &str) {
        self.settings_export_path = path.trim().to_owned();
    }

    /// Deletes the profile at `index` of the Settings list (§3.3, §0.8).
    ///
    /// The active profile is flagged in the list and is never deleted; a
    /// profile that does not exist anymore is treated as already gone.
    ///
    /// Returns `true` when the list changed.
    pub fn delete_settings_profile(&mut self, index: usize) -> bool {
        let names = self.available_profiles();
        let Some(name) = names.get(index).cloned() else {
            self.settings_status = self.translate("settings.status-error", "Invalid value");
            return false;
        };
        if name == self.profile.name {
            self.settings_status = self.translate(
                "settings.profile-delete-active",
                "The active profile cannot be deleted",
            );
            return false;
        }
        match self.delete_profile_named(&name) {
            Ok(_) => {
                self.settings_status = format!(
                    "{}: {name}",
                    self.translate("settings.profile-deleted", "profile deleted")
                );
                true
            },
            Err(error) => {
                tracing::warn!(%error, profile = %name, "profile deletion failed");
                self.settings_status = self.translate("settings.status-error", "Invalid value");
                false
            },
        }
    }

    /// Exports the active profile to the path typed in the Settings panel
    /// (§0.1 "exportación de perfiles"; `.json` writes JSON, anything else
    /// TOML).
    ///
    /// With an empty path the proposed path of [`AppState::default_export_path`]
    /// is used, so one click always produces a file.
    ///
    /// Returns `true` when the file was written.
    pub fn export_settings_profile(&mut self) -> bool {
        let typed = self.settings_export_path.trim().to_owned();
        let target = if typed.is_empty() {
            let proposed = self.default_export_path();
            self.settings_export_path = proposed.display().to_string();
            proposed
        } else {
            PathBuf::from(typed)
        };
        if let Some(parent) = target.parent() {
            if !parent.as_os_str().is_empty() {
                if let Err(error) = std::fs::create_dir_all(parent) {
                    tracing::warn!(
                        %error,
                        path = %parent.display(),
                        "profile export directory was not created"
                    );
                    self.settings_status = self.translate("settings.status-error", "Invalid value");
                    return false;
                }
            }
        }
        match self.export_active_profile(&target) {
            Ok(path) => {
                self.settings_status = format!(
                    "{}: {}",
                    self.translate("settings.profile-exported", "profile exported"),
                    path.display()
                );
                true
            },
            Err(error) => {
                tracing::warn!(%error, path = %target.display(), "profile export failed");
                self.settings_status = self.translate("settings.status-error", "Invalid value");
                false
            },
        }
    }

    /// Consumes the "hotkey map changed" flag (set by [`AppState::set_hotkey`]).
    ///
    /// The UI thread calls this on its timer: when it returns `true`,
    /// `HotkeyManager::replace` re-registers the profile's bindings.
    pub fn take_hotkeys_dirty(&mut self) -> bool {
        let dirty = self.settings_hotkeys_dirty;
        self.settings_hotkeys_dirty = false;
        dirty
    }

    /// Stores the draft name typed in the profile-name field.
    pub fn set_settings_profile_name(&mut self, name: &str) {
        self.settings_profile_name = name.trim().to_owned();
    }

    /// Saves the active profile under the draft name (`save_profile_as`) and
    /// refreshes the profiles list.
    ///
    /// # Errors
    ///
    /// Returns the [`ConfigError`] raised by the profile writer (invalid name
    /// or I/O failure); the status line shows the error.
    pub fn save_settings_profile_as(&mut self) -> Result<PathBuf, ConfigError> {
        let name = self.settings_profile_name.clone();
        match self.save_profile_as(&name) {
            Ok(path) => {
                self.settings_status = self.translate("settings.profile-saved", "profile saved");
                Ok(path)
            },
            Err(error) => {
                self.settings_status = format!(
                    "{}: {}",
                    self.translate("settings.status-error", "Invalid value"),
                    error
                );
                Err(error)
            },
        }
    }

    /// Loads the named profile from disk (`switch_profile`) and keeps the
    /// panel pointing at it.
    ///
    /// Returns `false` when the profile cannot be loaded; the status line
    /// shows the error.
    pub fn choose_settings_profile(&mut self, name: &str) -> bool {
        match self.switch_profile(name) {
            Ok(()) => {
                self.settings_profile_name = self.profile.name.clone();
                self.settings_status = self.translate("settings.status", "Settings applied");
                true
            },
            Err(error) => {
                self.settings_status = format!(
                    "{}: {}",
                    self.translate("settings.status-error", "Invalid value"),
                    error
                );
                false
            },
        }
    }

    /// Publishes the whole Settings draft to the window.
    pub fn publish_settings(&self, ui: &MainWindow) {
        ui.set_settings_open(self.settings_open);
        ui.set_settings_theme(crate::settings::theme_label(&self.profile.ui_theme).into());
        ui.set_settings_theme_path(crate::settings::theme_path(&self.profile.ui_theme).into());
        ui.set_settings_language(self.language().into());
        ui.set_settings_view_mode(
            crate::settings::view_mode_name(&self.profile.ui_view_mode).into(),
        );
        ui.set_settings_backup_auto(self.profile.backup.auto_backup_on_close);
        ui.set_settings_backup_days_text(self.profile.backup.max_age_days.to_string().into());
        ui.set_settings_backup_files_text(self.profile.backup.max_files.to_string().into());
        ui.set_settings_diagnostic_wav(self.diagnostic_wav);
        ui.set_settings_status(self.settings_status.as_str().into());
        ui.set_settings_profile_name(self.settings_profile_name.as_str().into());
        ui.set_settings_monitor_device(self.settings_monitor_device.as_str().into());
        ui.set_settings_stream_device(self.settings_stream_device.as_str().into());
        ui.set_settings_export_path(self.settings_export_path.as_str().into());
        // The two bus headers show the device they render to (§3.3), so a
        // device edit made in the panel is reflected on the window as well.
        ui.set_monitor_device(self.monitor_device_label().as_str().into());
        ui.set_stream_device(self.stream_device_label().as_str().into());
        let mut labels = crate::settings::settings_labels(self.language());
        labels.hidden_channels = crate::settings::hidden_channels_label(
            labels.hidden_channels.as_str(),
            self.hidden_channel_count(),
        )
        .into();
        ui.set_settings_labels(labels);
        ui.set_settings_hotkeys(slint::ModelRc::new(slint::VecModel::from(
            crate::settings::hotkey_rows(self.language(), &self.profile.hotkeys),
        )));
        let names = self.available_profiles();
        ui.set_settings_profiles(slint::ModelRc::new(slint::VecModel::from(
            crate::settings::profile_entries(&names, &self.profile.name),
        )));
        ui.set_settings_hidden_channels(slint::ModelRc::new(slint::VecModel::from(
            self.hidden_channel_model(),
        )));
    }

    /// Builds the Slint model of the channels hidden from the strip row.
    #[must_use]
    pub fn hidden_channel_model(&self) -> Vec<HiddenChannelModel> {
        crate::settings::hidden_channel_rows(
            self.channels
                .iter()
                .enumerate()
                .map(|(index, channel)| (index, channel.name.as_str(), channel.visible)),
        )
    }

    /// Resolves the active profile theme into the palette the window shows
    /// (§0.6): `Dark`, `Light`, `System` (dark) or `Custom` (`palette.toml`).
    #[must_use]
    pub fn active_palette(&self) -> crate::theme::ThemePalette {
        crate::theme::resolve_palette(&self.profile.ui_theme, &self.paths.profiles)
    }

    /// Resolves the active profile view mode into window geometry (§0.6).
    #[must_use]
    pub fn view_mode_layout(&self) -> crate::theme::ViewModeLayout {
        crate::theme::view_mode_layout(&self.profile.ui_view_mode)
    }

    /// Applies the profile view mode to the window: geometry and which rows
    /// are visible (`Mini` shows only the master buses).
    pub fn publish_view_mode(&self, ui: &MainWindow) {
        let layout = self.view_mode_layout();
        ui.set_view_width(layout.width);
        ui.set_view_height(layout.height);
        ui.set_show_channels(layout.show_channels);
        ui.set_show_toolbars(layout.show_toolbars);
    }

    /// Cycles `FullColumn → Compact → Mini → FullColumn` and applies it.
    pub fn toggle_view_mode(&mut self) {
        let next = crate::theme::next_view_mode(&self.profile.ui_view_mode);
        self.set_view_mode(next);
    }

    /// Sets the view mode, persists it in the active profile and returns it.
    pub fn set_view_mode(
        &mut self,
        mode: rm_config::types::UiViewMode,
    ) -> rm_config::types::UiViewMode {
        self.profile.ui_view_mode = mode;
        self.profile.ui_view_mode.clone()
    }

    /// Toggles between `Mini` and `FullColumn` (the hotkey action, §0.6).
    pub fn toggle_mini_mode(&mut self) {
        if self.profile.ui_view_mode == rm_config::types::UiViewMode::Mini {
            self.set_view_mode(rm_config::types::UiViewMode::FullColumn);
        } else {
            self.set_view_mode(rm_config::types::UiViewMode::Mini);
        }
    }

    /// Publishes the resolved theme palette to the window (§0.6).
    pub fn publish_theme(&self, ui: &MainWindow) {
        let palette = self.active_palette();
        let color = slint::Color::from_argb_encoded;
        ui.set_theme_bg(color(palette.bg));
        ui.set_theme_surface(color(palette.surface));
        ui.set_theme_surface_raised(color(palette.surface_raised));
        ui.set_theme_border(color(palette.border));
        ui.set_theme_text(color(palette.text));
        ui.set_theme_text_muted(color(palette.text_muted));
        ui.set_theme_accent(color(palette.accent));
        ui.set_theme_meter_track(color(palette.meter_track));
        ui.set_theme_meter_ok(color(palette.meter_ok));
        ui.set_theme_meter_warn(color(palette.meter_warn));
        ui.set_theme_meter_hot(color(palette.meter_hot));
        ui.set_theme_clip(color(palette.clip));
        ui.set_theme_error(color(palette.error));
    }

    /// Publishes the translated labels of the active language (§6.4).
    pub fn publish_labels(&self, ui: &MainWindow) {
        let labels = self.ui_labels();
        ui.set_monitor_bus_title(labels.monitor_bus.as_str().into());
        ui.set_stream_bus_title(labels.stream_bus.as_str().into());
        ui.set_stream_unavailable_text(labels.stream_unavailable.as_str().into());
        ui.set_channel_mute_text(labels.mute.as_str().into());
        ui.set_channel_muted_text(labels.muted.as_str().into());
        ui.set_channel_pending_text(labels.pending.as_str().into());
        ui.set_channel_loop_text(labels.loop_warning.as_str().into());
    }

    /// Copies the whole view state into the Slint window properties.
    pub fn sync_to_window(&self, ui: &MainWindow) {
        ui.set_stream_bus_enabled(self.stream_bus_enabled);
        ui.set_status_text(self.status_text.as_str().into());
        ui.set_master_monitor_volume(self.master_monitor_vol);
        ui.set_master_monitor_muted(self.master_monitor_muted);
        ui.set_master_stream_volume(self.master_stream_vol);
        ui.set_master_stream_muted(self.master_stream_muted);
        ui.set_master_monitor_volume_text(self.master_monitor_volume_text().as_str().into());
        ui.set_master_stream_volume_text(self.master_stream_volume_text().as_str().into());
        ui.set_master_monitor_peak_l(linear_to_dbfs(self.master_monitor_peak_l));
        ui.set_master_monitor_peak_r(linear_to_dbfs(self.master_monitor_peak_r));
        ui.set_master_stream_peak_l(linear_to_dbfs(self.master_stream_peak_l));
        ui.set_master_stream_peak_r(linear_to_dbfs(self.master_stream_peak_r));
        ui.set_master_monitor_peak_text(self.master_monitor_peak_text().as_str().into());
        ui.set_master_stream_peak_text(self.master_stream_peak_text().as_str().into());
        ui.set_channels(slint::ModelRc::new(slint::VecModel::from(
            self.channel_model(),
        )));
        self.publish_labels(ui);
        self.publish_theme(ui);
        self.publish_view_mode(ui);
        ui.set_exclusive_active(self.exclusive_active());
        ui.set_exclusive_owner(self.exclusive_owner_label().as_str().into());
        ui.set_plugin_enabled(self.plugin_feature_enabled());
        ui.set_plugin_status(self.plugin_status_label().as_str().into());
        self.publish_notice(ui);
        self.publish_settings(ui);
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
                let key = guid.0.clone();

                // §0.6: a known app (a profile entry already exists for this
                // `SessionInstanceIdentifier`) auto-applies its saved profile;
                // a never-seen session is shown in the "pending" state.
                if let Some(profile) = self.profile.channels.get(&key).cloned() {
                    let mut channel = ChannelViewModel::from_profile(&profile, display_name);
                    channel.session_id = Some(*id);
                    channel.session_guid = Some(key.clone());
                    channel.pending = false;
                    channel.loop_warning = loop_warning;
                    let visible = channel.visible;
                    // §0.10: OBS is never routed to the Stream Bus (anti-loop),
                    // even if an older profile had stored the Stream bus.
                    if loop_warning && channel.bus == BusKind::Stream {
                        channel.bus = BusKind::Monitor;
                    }
                    self.dsp_configs.insert(key.clone(), profile.dsp);
                    self.channels.push(channel);
                    if let Some(registry) = &self.live_registry {
                        if let Some(state) = registry.get(*id) {
                            crate::audio_bridge::mirror_visible(&state, visible);
                        }
                    }
                    self.status_text = format!("known session: {display_name}");
                    return true;
                }

                self.channels.push(ChannelViewModel {
                    session_id: Some(*id),
                    session_guid: Some(key.clone()),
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
                    exclusive: false,
                    plugin_id: String::new(),
                    plugin_bypassed: false,
                    visible: true,
                });
                let entry = self.profile.channels.entry(key.clone()).or_insert_with(|| {
                    let mut profile = ChannelProfile::for_session(guid.clone());
                    profile.custom_name = Some(display_name.clone());
                    profile
                });
                entry.bus = BusKind::Monitor;
                self.dsp_configs.entry(key).or_insert(entry.dsp);
                // §0.6 "Option C": a brand-new app stays in the "pending" state
                // and raises a non-intrusive notice (the status line, never a
                // modal dialog).
                let notice = self.new_session_notice(display_name);
                self.push_notice(notice);
                true
            },
            SessionEvent::Disappeared { id } => {
                let before = self.channels.len();
                self.channels.retain(|c| c.session_id != Some(*id));
                // An exclusive owner that disappeared must release the output,
                // otherwise every other session would stay suspended.
                if self
                    .exclusive_owner
                    .as_ref()
                    .is_some_and(|owner| owner.session_id == *id)
                {
                    let _ = self.leave_exclusive();
                    self.status_text = "exclusive mode off: owner session ended".to_owned();
                }
                self.channels.len() != before
            },
            SessionEvent::ObsLoopWarning { id } => {
                // §0.10: the badge is driven by the event as well as by the
                // Appeared `exe_path` heuristic; OBS is forced off the Stream
                // Bus so a capture loop can never be created.
                if let Some(channel) = self.channels.iter_mut().find(|c| c.session_id == Some(*id))
                {
                    channel.loop_warning = true;
                    if channel.bus == BusKind::Stream {
                        channel.bus = BusKind::Monitor;
                    }
                }
                self.status_text = "OBS detected: loop warning".to_owned();
                true
            },
            SessionEvent::SessionError { id, message } => {
                if let Some(channel) = self.channels.iter_mut().find(|c| c.session_id == Some(*id))
                {
                    channel.has_error = true;
                }
                self.status_text = format!("session error: {message}");
                true
            },
            SessionEvent::CrashRecovered => {
                let recovered = self.translate("app.crash-recovered", "recovered from crash");
                self.status_text = match &self.crash_recovery_log {
                    Some(path) => format!(
                        "{recovered} ({}: {})",
                        self.translate("app.log", "log"),
                        path.display()
                    ),
                    None => recovered,
                };
                false
            },
            SessionEvent::DefaultDeviceChanged { new_device_id } => {
                // §3.1: "For hot changes (e.g. device change), send
                // `SessionEvent::DefaultDeviceChanged` and the engine restarts
                // the render client." The engine drops its old render client
                // and opens the new default endpoint, keeping the same mix.
                // An explicit `monitor_device_id` in the profile still wins,
                // and the saved profile choice is left alone either way.
                let restarted = self
                    .device_restart_sink
                    .as_ref()
                    .is_some_and(|sink| sink.restart(new_device_id));
                self.monitor_device_changed_to = Some(new_device_id.clone());
                self.status_text = if restarted {
                    format!("output device changed, render client restarted: {new_device_id}")
                } else {
                    format!("default output device changed: {new_device_id}")
                };
                false
            },
            SessionEvent::AutoConfigured { id, profile } => {
                self.apply_channel_profile(*id, profile)
            },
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
        save_profile(&self.paths, &self.with_saved_dsp())
    }

    /// Returns a copy of the active profile with the in-memory DSP chains
    /// written into the channel entries (a guide-less channel still gets its
    /// chain saved once it has an entry).
    fn with_saved_dsp(&self) -> AppProfile {
        let mut profile = self.profile.clone();
        for (guid, config) in &self.dsp_configs {
            if let Some(entry) = profile.channels.get_mut(guid) {
                entry.dsp = *config;
            }
        }
        profile
    }
}

/// Collects the saved DSP chain of every channel in `profile`.
fn dsp_map_from_profile(
    profile: &AppProfile,
) -> std::collections::HashMap<String, rm_dsp::types::DspConfig> {
    profile
        .channels
        .iter()
        .map(|(guid, channel)| (guid.clone(), channel.dsp))
        .collect()
}

/// Builds one stage toggle entry of the DSP panel.
fn stage_model(key: &str, label: &str, enabled: bool) -> StageModel {
    StageModel {
        key: key.into(),
        label: label.into(),
        enabled,
    }
}

/// Builds one parameter slider entry of the DSP panel.
fn slider_model(
    key: &str,
    label: &str,
    value: f32,
    min_value: f32,
    max_value: f32,
    unit: &str,
) -> SliderModel {
    SliderModel {
        key: key.into(),
        label: label.into(),
        value,
        value_text: format!("{value:.1} {unit}").as_str().into(),
        min_value,
        max_value,
    }
}

/// Formats a 0.0..=1.0 volume as the integer percentage shown in the UI.
#[must_use]
pub fn percent_text(volume: f32) -> String {
    let clamped = volume.clamp(0.0, 1.0);
    format!("{:.0}%", clamped * 100.0)
}

/// Floor of the VU meter scale, in dBFS (§0.6). Values at or below it fill
/// none of the meter bar.
// §6.2 exception: read by the unit tests and by the Slint handlers,
// which `cargo clippy` does not analyse.
#[allow(dead_code)]
pub const METER_FLOOR_DBFS: f32 = -60.0;

/// Converts a linear peak (0.0..=1.0 from the engine's `AtomicF32`) to dBFS.
///
/// §0.6 fixes the formula `20.0 * log10(val)` and requires `val == 0.0` to
/// map to -∞ dB (`f32::NEG_INFINITY`). Negative or NaN inputs — impossible
/// from the engine, but cheap to guard — also return -∞ so the meter never
/// shows a bogus bar.
#[must_use]
pub fn linear_to_dbfs(linear: f32) -> f32 {
    if linear <= 0.0 || linear.is_nan() {
        f32::NEG_INFINITY
    } else {
        20.0 * linear.log10()
    }
}

/// Maps a dBFS value onto the 0.0..=1.0 fill fraction of the VU meter bar.
///
/// The bar spans [`METER_FLOOR_DBFS`] (-60 dBFS) to 0 dBFS; values below the
/// floor (including -∞) fill nothing and values above 0 dBFS fill the bar
/// completely.
// §6.2 exception: read by the unit tests and by the Slint handlers,
// which `cargo clippy` does not analyse.
#[allow(dead_code)]
#[must_use]
pub fn dbfs_to_fraction(dbfs: f32) -> f32 {
    if !dbfs.is_finite() {
        return if dbfs.is_infinite() && dbfs.is_sign_positive() {
            1.0
        } else {
            0.0
        };
    }
    ((dbfs - METER_FLOOR_DBFS) / (0.0 - METER_FLOOR_DBFS)).clamp(0.0, 1.0)
}

/// Formats a dBFS value as the numeric read-out shown under the meters.
///
/// -∞ (a silent bus) renders as `"-inf dB"` instead of a non-finite number.
#[must_use]
pub fn dbfs_text(dbfs: f32) -> String {
    if dbfs.is_finite() {
        format!("{dbfs:.1} dB")
    } else if dbfs.is_infinite() && dbfs.is_sign_positive() {
        "+inf dB".to_owned()
    } else {
        "-inf dB".to_owned()
    }
}

/// Short label of a view mode for the status line (§0.6).
#[must_use]
pub fn view_mode_label(mode: &rm_config::types::UiViewMode) -> &'static str {
    match mode {
        rm_config::types::UiViewMode::FullColumn => "Full Column",
        rm_config::types::UiViewMode::Compact => "Compact",
        rm_config::types::UiViewMode::Mini => "Mini",
    }
}

/// Human-readable bus label for the channel strip badge.
#[must_use]
pub fn bus_label(bus: BusKind) -> &'static str {
    match bus {
        BusKind::Monitor => "Monitor",
        BusKind::Stream => "Stream",
    }
}

/// Applies one global-hotkey action to the state and mirrors the affected
/// master controls into the window.
///
/// Called from the hotkey timer on the UI thread; returns `true` when the
/// action changed the state (so the caller can republish the window).
pub fn apply_hotkey_action(
    state: &mut AppState,
    ui: &MainWindow,
    action: crate::hotkeys::HotkeyAction,
) -> bool {
    use crate::hotkeys::HotkeyAction;
    match action {
        HotkeyAction::ToggleMonitorMute => {
            if state.toggle_master_mute("Monitor") {
                ui.set_master_monitor_muted(state.master_monitor_muted);
                true
            } else {
                false
            }
        },
        HotkeyAction::ToggleStreamMute => {
            if state.toggle_master_mute("Stream") {
                ui.set_master_stream_muted(state.master_stream_muted);
                true
            } else {
                false
            }
        },
        HotkeyAction::VolumeUpMonitor => {
            let next =
                (state.master_monitor_vol + crate::hotkeys::HOTKEY_VOLUME_STEP).clamp(0.0, 1.0);
            if state.set_master_volume("Monitor", next) {
                ui.set_master_monitor_volume(state.master_monitor_vol);
                ui.set_master_monitor_volume_text(
                    state.master_monitor_volume_text().as_str().into(),
                );
                true
            } else {
                false
            }
        },
        HotkeyAction::VolumeDownMonitor => {
            let next =
                (state.master_monitor_vol - crate::hotkeys::HOTKEY_VOLUME_STEP).clamp(0.0, 1.0);
            if state.set_master_volume("Monitor", next) {
                ui.set_master_monitor_volume(state.master_monitor_vol);
                ui.set_master_monitor_volume_text(
                    state.master_monitor_volume_text().as_str().into(),
                );
                true
            } else {
                false
            }
        },
        HotkeyAction::ToggleMiniMode => {
            state.toggle_mini_mode();
            state.status_text = format!(
                "view mode: {}",
                view_mode_label(&state.profile.ui_view_mode)
            );
            ui.set_status_text(state.status_text.as_str().into());
            state.publish_view_mode(ui);
            true
        },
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
                ui.set_master_monitor_volume_text(
                    state.master_monitor_volume_text().as_str().into(),
                );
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

    ui.on_channel_visibility_toggled({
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
            let visible = state
                .channels
                .get(idx)
                .is_some_and(|channel| channel.visible);
            if state.set_channel_visible(idx, !visible) {
                ui.set_channels(slint::ModelRc::new(slint::VecModel::from(
                    state.channel_model(),
                )));
                state.publish_settings(&ui);
            }
        }
    });

    ui.on_notice_dismissed({
        let ui = weak_ui.clone();
        let state = Arc::clone(&state);
        move || {
            let Some(ui) = ui.upgrade() else {
                return;
            };
            let mut state = state.lock();
            if state.dismiss_notice() {
                state.publish_notice(&ui);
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
        let ui = weak_ui.clone();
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

    // --- Product 3: DSP editor panel callbacks -----------------------------
    ui.on_channel_dsp_requested({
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
            if state.open_dsp_editor(idx) {
                state.refresh_dsp_panel(&ui);
            }
        }
    });

    ui.on_dsp_stage_toggled({
        let ui = weak_ui.clone();
        let state = Arc::clone(&state);
        move |stage, enabled| {
            let Some(ui) = ui.upgrade() else {
                return;
            };
            let mut state = state.lock();
            let _ = state.dsp_toggle_stage(stage.as_str(), enabled);
            state.refresh_dsp_panel(&ui);
        }
    });

    ui.on_dsp_param_changed({
        let ui = weak_ui.clone();
        let state = Arc::clone(&state);
        move |param, value| {
            let Some(ui) = ui.upgrade() else {
                return;
            };
            let mut state = state.lock();
            let _ = state.dsp_set_param(param.as_str(), value);
            state.refresh_dsp_panel(&ui);
        }
    });

    ui.on_dsp_eq_band_changed({
        let ui = weak_ui.clone();
        let state = Arc::clone(&state);
        move |band, field, value| {
            let Some(ui) = ui.upgrade() else {
                return;
            };
            let Ok(band) = usize::try_from(band) else {
                return;
            };
            let mut state = state.lock();
            let _ = state.dsp_set_eq_band(band, field.as_str(), value);
            state.refresh_dsp_panel(&ui);
        }
    });

    ui.on_dsp_reset_requested({
        let ui = weak_ui.clone();
        let state = Arc::clone(&state);
        move || {
            let Some(ui) = ui.upgrade() else {
                return;
            };
            let mut state = state.lock();
            let _ = state.dsp_reset();
            state.refresh_dsp_panel(&ui);
        }
    });

    ui.on_dsp_commit_requested({
        let ui = weak_ui.clone();
        let state = Arc::clone(&state);
        move || {
            let Some(ui) = ui.upgrade() else {
                return;
            };
            let mut state = state.lock();
            let committed = state.dsp_commit();
            state.refresh_dsp_panel(&ui);
            ui.set_status_text(state.status_text.as_str().into());
            if committed {
                ui.set_channels(slint::ModelRc::new(slint::VecModel::from(
                    state.channel_model(),
                )));
            }
        }
    });

    ui.on_dsp_closed({
        let ui = weak_ui;
        let state = Arc::clone(&state);
        move || {
            let Some(ui) = ui.upgrade() else {
                return;
            };
            let mut state = state.lock();
            state.close_dsp_editor();
            state.refresh_dsp_panel(&ui);
        }
    });
}

/// Wires the Product 3 exclusive-mode controls (per-channel `EX` button and
/// the banner stop button) to `AppState`.
///
/// The banner and the per-channel flag are refreshed from the state after
/// every toggle so the window and the engine handle never disagree.
pub fn wire_exclusive_callbacks(ui: &MainWindow, state: Arc<Mutex<AppState>>) {
    let weak_ui = ui.as_weak();
    let state_for_toggle = Arc::clone(&state);
    ui.on_channel_exclusive_toggled(move |index| {
        let Some(ui) = weak_ui.upgrade() else {
            return;
        };
        let Ok(idx) = usize::try_from(index) else {
            return;
        };
        let mut state = state_for_toggle.lock();
        let _ = state.toggle_channel_exclusive(idx);
        refresh_exclusive_window(&ui, &state);
        ui.set_channels(slint::ModelRc::new(slint::VecModel::from(
            state.channel_model(),
        )));
        ui.set_status_text(state.status_text.as_str().into());
    });

    let weak_ui = ui.as_weak();
    let state_for_leave = Arc::clone(&state);
    ui.on_exclusive_leave_requested(move || {
        let Some(ui) = weak_ui.upgrade() else {
            return;
        };
        let mut state = state_for_leave.lock();
        let _ = state.leave_exclusive();
        refresh_exclusive_window(&ui, &state);
        ui.set_channels(slint::ModelRc::new(slint::VecModel::from(
            state.channel_model(),
        )));
        ui.set_status_text(state.status_text.as_str().into());
    });
}

/// Publishes the exclusive-mode banner state to the window.
pub fn refresh_exclusive_window(ui: &MainWindow, state: &AppState) {
    ui.set_exclusive_active(state.exclusive_active());
    ui.set_exclusive_owner(state.exclusive_owner_label().as_str().into());
}

/// Wires the Product 3 plugin strip and the per-channel plugin controls.
///
/// The plugin strip stays visible in every build: the channel badge cycles the
/// picker and the bypass button toggles the loaded plugin. In a build without
/// the `clap-plugins` feature the callbacks are no-ops and the strip shows the
/// "plugins disabled in this build" status (see [`AppState::plugin_status_label`]).
pub fn wire_plugin_callbacks(ui: &MainWindow, state: Arc<Mutex<AppState>>) {
    let weak_ui = ui.as_weak();
    let state_for_request = Arc::clone(&state);
    ui.on_channel_plugin_requested(move |index| {
        let Some(ui) = weak_ui.upgrade() else {
            return;
        };
        let Ok(idx) = usize::try_from(index) else {
            return;
        };
        let mut state = state_for_request.lock();
        let _ = state.cycle_channel_plugin(idx);
        ui.set_channels(slint::ModelRc::new(slint::VecModel::from(
            state.channel_model(),
        )));
        ui.set_status_text(state.status_text.as_str().into());
        ui.set_plugin_status(state.plugin_status_label().as_str().into());
    });

    let weak_ui = ui.as_weak();
    let state_for_bypass = Arc::clone(&state);
    ui.on_channel_plugin_bypass_toggled(move |index| {
        let Some(ui) = weak_ui.upgrade() else {
            return;
        };
        let Ok(idx) = usize::try_from(index) else {
            return;
        };
        let mut state = state_for_bypass.lock();
        let _ = state.toggle_channel_plugin_bypass(idx);
        ui.set_channels(slint::ModelRc::new(slint::VecModel::from(
            state.channel_model(),
        )));
        ui.set_status_text(state.status_text.as_str().into());
    });
}

/// Wires the Settings overlay controls (header button + panel callbacks) to
/// `AppState` (§0.6, §0.8, §0.11).
///
/// Every callback follows the same shape: lock the state, apply the
/// `&mut self` transition, republish the Settings draft (and the labels /
/// theme / view mode, which may have changed with it), then the status line.
pub fn wire_settings_callbacks(ui: &MainWindow, state: Arc<Mutex<AppState>>) {
    let weak_ui = ui.as_weak();
    let state_for_open = Arc::clone(&state);
    ui.on_settings_open_requested(move || {
        let Some(ui) = weak_ui.upgrade() else {
            return;
        };
        let mut state = state_for_open.lock();
        state.open_settings();
        state.publish_settings(&ui);
    });

    let weak_ui = ui.as_weak();
    let state_for_close = Arc::clone(&state);
    ui.on_settings_closed(move || {
        let Some(ui) = weak_ui.upgrade() else {
            return;
        };
        let mut state = state_for_close.lock();
        state.close_settings();
        state.publish_settings(&ui);
    });

    let weak_ui = ui.as_weak();
    let state_for_theme = Arc::clone(&state);
    ui.on_settings_theme_chosen(move |label| {
        let Some(ui) = weak_ui.upgrade() else {
            return;
        };
        let mut state = state_for_theme.lock();
        if state.set_theme_choice(label.as_str()) {
            state.publish_settings(&ui);
            state.publish_theme(&ui);
        }
    });

    let weak_ui = ui.as_weak();
    let state_for_path = Arc::clone(&state);
    ui.on_settings_theme_path_changed(move |path| {
        let Some(ui) = weak_ui.upgrade() else {
            return;
        };
        let mut state = state_for_path.lock();
        if state.set_theme_path(path.as_str()) {
            state.publish_settings(&ui);
            state.publish_theme(&ui);
        }
    });

    let weak_ui = ui.as_weak();
    let state_for_language = Arc::clone(&state);
    ui.on_settings_language_chosen(move |language| {
        let Some(ui) = weak_ui.upgrade() else {
            return;
        };
        let mut state = state_for_language.lock();
        if state.set_ui_language(language.as_str()) {
            state.publish_labels(&ui);
            state.publish_settings(&ui);
            ui.set_status_text(state.status_text.as_str().into());
        }
    });

    let weak_ui = ui.as_weak();
    let state_for_view = Arc::clone(&state);
    ui.on_settings_view_mode_chosen(move |name| {
        let Some(ui) = weak_ui.upgrade() else {
            return;
        };
        let mut state = state_for_view.lock();
        if state.set_view_mode_choice(name.as_str()) {
            state.publish_view_mode(&ui);
            state.publish_settings(&ui);
        }
    });

    let weak_ui = ui.as_weak();
    let state_for_backup_auto = Arc::clone(&state);
    ui.on_settings_backup_auto_toggled(move || {
        let Some(ui) = weak_ui.upgrade() else {
            return;
        };
        let mut state = state_for_backup_auto.lock();
        state.toggle_backup_auto();
        state.publish_settings(&ui);
    });

    let weak_ui = ui.as_weak();
    let state_for_days = Arc::clone(&state);
    ui.on_settings_backup_days_changed(move |delta| {
        let Some(ui) = weak_ui.upgrade() else {
            return;
        };
        let mut state = state_for_days.lock();
        state.step_backup_days(delta);
        state.publish_settings(&ui);
    });

    let weak_ui = ui.as_weak();
    let state_for_files = Arc::clone(&state);
    ui.on_settings_backup_files_changed(move |delta| {
        let Some(ui) = weak_ui.upgrade() else {
            return;
        };
        let mut state = state_for_files.lock();
        state.step_backup_files(delta);
        state.publish_settings(&ui);
    });

    let weak_ui = ui.as_weak();
    let state_for_diag = Arc::clone(&state);
    ui.on_settings_diagnostic_wav_toggled(move || {
        let Some(ui) = weak_ui.upgrade() else {
            return;
        };
        let mut state = state_for_diag.lock();
        state.toggle_diagnostic_wav();
        state.publish_settings(&ui);
    });

    let weak_ui = ui.as_weak();
    let state_for_hotkey = Arc::clone(&state);
    ui.on_settings_hotkey_changed(move |key, binding| {
        let Some(ui) = weak_ui.upgrade() else {
            return;
        };
        let mut state = state_for_hotkey.lock();
        state.set_hotkey(key.as_str(), binding.as_str());
        state.publish_settings(&ui);
    });

    let weak_ui = ui.as_weak();
    let state_for_profile = Arc::clone(&state);
    ui.on_settings_profile_chosen(move |name| {
        let Some(ui) = weak_ui.upgrade() else {
            return;
        };
        let mut state = state_for_profile.lock();
        state.choose_settings_profile(name.as_str());
        state.publish_settings(&ui);
        state.publish_labels(&ui);
        state.publish_theme(&ui);
        state.publish_view_mode(&ui);
        ui.set_status_text(state.status_text.as_str().into());
    });

    let weak_ui = ui.as_weak();
    let state_for_name = Arc::clone(&state);
    ui.on_settings_profile_name_edited(move |name| {
        let Some(ui) = weak_ui.upgrade() else {
            return;
        };
        let mut state = state_for_name.lock();
        state.set_settings_profile_name(name.as_str());
        state.publish_settings(&ui);
    });

    let weak_ui = ui.as_weak();
    let state_for_save = Arc::clone(&state);
    ui.on_settings_profile_save_requested(move || {
        let Some(ui) = weak_ui.upgrade() else {
            return;
        };
        let mut state = state_for_save.lock();
        let _ = state.save_settings_profile_as();
        state.publish_settings(&ui);
    });

    let weak_ui = ui.as_weak();
    let state_for_monitor_device = Arc::clone(&state);
    ui.on_settings_monitor_device_changed(move |device| {
        let Some(ui) = weak_ui.upgrade() else {
            return;
        };
        let mut state = state_for_monitor_device.lock();
        state.set_settings_monitor_device(device.as_str());
        state.publish_settings(&ui);
        ui.set_monitor_device(state.monitor_device_label().as_str().into());
        ui.set_status_text(state.status_text.as_str().into());
    });

    let weak_ui = ui.as_weak();
    let state_for_stream_device = Arc::clone(&state);
    ui.on_settings_stream_device_changed(move |device| {
        let Some(ui) = weak_ui.upgrade() else {
            return;
        };
        let mut state = state_for_stream_device.lock();
        state.set_settings_stream_device(device.as_str());
        state.publish_settings(&ui);
        ui.set_stream_device(state.stream_device_label().as_str().into());
        ui.set_status_text(state.status_text.as_str().into());
    });

    let weak_ui = ui.as_weak();
    let state_for_delete = Arc::clone(&state);
    ui.on_settings_profile_delete_requested(move |index| {
        let Some(ui) = weak_ui.upgrade() else {
            return;
        };
        let Ok(idx) = usize::try_from(index) else {
            return;
        };
        let mut state = state_for_delete.lock();
        let _ = state.delete_settings_profile(idx);
        state.publish_settings(&ui);
    });

    let weak_ui = ui.as_weak();
    let state_for_export = Arc::clone(&state);
    ui.on_settings_export_path_changed(move |path| {
        let Some(ui) = weak_ui.upgrade() else {
            return;
        };
        let mut state = state_for_export.lock();
        state.set_settings_export_path(path.as_str());
        state.publish_settings(&ui);
    });

    let weak_ui = ui.as_weak();
    let state_for_export_run = Arc::clone(&state);
    ui.on_settings_profile_export_requested(move || {
        let Some(ui) = weak_ui.upgrade() else {
            return;
        };
        let mut state = state_for_export_run.lock();
        let _ = state.export_settings_profile();
        state.publish_settings(&ui);
    });

    let weak_ui = ui.as_weak();
    let state_for_show = Arc::clone(&state);
    ui.on_settings_channel_shown(move |index| {
        let Some(ui) = weak_ui.upgrade() else {
            return;
        };
        let Ok(idx) = usize::try_from(index) else {
            return;
        };
        let mut state = state_for_show.lock();
        if state.set_channel_visible(idx, true) {
            ui.set_channels(slint::ModelRc::new(slint::VecModel::from(
                state.channel_model(),
            )));
            state.publish_settings(&ui);
        }
    });

    let weak_ui = ui.as_weak();
    let state_for_beta = Arc::clone(&state);
    ui.on_settings_beta_test_requested(move || {
        let Some(ui) = weak_ui.upgrade() else {
            return;
        };
        let mut state = state_for_beta.lock();
        if let Err(error) = state.run_beta_test() {
            state.settings_status = format!("Beta Test: {error}");
        }
        state.publish_settings(&ui);
    });

    let weak_ui = ui.as_weak();
    let state_for_update = Arc::clone(&state);
    ui.on_settings_update_requested(move || {
        let Some(ui) = weak_ui.upgrade() else {
            return;
        };
        let mut state = state_for_update.lock();
        state.request_update_check();
        state.publish_settings(&ui);
    });
}

/// Wires the Product 3 chat strip to the shared chat bridge (feature `chat`).
///
/// The bar is enabled only when the `chat` feature is compiled in; the
/// callbacks connect/disconnect through the bridge and republish the status
/// line and transcript. Nothing here reaches the audio engine.
#[cfg(feature = "chat")]
pub fn wire_chat_callbacks(
    ui: &MainWindow,
    state: Arc<Mutex<AppState>>,
    bridge: Arc<Mutex<crate::chat::ChatBridge>>,
) {
    ui.set_chat_enabled(true);
    refresh_chat_window(ui, &bridge.lock());

    let weak_ui = ui.as_weak();
    let state_for_connect = Arc::clone(&state);
    let bridge_for_connect = Arc::clone(&bridge);
    ui.on_chat_connect_requested(move |channel| {
        let Some(ui) = weak_ui.upgrade() else {
            return;
        };
        let mut guard = state_for_connect.lock();
        let _ = guard.connect_chat(channel.as_str());
        let status = guard.status_text.clone();
        drop(guard);
        refresh_chat_window(&ui, &bridge_for_connect.lock());
        ui.set_status_text(status.as_str().into());
    });

    let weak_ui = ui.as_weak();
    let state_for_disconnect = Arc::clone(&state);
    let bridge_for_disconnect = Arc::clone(&bridge);
    ui.on_chat_disconnect_requested(move || {
        let Some(ui) = weak_ui.upgrade() else {
            return;
        };
        let mut guard = state_for_disconnect.lock();
        let _ = guard.disconnect_chat();
        let status = guard.status_text.clone();
        drop(guard);
        refresh_chat_window(&ui, &bridge_for_disconnect.lock());
        ui.set_status_text(status.as_str().into());
    });
}

/// Publishes the chat bar state (enabled flag, channel, status, transcript).
#[cfg(feature = "chat")]
pub fn refresh_chat_window(ui: &MainWindow, bridge: &crate::chat::ChatBridge) {
    ui.set_chat_enabled(true);
    ui.set_chat_channel(bridge.channel().unwrap_or("").into());
    ui.set_chat_status(bridge.status().into());
    ui.set_chat_transcript(bridge.transcript().into());
}

/// Disables the chat bar in a build without the `chat` feature.
#[cfg(not(feature = "chat"))]
pub fn refresh_chat_disabled(ui: &MainWindow) {
    ui.set_chat_enabled(false);
    ui.set_chat_status("chat off".into());
    ui.set_chat_transcript("".into());
}

/// Wires the Product 3 soundboard strip to the shared soundboard bridge.
///
/// Publishes the clip list and status line to the window and forwards the
/// `clip-triggered` / `stop-requested` callbacks to the bridge (which queues
/// the request on the engine's bounded soundboard channel).
#[cfg(feature = "soundboard")]
pub fn wire_soundboard_callbacks(
    ui: &MainWindow,
    bridge: Arc<Mutex<crate::soundboard::SoundboardBridge>>,
) {
    refresh_soundboard_window(ui, &bridge.lock());

    let weak_ui = ui.as_weak();
    let bridge_for_trigger = Arc::clone(&bridge);
    ui.on_soundboard_triggered(move |clip_id| {
        let Some(ui) = weak_ui.upgrade() else {
            return;
        };
        let mut guard = bridge_for_trigger.lock();
        let _ = guard.trigger(clip_id.as_str());
        refresh_soundboard_window(&ui, &guard);
    });

    let weak_ui = ui.as_weak();
    let bridge_for_stop = Arc::clone(&bridge);
    ui.on_soundboard_stop_requested(move || {
        let Some(ui) = weak_ui.upgrade() else {
            return;
        };
        let mut guard = bridge_for_stop.lock();
        let _ = guard.stop_all();
        refresh_soundboard_window(&ui, &guard);
    });
}

/// Publishes the soundboard clip list and status line to the window.
#[cfg(feature = "soundboard")]
pub fn refresh_soundboard_window(ui: &MainWindow, bridge: &crate::soundboard::SoundboardBridge) {
    ui.set_soundboard_enabled(true);
    ui.set_soundboard_clips(slint::ModelRc::new(slint::VecModel::from(
        bridge.ui_model(),
    )));
    ui.set_soundboard_status(bridge.status().into());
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
    // Real Slint exposes `ModelRc::iter()` / `row_count()` through the `Model`
    // trait; the prelude import `use slint::Model` brings it into scope.
    use parking_lot::Mutex;
    use rm_audio::types::SessionId;
    use rm_config::types::{BusKind, ChannelProfile, RustMixerPaths, SessionGuid};
    use slint::Model;
    use std::sync::Arc;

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

    /// Builds a state with two live channels (one Monitor, one Stream) and an
    /// attached exclusive-mode handle.
    fn exclusive_state(
        tag: &str,
    ) -> (
        AppState,
        Arc<rm_audio::exclusive::ExclusiveMode>,
        std::path::PathBuf,
    ) {
        let root = temp_root(tag);
        let paths = RustMixerPaths::under(&root);
        let mut state = AppState::new(paths, DEFAULT_PROFILE_NAME, true).expect("state");
        for (guid, name, bus) in [
            ("g-monitor", "Spotify", BusKind::Monitor),
            ("g-stream", "Discord", BusKind::Stream),
        ] {
            let mut profile = ChannelProfile::for_session(SessionGuid(guid.to_owned()));
            profile.custom_name = Some(name.to_owned());
            profile.bus = bus;
            state.channels.push(ChannelViewModel {
                session_id: Some(SessionId::from_guid_str(guid)),
                session_guid: Some(guid.to_owned()),
                name: name.to_owned(),
                volume: 1.0,
                peak_l: 0.0,
                peak_r: 0.0,
                muted: false,
                clipped: false,
                pending: false,
                loop_warning: false,
                has_error: false,
                bus,
                exclusive: false,
                plugin_id: String::new(),
                plugin_bypassed: false,
                visible: true,
            });
        }
        let mode = Arc::new(rm_audio::exclusive::ExclusiveMode::new());
        state.attach_exclusive_mode(Arc::clone(&mode));
        (state, mode, root)
    }

    #[cfg(feature = "chat")]
    #[test]
    fn chat_bridge_connect_poll_and_disconnect_round_trip() {
        let root = temp_root("chat-bridge");
        let paths = RustMixerPaths::under(&root);
        let mut state = AppState::new(paths, DEFAULT_PROFILE_NAME, true).expect("state");
        // Without an attached bridge every entry point is a safe no-op.
        assert!(!state.poll_chat());
        assert!(!state.disconnect_chat());
        assert!(!state.connect_chat("mychannel"));
        assert_eq!(state.status_text, "chat unavailable");
        assert!(state.chat_bridge().is_none());

        // A bridge attached to the state is reachable through the accessors.
        let bridge = Arc::new(Mutex::new(crate::chat::ChatBridge::new()));
        state.attach_chat_bridge(Arc::clone(&bridge));
        assert!(state.chat_bridge().is_some());
        assert!(!state.poll_chat(), "no runtime yet");
        assert!(!state.disconnect_chat(), "nothing to disconnect");
        // An invalid channel is rejected before any socket is opened and the
        // reason lands on the app status line.
        assert!(!state.connect_chat("bad name"));
        assert!(
            state.status_text.contains("invalid channel"),
            "{}",
            state.status_text
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(feature = "chat")]
    #[test]
    fn chat_window_refresh_mirrors_the_bridge_state() {
        let ui = crate::test_platform::new_window();
        let bridge = crate::chat::ChatBridge::new();
        super::refresh_chat_window(&ui, &bridge);
        assert!(ui.get_chat_enabled());
        assert_eq!(ui.get_chat_channel().as_str(), "");
        assert_eq!(ui.get_chat_status().as_str(), "chat off");
        assert_eq!(ui.get_chat_transcript().as_str(), "");

        // Republishing with a populated bridge mirrors channel, status and
        // transcript into the window properties.
        let mut bridge = crate::chat::ChatBridge::new();
        assert!(bridge.connect_with(
            "mychannel",
            &[],
            Box::new(crate::chat::test_support::HoldOpenFactory::new()),
        ));
        let transcript_line = crate::chat::ChatLine {
            sender: "Alice".to_owned(),
            text: "hello".to_owned(),
        };
        bridge.push_line_for_test(transcript_line);
        super::refresh_chat_window(&ui, &bridge);
        assert_eq!(ui.get_chat_channel().as_str(), "#mychannel");
        assert_eq!(ui.get_chat_status().as_str(), "chat connecting: #mychannel");
        assert_eq!(ui.get_chat_transcript().as_str(), "Alice: hello");
        let _ = bridge.disconnect();
    }

    #[cfg(feature = "chat")]
    #[test]
    fn chat_callbacks_reject_bad_channels_without_opening_a_socket() {
        let root = temp_root("chat-callbacks");
        let paths = RustMixerPaths::under(&root);
        let state = Arc::new(Mutex::new(
            AppState::new(paths, DEFAULT_PROFILE_NAME, true).expect("state"),
        ));
        let bridge = Arc::new(Mutex::new(crate::chat::ChatBridge::new()));
        {
            let mut guard = state.lock();
            guard.attach_chat_bridge(Arc::clone(&bridge));
            // Scripted transport: the callback paths never touch the network.
            guard.set_chat_transport(crate::app::ChatTransportProvider::new(|| {
                Box::new(crate::chat::test_support::HoldOpenFactory::new())
            }));
        }
        let ui = crate::test_platform::new_window();
        super::wire_chat_callbacks(&ui, Arc::clone(&state), Arc::clone(&bridge));

        // The bar is enabled and starts in the off state.
        assert!(ui.get_chat_enabled());
        assert_eq!(ui.get_chat_status().as_str(), "chat off");

        // A malformed channel is rejected before any socket is opened; the
        // status line surfaces the validation failure on the UI and the state.
        ui.invoke_chat_connect_requested("bad channel name".into());
        assert!(
            ui.get_chat_status().as_str().contains("invalid channel"),
            "{}",
            ui.get_chat_status()
        );
        assert!(
            state.lock().status_text.contains("invalid channel"),
            "{}",
            state.lock().status_text
        );
        assert!(!bridge.lock().is_running());

        // A valid channel starts a session through the callback and the bar
        // mirrors the connecting state.
        ui.invoke_chat_connect_requested("MyChannel".into());
        assert_eq!(ui.get_chat_channel().as_str(), "#mychannel");
        assert_eq!(ui.get_chat_status().as_str(), "chat connecting: #mychannel");
        assert!(
            bridge.lock().is_running(),
            "the callback must start a session"
        );
        assert_eq!(state.lock().status_text, "chat connecting: #mychannel");

        // Disconnecting through the callback stops the session and clears the
        // transcript mirror; the status line reports the disconnect.
        ui.invoke_chat_disconnect_requested();
        assert!(
            !bridge.lock().is_running(),
            "the callback must stop the session"
        );
        assert_eq!(bridge.lock().status(), "chat disconnected");
        assert_eq!(ui.get_chat_status().as_str(), "chat disconnected");
        assert_eq!(state.lock().status_text, "chat disconnected");

        // Disconnecting again with nothing running is a safe no-op.
        let before = state.lock().status_text.clone();
        ui.invoke_chat_disconnect_requested();
        assert_eq!(state.lock().status_text, before);
        assert!(!bridge.lock().is_running());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(not(feature = "chat"))]
    #[test]
    fn default_build_keeps_the_chat_bar_disabled() {
        let ui = crate::test_platform::new_window();
        super::refresh_chat_disabled(&ui);
        assert!(!ui.get_chat_enabled());
        assert_eq!(ui.get_chat_status().as_str(), "chat off");
        assert_eq!(ui.get_chat_transcript().as_str(), "");
    }

    #[test]
    fn exclusive_mode_toggles_the_owner_and_mirrors_it_into_the_channels() {
        let (mut state, mode, root) = exclusive_state("exclusive");
        assert!(!state.exclusive_active());
        assert_eq!(state.exclusive_owner_label(), "");

        // Entering on the first channel hands the output to it.
        assert!(state.enter_exclusive(0));
        assert!(state.exclusive_active());
        assert_eq!(state.exclusive_owner_label(), "Spotify");
        assert!(state.channels[0].exclusive);
        assert!(!state.channels[1].exclusive);
        assert!(mode.owns(SessionId::from_guid_str("g-monitor")));
        assert_eq!(state.status_text, "exclusive mode: Spotify");

        // Channel 1 takes over from channel 0.
        assert!(state.toggle_channel_exclusive(1));
        assert!(mode.owns(SessionId::from_guid_str("g-stream")));
        assert!(!mode.owns(SessionId::from_guid_str("g-monitor")));
        assert!(!state.channels[0].exclusive);
        assert!(state.channels[1].exclusive);
        assert_eq!(state.exclusive_owner_label(), "Discord");

        // Toggling the current owner releases the output.
        assert!(state.toggle_channel_exclusive(1));
        assert!(!state.exclusive_active());
        assert!(!mode.is_active());
        assert!(state.channels.iter().all(|channel| !channel.exclusive));
        assert_eq!(state.status_text, "exclusive mode off");
        assert!(!state.leave_exclusive(), "nothing left to release");

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn exclusive_mode_refuses_channels_without_a_live_session_or_handle() {
        let (mut state, mode, root) = exclusive_state("exclusive-guard");
        let _ = &mut state;
        // Out-of-range index.
        assert!(!state.enter_exclusive(9));
        assert!(!state.toggle_channel_exclusive(9));
        assert!(!mode.is_active());

        // A profile-only channel (no session id) cannot own the output.
        state.channels[0].session_id = None;
        assert!(!state.enter_exclusive(0));
        assert!(!state.toggle_channel_exclusive(0));
        assert!(!state.exclusive_active());

        // Without the attached handle every entry point is a no-op.
        let root2 = temp_root("exclusive-detached");
        let paths = RustMixerPaths::under(&root2);
        let mut fresh = AppState::new(paths, DEFAULT_PROFILE_NAME, true).expect("state");
        fresh.channels.push(ChannelViewModel {
            session_id: Some(SessionId::from_guid_str("g-x")),
            session_guid: Some("g-x".to_owned()),
            name: "App".to_owned(),
            volume: 1.0,
            peak_l: 0.0,
            peak_r: 0.0,
            muted: false,
            clipped: false,
            pending: false,
            loop_warning: false,
            has_error: false,
            bus: BusKind::Monitor,
            exclusive: false,
            plugin_id: String::new(),
            plugin_bypassed: false,
            visible: true,
        });
        assert!(!fresh.enter_exclusive(0));
        assert!(!fresh.leave_exclusive());
        assert!(!fresh.toggle_channel_exclusive(0));
        assert!(!fresh.exclusive_active());
        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::remove_dir_all(&root2);
    }

    #[test]
    fn a_disappearing_exclusive_owner_releases_the_output() {
        let (mut state, mode, root) = exclusive_state("exclusive-disappear");
        assert!(state.enter_exclusive(1));
        let owner = SessionId::from_guid_str("g-stream");
        assert!(mode.owns(owner));

        // An unrelated session disappearing leaves exclusive mode alone.
        let changed = state.apply_session_event(&rm_audio::types::SessionEvent::Disappeared {
            id: SessionId::from_guid_str("g-other"),
        });
        assert!(!changed);
        assert!(state.exclusive_active());

        let changed =
            state.apply_session_event(&rm_audio::types::SessionEvent::Disappeared { id: owner });
        assert!(changed);
        assert!(!state.exclusive_active());
        assert!(!mode.is_active());
        assert_eq!(state.exclusive_owner_label(), "");
        assert!(state.channels.iter().all(|channel| !channel.exclusive));
        assert_eq!(state.status_text, "exclusive mode off: owner session ended");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn exclusive_window_helpers_publish_and_wire_the_banner() {
        let (state, mode, root) = exclusive_state("exclusive-window");
        let ui = crate::test_platform::new_window();
        state.sync_to_window(&ui);
        assert!(!ui.get_exclusive_active());
        assert_eq!(ui.get_exclusive_owner().as_str(), "");

        let state = Arc::new(Mutex::new(state));
        super::wire_exclusive_callbacks(&ui, Arc::clone(&state));
        ui.invoke_channel_exclusive_toggled(0);
        assert!(ui.get_exclusive_active());
        assert_eq!(ui.get_exclusive_owner().as_str(), "Spotify");
        assert!(ui.get_channels().row_data(0).expect("channel 0").exclusive);
        assert!(!ui.get_channels().row_data(1).expect("channel 1").exclusive);
        assert!(ui.get_status_text().as_str().contains("Spotify"));
        assert!(mode.owns(SessionId::from_guid_str("g-monitor")));
        assert!(state.lock().channels[0].exclusive);

        ui.invoke_exclusive_leave_requested();
        assert!(!ui.get_exclusive_active());
        assert_eq!(ui.get_exclusive_owner().as_str(), "");
        assert!(ui.get_channels().iter().all(|channel| !channel.exclusive));
        assert!(!mode.is_active());

        // A second toggle on channel 1 enters with that channel's label.
        ui.invoke_channel_exclusive_toggled(1);
        assert_eq!(ui.get_exclusive_owner().as_str(), "Discord");
        assert!(ui.get_channels().row_data(1).expect("channel 1").exclusive);

        let _ = std::fs::remove_dir_all(&root);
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
            exclusive: false,
            plugin_id: String::new(),
            plugin_bypassed: false,
            visible: true,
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
        assert!(
            !state.move_channel(0, 5),
            "out-of-range destination must be refused"
        );
        assert!(
            !state.move_channel(9, 0),
            "out-of-range source must be refused"
        );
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
        assert!(
            (state.master_monitor_vol - 1.0).abs() < 1e-6
                || (state.master_monitor_vol - 0.4).abs() < 1e-6
        );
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
    fn hotkey_actions_update_the_master_state_and_mirror_it_to_the_window() {
        use super::{apply_hotkey_action, AppState, DEFAULT_PROFILE_NAME};
        use crate::hotkeys::{HotkeyAction, HOTKEY_VOLUME_STEP};
        use rm_config::types::{RustMixerPaths, UiViewMode};

        let root = temp_root("hotkey-actions");
        let mut state =
            AppState::new(RustMixerPaths::under(&root), DEFAULT_PROFILE_NAME, true).expect("state");
        let ui = crate::test_platform::new_window();
        state.sync_to_window(&ui);

        assert!(apply_hotkey_action(
            &mut state,
            &ui,
            HotkeyAction::ToggleMonitorMute
        ));
        assert!(state.master_monitor_muted);
        assert!(ui.get_master_monitor_muted());
        assert!(!state.master_stream_muted);
        assert!(!ui.get_master_stream_muted());

        assert!(apply_hotkey_action(
            &mut state,
            &ui,
            HotkeyAction::ToggleStreamMute
        ));
        assert!(state.master_stream_muted);
        assert!(ui.get_master_stream_muted());
        assert!(state.master_monitor_muted);

        // Volume step: 1.0 -> 0.95 and back up to 1.0, clamped at the ceiling.
        assert!(apply_hotkey_action(
            &mut state,
            &ui,
            HotkeyAction::VolumeDownMonitor
        ));
        assert!((state.master_monitor_vol - (1.0 - HOTKEY_VOLUME_STEP)).abs() < 1e-6);
        assert!((ui.get_master_monitor_volume() - (1.0 - HOTKEY_VOLUME_STEP)).abs() < 1e-6);
        assert_eq!(ui.get_master_monitor_volume_text().as_str(), "95%");
        assert!(apply_hotkey_action(
            &mut state,
            &ui,
            HotkeyAction::VolumeDownMonitor
        ));
        assert_eq!(ui.get_master_monitor_volume_text().as_str(), "90%");
        assert!(apply_hotkey_action(
            &mut state,
            &ui,
            HotkeyAction::VolumeUpMonitor
        ));
        assert_eq!(ui.get_master_monitor_volume_text().as_str(), "95%");
        for _ in 0..5 {
            apply_hotkey_action(&mut state, &ui, HotkeyAction::VolumeUpMonitor);
        }
        assert!((state.master_monitor_vol - 1.0).abs() < 1e-6);
        assert_eq!(ui.get_master_monitor_volume_text().as_str(), "100%");

        assert!(apply_hotkey_action(
            &mut state,
            &ui,
            HotkeyAction::ToggleMiniMode
        ));
        assert_eq!(state.profile.ui_view_mode, UiViewMode::Mini);
        assert_eq!(state.status_text, "view mode: Mini");
        assert_eq!(ui.get_status_text().as_str(), "view mode: Mini");
        assert!(!ui.get_show_channels());
        assert_eq!((ui.get_view_width(), ui.get_view_height()), (400, 160));
        // Pressing it again returns to the full column layout.
        assert!(apply_hotkey_action(
            &mut state,
            &ui,
            HotkeyAction::ToggleMiniMode
        ));
        assert_eq!(state.profile.ui_view_mode, UiViewMode::FullColumn);
        assert_eq!(state.status_text, "view mode: Full Column");
        assert!(ui.get_show_channels());
        assert_eq!((ui.get_view_width(), ui.get_view_height()), (820, 420));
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
    fn vu_meters_are_published_in_dbfs() {
        use super::{
            dbfs_text, dbfs_to_fraction, linear_to_dbfs, AppState, ChannelViewModel,
            DEFAULT_PROFILE_NAME, METER_FLOOR_DBFS,
        };
        use rm_config::types::{ChannelProfile, RustMixerPaths, SessionGuid};

        // §0.6 formula: 20 * log10(v); 0.0 -> -inf dB.
        assert_eq!(METER_FLOOR_DBFS, -60.0);
        assert_eq!(linear_to_dbfs(0.0), f32::NEG_INFINITY);
        assert_eq!(linear_to_dbfs(-0.5), f32::NEG_INFINITY);
        assert!(linear_to_dbfs(f32::NAN).is_infinite());
        assert!(linear_to_dbfs(1.0).abs() < 1e-6);
        assert!((linear_to_dbfs(0.5) + 6.0206).abs() < 1e-3);
        assert!((linear_to_dbfs(0.1) + 20.0).abs() < 1e-4);
        assert!((linear_to_dbfs(0.001) + 60.0).abs() < 1e-3);

        // Fill fraction: floor -60 dBFS -> 0.0, 0 dBFS -> 1.0, silent -> 0.0.
        assert!((dbfs_to_fraction(-60.0)).abs() < 1e-6);
        assert!((dbfs_to_fraction(-30.0) - 0.5).abs() < 1e-6);
        assert!((dbfs_to_fraction(0.0) - 1.0).abs() < 1e-6);
        assert_eq!(dbfs_to_fraction(f32::NEG_INFINITY), 0.0);
        assert_eq!(dbfs_to_fraction(-90.0), 0.0);
        assert_eq!(dbfs_to_fraction(6.0), 1.0);

        // Text read-out handles -inf and finite values.
        assert_eq!(dbfs_text(f32::NEG_INFINITY), "-inf dB");
        assert_eq!(dbfs_text(-6.0206), "-6.0 dB");
        assert_eq!(dbfs_text(0.0), "0.0 dB");

        // Channels: the Slint model carries dBFS, not the linear engine value.
        let root = temp_root("dbfs");
        let mut state =
            AppState::new(RustMixerPaths::under(&root), DEFAULT_PROFILE_NAME, true).expect("state");
        let profile = ChannelProfile::for_session(SessionGuid("g-db".to_owned()));
        let mut channel = ChannelViewModel::from_profile(&profile, "Spotify");
        channel.peak_l = 0.5; // linear half scale = -6.02 dBFS
        channel.peak_r = 0.0; // silence = -inf dBFS
        state.channels.push(channel);
        state.master_monitor_peak_l = 0.25; // linear quarter = -12.04 dBFS
        state.master_monitor_peak_r = 1.0; // full scale = 0 dBFS
        state.master_stream_peak_l = 0.0; // silence
        state.master_stream_peak_r = 0.1; // -20 dBFS

        let ui = crate::test_platform::new_window();
        state.sync_to_window(&ui);
        let channels = ui.get_channels();
        let first = channels.row_data(0).expect("channel 0");
        assert!((first.peak_l + 6.0206).abs() < 1e-3, "{}", first.peak_l);
        assert_eq!(first.peak_r, f32::NEG_INFINITY);
        assert!((ui.get_master_monitor_peak_l() + 12.0412).abs() < 1e-3);
        assert!(ui.get_master_monitor_peak_r().abs() < 1e-6);
        assert_eq!(ui.get_master_stream_peak_l(), f32::NEG_INFINITY);
        assert!((ui.get_master_stream_peak_r() + 20.0).abs() < 1e-4);
        assert_eq!(ui.get_master_monitor_peak_text().as_str(), "-12.0 dB");
        assert_eq!(ui.get_master_stream_peak_text().as_str(), "-inf dB");

        // The 20 Hz refresh path converts the same way.
        state.master_monitor_peak_l = 0.0;
        state.refresh_meters(&ui, false);
        assert_eq!(ui.get_master_monitor_peak_l(), f32::NEG_INFINITY);
        assert_eq!(ui.get_master_monitor_peak_text().as_str(), "-inf dB");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn window_labels_follow_the_profile_language() {
        use super::{AppState, ChannelViewModel, DEFAULT_PROFILE_NAME};
        use rm_config::types::{ChannelProfile, RustMixerPaths, SessionGuid};

        // A saved Spanish profile loads with the Spanish startup status.
        let root_saved = temp_root("i18n-saved");
        let saved_paths = RustMixerPaths::under(&root_saved);
        let spanish = rm_config::AppProfile {
            ui_language: "es".to_owned(),
            ..rm_config::AppProfile::default()
        };
        rm_config::save_profile(&saved_paths, &spanish).expect("save spanish profile");
        let loaded = AppState::new(
            RustMixerPaths::under(&root_saved),
            DEFAULT_PROFILE_NAME,
            true,
        )
        .expect("load spanish profile");
        assert_eq!(loaded.language(), "es");
        assert_eq!(loaded.status_text, "listo");
        let _ = std::fs::remove_dir_all(&root_saved);

        // English profile (the default): labels stay in English.
        let root_en = temp_root("i18n-en");
        let state_en =
            AppState::new(RustMixerPaths::under(&root_en), DEFAULT_PROFILE_NAME, true).expect("en");
        assert_eq!(state_en.language(), "en");
        assert_eq!(state_en.status_text, "ready");
        let ui_en = crate::test_platform::new_window();
        state_en.sync_to_window(&ui_en);
        assert_eq!(ui_en.get_monitor_bus_title().as_str(), "Monitor Bus");
        assert_eq!(ui_en.get_stream_bus_title().as_str(), "Stream Bus");
        assert_eq!(ui_en.get_channel_pending_text().as_str(), "pending");
        assert_eq!(ui_en.get_channel_loop_text().as_str(), "! LOOP");
        assert_eq!(ui_en.get_channel_mute_text().as_str(), "M");
        assert_eq!(ui_en.get_channel_muted_text().as_str(), "Muted");
        assert_eq!(
            ui_en.get_stream_unavailable_text().as_str(),
            "Stream: unavailable on this Windows build"
        );
        assert_eq!(state_en.monitor_device_label(), "(system default)");
        assert_eq!(state_en.stream_device_label(), "(not configured)");
        let _ = std::fs::remove_dir_all(&root_en);

        // Spanish profile: every label is loaded from ui/i18n/es.toml.
        let root_es = temp_root("i18n-es");
        let mut state_es =
            AppState::new(RustMixerPaths::under(&root_es), DEFAULT_PROFILE_NAME, true).expect("es");
        state_es.profile.ui_language = "es".to_owned();
        state_es.status_text = state_es.translate("app.status-ready", "ready");
        assert_eq!(state_es.language(), "es");
        assert_eq!(state_es.status_text, "listo");
        assert_eq!(
            state_es.monitor_device_label(),
            "(dispositivo predeterminado)"
        );
        assert_eq!(state_es.stream_device_label(), "(sin configurar)");
        let labels = state_es.ui_labels();
        assert_eq!(labels.monitor_bus, "Bus Monitor");
        assert_eq!(labels.stream_bus, "Bus Stream");
        assert_eq!(labels.pending, "pendiente");
        assert_eq!(labels.loop_warning, "! BUCLE");
        assert_eq!(labels.mute, "S");
        assert_eq!(labels.muted, "Silenciado");
        assert_eq!(labels.unknown, "Desconocido");

        // A channel with the "Unknown" fallback name shows the translated text.
        let profile = ChannelProfile::for_session(SessionGuid("g-unk".to_owned()));
        state_es
            .channels
            .push(ChannelViewModel::from_profile(&profile, "Unknown"));
        let ui_es = crate::test_platform::new_window();
        state_es.sync_to_window(&ui_es);
        assert_eq!(ui_es.get_monitor_bus_title().as_str(), "Bus Monitor");
        assert_eq!(ui_es.get_stream_bus_title().as_str(), "Bus Stream");
        assert_eq!(ui_es.get_channel_pending_text().as_str(), "pendiente");
        assert_eq!(ui_es.get_channel_loop_text().as_str(), "! BUCLE");
        assert_eq!(ui_es.get_channel_mute_text().as_str(), "S");
        assert_eq!(ui_es.get_channel_muted_text().as_str(), "Silenciado");
        assert_eq!(
            ui_es.get_stream_unavailable_text().as_str(),
            "Stream: no disponible en esta versión de Windows"
        );
        assert_eq!(
            ui_es
                .get_channels()
                .row_data(0)
                .expect("channel 0")
                .name
                .as_str(),
            "Desconocido"
        );
        // A real display name is never rewritten by the translation layer.
        state_es.channels[0].name = "Spotify".to_owned();
        state_es.refresh_meters(&ui_es, true);
        assert_eq!(
            ui_es
                .get_channels()
                .row_data(0)
                .expect("channel 0")
                .name
                .as_str(),
            "Spotify"
        );
        let _ = std::fs::remove_dir_all(&root_es);
    }

    #[test]
    fn theme_and_view_mode_are_published_to_the_window() {
        use super::{view_mode_label, AppState, DEFAULT_PROFILE_NAME};
        use crate::theme::ThemePalette;
        use rm_config::types::{RustMixerPaths, UiTheme, UiViewMode};

        let root = temp_root("theme-publish");
        let mut state =
            AppState::new(RustMixerPaths::under(&root), DEFAULT_PROFILE_NAME, true).expect("state");
        let ui = crate::test_platform::new_window();

        // Default profile: dark palette and the Full Column geometry.
        state.sync_to_window(&ui);
        assert_eq!(state.active_palette(), ThemePalette::dark());
        assert_eq!(ui.get_theme_bg().as_argb_encoded(), 0xff1e1e2e);
        assert_eq!(ui.get_theme_accent().as_argb_encoded(), 0xff61afef);
        assert_eq!(ui.get_view_width(), 820);
        assert_eq!(ui.get_view_height(), 420);
        assert!(ui.get_show_channels());
        assert!(ui.get_show_toolbars());

        // Light theme reaches the window through publish_theme.
        state.profile.ui_theme = UiTheme::Light;
        state.sync_to_window(&ui);
        assert_eq!(ui.get_theme_bg().as_argb_encoded(), 0xffeff1f5);
        assert_eq!(ui.get_theme_accent().as_argb_encoded(), 0xff1e66f5);

        // A custom palette.toml next to the profile wins over the built-ins.
        std::fs::create_dir_all(&state.paths.profiles).expect("profiles dir");
        std::fs::write(
            state.paths.profiles.join("ocean.toml"),
            "bg = \"#001122\"\naccent = \"#00ffaa\"\n",
        )
        .expect("write palette");
        state.profile.ui_theme = UiTheme::Custom {
            palette_toml_path: "ocean.toml".to_owned(),
        };
        state.sync_to_window(&ui);
        assert_eq!(ui.get_theme_bg().as_argb_encoded(), 0xff001122);

        // View modes change the window geometry and row visibility.
        state.profile.ui_theme = UiTheme::Dark;
        state.set_view_mode(UiViewMode::Compact);
        state.refresh_meters(&ui, false);
        assert_eq!((ui.get_view_width(), ui.get_view_height()), (640, 320));
        assert!(ui.get_show_channels());
        assert!(!ui.get_show_toolbars());

        state.set_view_mode(UiViewMode::Mini);
        state.refresh_meters(&ui, false);
        assert_eq!((ui.get_view_width(), ui.get_view_height()), (400, 160));
        assert!(!ui.get_show_channels());
        assert!(!ui.get_show_toolbars());
        assert_eq!(view_mode_label(&UiViewMode::Mini), "Mini");
        assert_eq!(view_mode_label(&UiViewMode::Compact), "Compact");
        assert_eq!(view_mode_label(&UiViewMode::FullColumn), "Full Column");

        // toggle_view_mode cycles FullColumn -> Compact -> Mini -> FullColumn.
        state.set_view_mode(UiViewMode::FullColumn);
        state.toggle_view_mode();
        assert_eq!(state.profile.ui_view_mode, UiViewMode::Compact);
        state.toggle_view_mode();
        assert_eq!(state.profile.ui_view_mode, UiViewMode::Mini);
        state.toggle_view_mode();
        assert_eq!(state.profile.ui_view_mode, UiViewMode::FullColumn);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn default_device_changed_event_updates_the_monitor_label_and_status() {
        use super::{AppState, DEFAULT_PROFILE_NAME};
        use rm_audio::types::SessionEvent;
        use rm_config::types::RustMixerPaths;

        let root = temp_root("device-changed");
        let mut state =
            AppState::new(RustMixerPaths::under(&root), DEFAULT_PROFILE_NAME, true).expect("state");
        assert_eq!(state.monitor_device_label(), "(system default)");

        let event = SessionEvent::DefaultDeviceChanged {
            new_device_id: "{0.0.0.00000000}.{new-spk}".to_owned(),
        };
        // No channel list change, so the window model does not need a repaint.
        assert!(!state.apply_session_event(&event));
        assert_eq!(
            state.status_text,
            "default output device changed: {0.0.0.00000000}.{new-spk}"
        );
        assert_eq!(state.monitor_device_label(), "{0.0.0.00000000}.{new-spk}");

        // An explicit profile choice still takes precedence over the event.
        state.profile.monitor_device_id = Some("{0.0.0.00000000}.{pinned}".to_owned());
        assert_eq!(state.monitor_device_label(), "{0.0.0.00000000}.{pinned}");
        state.profile.monitor_device_id = None;
        // The last reported device is remembered until the next change.
        assert_eq!(state.monitor_device_label(), "{0.0.0.00000000}.{new-spk}");
        let _ = std::fs::remove_dir_all(&root);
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
            exclusive: false,
            plugin_id: String::new(),
            plugin_bypassed: false,
            visible: true,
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
            exclusive: false,
            plugin_id: String::new(),
            plugin_bypassed: false,
            visible: true,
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
    fn a_known_session_auto_applies_its_saved_profile_on_appearance() {
        use rm_audio::types::{SessionEvent, SessionId};
        let root = temp_root("known-session");
        let paths = RustMixerPaths::under(&root);
        let mut state = AppState::new(paths, DEFAULT_PROFILE_NAME, true).expect("state");
        let guid = SessionGuid("known-guid".to_owned());
        let id = SessionId::from_guid_str("known-guid");
        let mut profile = ChannelProfile::for_session(guid.clone());
        profile.custom_name = Some("Stream Music".to_owned());
        profile.fader_volume = 0.4;
        profile.muted = true;
        profile.bus = BusKind::Stream;
        profile.dsp.limiter_enabled = true;
        state.profile.channels.insert(guid.0.clone(), profile);

        let event = SessionEvent::Appeared {
            id,
            guid: guid.clone(),
            pid: 12,
            display_name: "Spotify".to_owned(),
            exe_path: r"C:\Spotify\Spotify.exe".to_owned(),
        };
        assert!(state.apply_session_event(&event));
        assert_eq!(state.channels.len(), 1);
        let channel = &state.channels[0];
        // §0.6: the saved profile is applied, so the channel is not pending.
        assert!(!channel.pending);
        assert_eq!(channel.name, "Stream Music");
        assert!((channel.volume - 0.4).abs() < 1e-6);
        assert!(channel.muted);
        assert_eq!(channel.bus, BusKind::Stream);
        assert!(state.dsp_configs["known-guid"].limiter_enabled);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn obs_on_the_stream_bus_is_forced_back_to_monitor_on_appearance() {
        use rm_audio::types::{SessionEvent, SessionId};
        let root = temp_root("obs-known");
        let paths = RustMixerPaths::under(&root);
        let mut state = AppState::new(paths, DEFAULT_PROFILE_NAME, true).expect("state");
        let guid = SessionGuid("obs-guid".to_owned());
        let id = SessionId::from_guid_str("obs-guid");
        let mut profile = ChannelProfile::for_session(guid.clone());
        profile.bus = BusKind::Stream;
        state.profile.channels.insert(guid.0.clone(), profile);

        let event = SessionEvent::Appeared {
            id,
            guid,
            pid: 5,
            display_name: "OBS Studio".to_owned(),
            exe_path: r"C:\Program Files\obs-studio\bin\64bit\obs64.exe".to_owned(),
        };
        assert!(state.apply_session_event(&event));
        assert!(state.channels[0].loop_warning);
        // §0.10: OBS is never routed to the Stream Bus (anti-loop).
        assert_eq!(state.channels[0].bus, BusKind::Monitor);
        assert!(!state.channels[0].pending);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn obs_loop_warning_event_badges_the_channel_and_clears_the_stream_bus() {
        use rm_audio::types::{SessionEvent, SessionId};
        let root = temp_root("obs-warning");
        let paths = RustMixerPaths::under(&root);
        let mut state = AppState::new(paths, DEFAULT_PROFILE_NAME, true).expect("state");
        let id = SessionId::from_guid_str("plain-guid");
        let event = SessionEvent::Appeared {
            id,
            guid: SessionGuid("plain-guid".to_owned()),
            pid: 77,
            display_name: "OBS".to_owned(),
            exe_path: r"C:\OBS\obs64.exe".to_owned(),
        };
        assert!(state.apply_session_event(&event));
        state.channels[0].loop_warning = false;
        state.channels[0].bus = BusKind::Stream;

        let warning = SessionEvent::ObsLoopWarning { id };
        assert!(state.apply_session_event(&warning));
        assert!(state.channels[0].loop_warning);
        assert_eq!(state.channels[0].bus, BusKind::Monitor);
        assert_eq!(state.status_text, "OBS detected: loop warning");

        // An event for a session that is not listed is ignored safely.
        let unknown = SessionEvent::ObsLoopWarning {
            id: SessionId::from_guid_str("missing"),
        };
        assert!(state.apply_session_event(&unknown));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn channel_fader_and_mute_writes_reach_the_live_engine_state() {
        use rm_audio::session::{SessionDescriptor, SessionRegistry};
        use rm_audio::types::{BusKind as AudioBus, SessionId};
        use std::sync::atomic::Ordering;

        let root = temp_root("mirror");
        let paths = RustMixerPaths::under(&root);
        let mut state = AppState::new(paths, DEFAULT_PROFILE_NAME, true).expect("state");
        let registry = std::sync::Arc::new(SessionRegistry::new());
        let descriptor = SessionDescriptor::from_com("g-live", 42, "Spotify", "");
        let live = registry.insert(&descriptor, AudioBus::Monitor);

        let mut profile = ChannelProfile::for_session(SessionGuid("g-live".to_owned()));
        profile.custom_name = Some("Spotify".to_owned());
        state
            .channels
            .push(ChannelViewModel::from_profile(&profile, "Spotify"));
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
        state
            .channels
            .push(ChannelViewModel::from_profile(&profile, "Spotify"));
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

    // ------------------------------------------------------------------
    // Product 3 — DSP editor (AppState level)
    // ------------------------------------------------------------------

    /// Builds a state with one channel (`g-1`, "Spotify") that has a live
    /// session id, plus a recording DSP sink.
    fn state_with_dsp_channel(
        tag: &str,
    ) -> (
        AppState,
        Arc<Mutex<Vec<(rm_audio::types::SessionId, rm_dsp::types::DspConfig)>>>,
        SessionId,
        std::path::PathBuf,
    ) {
        let root = temp_root(tag);
        let paths = RustMixerPaths::under(&root);
        let mut state = AppState::new(paths, DEFAULT_PROFILE_NAME, true).expect("state");
        let id = SessionId::from_guid_str("g-1");
        let mut profile = ChannelProfile::for_session(SessionGuid("g-1".to_owned()));
        profile.custom_name = Some("Spotify".to_owned());
        state
            .channels
            .push(ChannelViewModel::from_profile(&profile, "Spotify"));
        state.channels[0].session_id = Some(id);
        state.profile.channels.insert("g-1".to_owned(), profile);
        state
            .dsp_configs
            .insert("g-1".to_owned(), rm_dsp::types::DspConfig::default());

        let published: Arc<Mutex<Vec<(SessionId, rm_dsp::types::DspConfig)>>> =
            Arc::new(Mutex::new(Vec::new()));
        let sink_log = Arc::clone(&published);
        state.attach_dsp_sink(super::DspSink::new(move |session, config| {
            sink_log.lock().push((session, config));
        }));
        (state, published, id, root)
    }

    #[test]
    fn dsp_editor_opens_edits_and_commits_to_profile_and_engine() {
        let (mut state, published, id, root) = state_with_dsp_channel("dsp-commit");
        assert!(!state.open_dsp_editor(9), "out-of-range channel");
        assert!(state.dsp_editor().is_none());

        assert!(state.open_dsp_editor(0));
        assert!(!state.dsp_editor().expect("editor").is_dirty());
        assert!(state.dsp_toggle_stage("compressor", true));
        assert!(state.dsp_set_param("comp_threshold_db", -30.0));
        assert!(state.dsp_set_eq_band(1, "gain_db", 3.5));
        assert!(state.dsp_editor().expect("editor").is_dirty());

        assert!(state.dsp_toggle_stage("deesser", true));
        assert!(state.dsp_set_param("ducking_trigger", 1.0));

        let model = state.dsp_model();
        assert!(model.dirty);
        assert_eq!(model.stages.row_count(), 6);
        assert!(model
            .stages
            .iter()
            .any(|s| s.key.as_str() == "compressor" && s.enabled));
        assert!(model
            .stages
            .iter()
            .any(|s| s.key.as_str() == "deesser" && s.enabled));
        assert_eq!(model.sliders.row_count(), 6);
        assert_eq!(model.eq_bands.row_count(), 4);

        assert!(state.dsp_commit());
        // The panel closes and the editor is gone.
        assert!(state.dsp_editor().is_none());
        assert_eq!(state.status_text, "DSP applied");
        // The profile entry, the in-memory map and the engine sink got it.
        let saved = state.profile.channels["g-1"].dsp;
        assert!(saved.comp_enabled);
        assert!((saved.comp_threshold_db + 30.0).abs() < 1e-6);
        assert!((saved.eq_bands[1].gain_db - 3.5).abs() < 1e-6);
        assert_eq!(state.channel_dsp_config(0), Some(saved));
        assert_eq!(state.dsp_config_for_guid("g-1"), saved);
        let log = published.lock();
        assert_eq!(log.len(), 1);
        assert_eq!(log[0].0, id);
        assert!(log[0].1.comp_enabled);
        drop(log);

        // Persisted through save_on_close as well.
        let path = state.save_on_close().expect("save");
        let reloaded = rm_config::load_profile(
            &rm_config::types::RustMixerPaths::under(&root)
                .profiles
                .join("Default.toml"),
        )
        .expect("reload");
        assert!(reloaded.channels["g-1"].dsp.comp_enabled);
        assert!(path.exists());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn dsp_editor_reset_close_and_rejected_edits_never_touch_the_profile() {
        let (mut state, published, _id, root) = state_with_dsp_channel("dsp-reject");
        assert!(state.open_dsp_editor(0));
        assert!(state.dsp_toggle_stage("limiter", true));
        assert!(state.dsp_reset());
        assert!(!state.dsp_editor().expect("editor").is_dirty());

        // Unknown fields and non-finite values are rejected and reported.
        assert!(!state.dsp_toggle_stage("reverb", true));
        assert!(state.dsp_error().contains("reverb"));
        assert!(!state.dsp_set_param("nope", 1.0));
        assert!(state.dsp_error().contains("nope"));
        assert!(!state.dsp_set_param("gain_db", f32::NAN));
        assert!(state.dsp_set_param("gain_db", 3.0));
        assert!(state.dsp_error().is_empty());
        assert!(!state.dsp_set_eq_band(9, "q", 1.0));
        assert!(state.dsp_set_eq_band(0, "q", 1.2));

        // Closing discards the draft without publishing anything.
        state.close_dsp_editor();
        assert!(state.dsp_editor().is_none());
        assert!(!state.dsp_commit());
        assert!(published.lock().is_empty());
        assert_eq!(
            state.channel_dsp_config(0),
            Some(rm_dsp::types::DspConfig::default())
        );
        assert_eq!(
            state.profile.channels["g-1"].dsp,
            rm_dsp::types::DspConfig::default()
        );

        // No editor open: every mutation is a no-op.
        assert!(!state.dsp_toggle_stage("gate", true));
        assert!(!state.dsp_set_param("gain_db", 1.0));
        assert!(!state.dsp_set_eq_band(0, "q", 1.0));
        assert!(!state.dsp_reset());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn dsp_commit_refuses_a_draft_rm_dsp_rejects_and_keeps_the_editor_open() {
        let (mut state, published, _id, root) = state_with_dsp_channel("dsp-invalid");
        // A profile whose saved DSP is invalid (ducking hold below 200 ms)
        // can be opened but not committed again until fixed.
        let mut broken = rm_dsp::types::DspConfig::default();
        broken.ducking_target = true;
        broken.ducking_hold_ms = 10.0;
        state.dsp_configs.insert("g-1".to_owned(), broken);
        state.profile.channels.get_mut("g-1").expect("entry").dsp = broken;

        assert!(state.open_dsp_editor(0));
        assert!(!state.dsp_commit());
        assert!(state.dsp_editor().is_some(), "editor stays open");
        assert!(!state.dsp_error().is_empty());
        assert!(published.lock().is_empty());

        // Fixing the hold and committing succeeds.
        assert!(state.dsp_set_param("ducking_hold_ms", 250.0));
        assert!(state.dsp_commit());
        assert_eq!(published.lock().len(), 1);
        assert!((state.profile.channels["g-1"].dsp.ducking_hold_ms - 250.0).abs() < 1e-6);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn dsp_chain_survives_profile_switch_and_apply_channel_profile() {
        use rm_audio::types::{SessionEvent, SessionId as AudioSessionId};
        let (mut state, _published, id, root) = state_with_dsp_channel("dsp-profiles");
        assert!(state.open_dsp_editor(0));
        assert!(state.dsp_toggle_stage("eq", true));
        assert!(state.dsp_set_param("gain_db", 2.5));
        assert!(state.dsp_commit());
        let committed = state.channel_dsp_config(0).expect("config");
        assert!(committed.eq_enabled);

        // Switching away and back keeps the committed chain, because the
        // profile was saved with it and the switch rebuilds the DSP map.
        state.save_on_close().expect("persist Default");
        state.save_profile_as("Streaming").expect("save as");
        state.switch_profile(DEFAULT_PROFILE_NAME).expect("switch");
        assert!(state.dsp_editor().is_none());
        assert_eq!(state.profile.channels["g-1"].dsp, committed);

        // Switching to the saved "Streaming" profile reloads its chains too.
        state.switch_profile("Streaming").expect("switch back");
        assert_eq!(state.profile.channels["g-1"].dsp, committed);

        // A profile with a different chain replaces the in-memory map.
        let mut other = rm_config::AppProfile {
            name: "Other".to_owned(),
            ..rm_config::AppProfile::default()
        };
        let mut other_channel = ChannelProfile::for_session(SessionGuid("g-1".to_owned()));
        other_channel.dsp.limiter_enabled = true;
        other.channels.insert("g-1".to_owned(), other_channel);
        rm_config::save_profile(&state.paths, &other).expect("save other");
        state.switch_profile("Other").expect("switch other");
        assert!(state.dsp_config_for_guid("g-1").limiter_enabled);
        assert!(!state.dsp_config_for_guid("g-1").eq_enabled);
        state.switch_profile("Streaming").expect("switch streaming");
        assert!(!state.dsp_config_for_guid("g-1").limiter_enabled);
        assert!(state.dsp_config_for_guid("g-1").eq_enabled);

        // An AutoConfigured event for the live channel applies the profile's
        // DSP chain (the switch above rebuilt the channel list from the
        // profile-only view models, so re-attach the live session first).
        state.channels[0].session_id = Some(id);
        let mut profile = ChannelProfile::for_session(SessionGuid("g-1".to_owned()));
        profile.dsp = committed;
        let event = SessionEvent::AutoConfigured { id, profile };
        assert!(state.apply_session_event(&event));
        assert_eq!(state.dsp_config_for_guid("g-1"), committed);
        assert_eq!(state.channel_dsp_config(0), Some(committed));

        // An appearing session loads its saved chain; a new one gets defaults.
        let fresh_id = AudioSessionId::from_guid_str("g-new");
        let appeared = SessionEvent::Appeared {
            id: fresh_id,
            guid: SessionGuid("g-new".to_owned()),
            pid: 7,
            display_name: "Discord".to_owned(),
            exe_path: r"C:\Discord\Discord.exe".to_owned(),
        };
        assert!(state.apply_session_event(&appeared));
        assert_eq!(
            state.dsp_config_for_guid("g-new"),
            rm_dsp::types::DspConfig::default()
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn save_on_close_merges_in_memory_dsp_into_the_profile_file() {
        let (mut state, _published, _id, root) = state_with_dsp_channel("dsp-close-merge");
        // Simulate a chain that reached the map without touching the profile
        // struct (a guide-less channel outside the editor path).
        let mut chain = rm_dsp::types::DspConfig::default();
        chain.limiter_enabled = true;
        chain.limiter_ceiling_db = -3.0;
        state.dsp_configs.insert("g-1".to_owned(), chain);
        assert!(!state.profile.channels["g-1"].dsp.limiter_enabled);

        state.save_on_close().expect("save");
        let reloaded = rm_config::load_profile(
            &rm_config::types::RustMixerPaths::under(&root)
                .profiles
                .join("Default.toml"),
        )
        .expect("reload");
        assert!(reloaded.channels["g-1"].dsp.limiter_enabled);
        assert!((reloaded.channels["g-1"].dsp.limiter_ceiling_db + 3.0).abs() < 1e-6);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn refresh_dsp_panel_publishes_the_open_draft_to_the_window() {
        let (mut state, _published, _id, root) = state_with_dsp_channel("dsp-window");
        let ui = crate::test_platform::new_window();
        state.refresh_dsp_panel(&ui);
        assert!(!ui.get_dsp_active());

        assert!(state.open_dsp_editor(0));
        assert!(state.dsp_set_param("gain_db", 4.0));
        state.refresh_dsp_panel(&ui);
        assert!(ui.get_dsp_active());
        assert_eq!(ui.get_dsp_channel_name().as_str(), "Spotify");
        let model = ui.get_dsp();
        assert!(model.dirty);
        let gain = model
            .sliders
            .iter()
            .find(|slider| slider.key.as_str() == "gain_db")
            .expect("gain slider");
        assert!((gain.value - 4.0).abs() < 1e-6);
        assert!(gain.value_text.as_str().contains("4.0"));
        assert!(model
            .stages
            .iter()
            .any(|stage| stage.key.as_str() == "limiter"));

        state.close_dsp_editor();
        state.refresh_dsp_panel(&ui);
        assert!(!ui.get_dsp_active());
        assert_eq!(ui.get_dsp_channel_name().as_str(), "");
        let _ = std::fs::remove_dir_all(&root);
    }

    // ======================================================================
    // PRODUCT 3 — CHANNEL PLUGINS
    // ======================================================================

    /// Builds a state with one live channel and the engine's native plugin
    /// manager attached.
    #[cfg(feature = "clap-plugins")]
    fn plugin_state(
        tag: &str,
    ) -> (
        AppState,
        Arc<rm_audio::plugins::PluginManager>,
        std::path::PathBuf,
    ) {
        let root = temp_root(tag);
        let paths = RustMixerPaths::under(&root);
        let mut state = AppState::new(paths, DEFAULT_PROFILE_NAME, true).expect("state");
        state.channels.push(ChannelViewModel {
            session_id: Some(SessionId::from_guid_str("g-plugin")),
            session_guid: Some("g-plugin".to_owned()),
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
            exclusive: false,
            plugin_id: String::new(),
            plugin_bypassed: false,
            visible: true,
        });
        let manager = Arc::new(rm_audio::plugins::PluginManager::native());
        state.attach_plugin_manager(Arc::clone(&manager));
        (state, manager, root)
    }

    #[cfg(not(feature = "clap-plugins"))]
    #[test]
    fn plugin_controls_are_inert_without_the_clap_plugins_feature() {
        let root = temp_root("plugin-off");
        let mut state =
            AppState::new(RustMixerPaths::under(&root), DEFAULT_PROFILE_NAME, true).expect("state");
        let profile = ChannelProfile::for_session(SessionGuid("g-off".to_owned()));
        state
            .channels
            .push(ChannelViewModel::from_profile(&profile, "Spotify"));
        // The status label and feature flag report the disabled build.
        assert!(!state.plugin_feature_enabled());
        assert_eq!(
            state.plugin_status_label(),
            "plugins disabled in this build"
        );
        assert!(state.plugin_choices().is_empty());
        // Every plugin action is a safe no-op and leaves the status line alone.
        assert!(!state.set_channel_plugin(0, "native:gain-trim"));
        assert!(!state.clear_channel_plugin(0));
        assert!(!state.toggle_channel_plugin_bypass(0));
        assert!(!state.cycle_channel_plugin(0));
        assert!(!state.channel_has_plugin(0));
        assert_eq!(state.status_text, "ready");
        assert!(state.channels[0].plugin_id.is_empty());
        // The window properties reflect the disabled build.
        let ui = crate::test_platform::new_window();
        state.sync_to_window(&ui);
        assert!(!ui.get_plugin_enabled());
        assert_eq!(
            ui.get_plugin_status().as_str(),
            "plugins disabled in this build"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(not(feature = "clap-plugins"))]
    #[test]
    fn plugin_badge_cycles_are_inert_without_the_feature() {
        let root = temp_root("plugin-cycle-off");
        let paths = RustMixerPaths::under(&root);
        let mut state = AppState::new(paths, DEFAULT_PROFILE_NAME, true).expect("state");
        let profile = ChannelProfile::for_session(SessionGuid("g-off2".to_owned()));
        state
            .channels
            .push(ChannelViewModel::from_profile(&profile, "Discord"));
        state.channels[0].plugin_id = "native:gain-trim".to_owned();
        assert!(!state.cycle_channel_plugin(0));
        assert_eq!(state.channels[0].plugin_id, "native:gain-trim");
        assert!(!state.set_channel_plugin_bypassed(0, true));
        assert!(!state.channels[0].plugin_bypassed);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(feature = "clap-plugins")]
    #[test]
    fn plugin_controls_with_no_manager_attached_report_the_reason() {
        let root = temp_root("plugin-nomgr");
        let paths = RustMixerPaths::under(&root);
        let mut state = AppState::new(paths, DEFAULT_PROFILE_NAME, true).expect("state");
        let mut profile = ChannelProfile::for_session(SessionGuid("g-nomgr".to_owned()));
        profile.custom_name = Some("Spotify".to_owned());
        let mut channel = ChannelViewModel::from_profile(&profile, "Spotify");
        channel.session_id = Some(SessionId::from_guid_str("g-nomgr"));
        state.channels.push(channel);
        // A channel without a live session id cannot take a plugin even with
        // the manager attached.
        assert!(state.plugin_feature_enabled());
        assert!(!state.set_channel_plugin(0, rm_audio::plugins::NATIVE_GAIN_ID));
        assert_eq!(state.status_text, "plugin manager unavailable");

        let manager = Arc::new(rm_audio::plugins::PluginManager::native());
        state.attach_plugin_manager(manager);
        // Now the manager is present, but the second channel has no session.
        let mut offline = ChannelProfile::for_session(SessionGuid("g-offline".to_owned()));
        offline.custom_name = Some("Offline".to_owned());
        state
            .channels
            .push(ChannelViewModel::from_profile(&offline, "Offline"));
        assert!(!state.set_channel_plugin(1, rm_audio::plugins::NATIVE_GAIN_ID));
        assert_eq!(state.status_text, "channel has no live session");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(feature = "clap-plugins")]
    #[test]
    fn plugin_choices_list_the_native_host_effects() {
        let (mut state, _manager, root) = plugin_state("plugin-choices");
        assert!(state.plugin_feature_enabled());
        let choices = state.plugin_choices();
        assert_eq!(choices.len(), 2);
        assert_eq!(choices[0].0, rm_audio::plugins::NATIVE_GAIN_ID);
        assert!(choices[0].1.contains("Gain Trim"), "{}", choices[0].1);
        assert!(choices[0].1.contains("native"), "{}", choices[0].1);
        assert_eq!(choices[1].0, rm_audio::plugins::NATIVE_PASSTHROUGH_ID);
        assert_eq!(
            state.plugin_status_label(),
            "native:gain-trim, native:passthrough"
        );
        // Without an attached manager the picker is empty and says so.
        let root2 = temp_root("plugin-none");
        let state = AppState::new(RustMixerPaths::under(&root2), DEFAULT_PROFILE_NAME, true)
            .expect("state");
        assert_eq!(state.plugin_status_label(), "no plugins");
        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::remove_dir_all(&root2);
    }

    #[cfg(feature = "clap-plugins")]
    #[test]
    fn selecting_bypassing_and_clearing_a_channel_plugin_updates_the_model() {
        let (mut state, manager, root) = plugin_state("plugin-select");
        let session = SessionId::from_guid_str("g-plugin");

        // Unknown plugins and unknown channels are rejected with a status line.
        assert!(!state.set_channel_plugin(0, "com.missing.fx"));
        assert!(
            state.status_text.contains("unknown plugin"),
            "{}",
            state.status_text
        );
        assert!(!state.set_channel_plugin(5, rm_audio::plugins::NATIVE_GAIN_ID));
        assert!(!state.channel_has_plugin(0));

        // Selecting a valid plugin updates the channel view and the manager.
        assert!(state.set_channel_plugin(0, rm_audio::plugins::NATIVE_GAIN_ID));
        assert!(state.channel_has_plugin(0));
        assert_eq!(
            state.channels[0].plugin_id,
            rm_audio::plugins::NATIVE_GAIN_ID
        );
        assert!(!state.channels[0].plugin_bypassed);
        assert!(
            state.status_text.starts_with("plugin: "),
            "{}",
            state.status_text
        );
        assert!(manager.has_plugin(session));
        assert_eq!(
            manager.selection(session).plugin_id.as_deref(),
            Some(rm_audio::plugins::NATIVE_GAIN_ID)
        );

        // The instance was shipped to the channel mailbox: a slot built on the
        // same mailbox loads it.
        let handle = manager.slot_handle(session);
        let mut slot = rm_audio::plugins::PluginSlot::new(handle.mailbox());
        let mut block = vec![0.5_f32; 4];
        slot.process(&mut block, 2);
        assert_eq!(
            slot.loaded_id().as_deref(),
            Some(rm_audio::plugins::NATIVE_GAIN_ID)
        );

        // Bypass through the toggle and through the explicit setter.
        assert!(state.toggle_channel_plugin_bypass(0));
        assert!(state.channels[0].plugin_bypassed);
        assert_eq!(state.status_text, "plugin bypassed");
        assert!(manager.selection(session).bypassed);
        assert!(!state.toggle_channel_plugin_bypass(0) == false);
        assert!(!state.channels[0].plugin_bypassed);
        assert_eq!(state.status_text, "plugin enabled");
        assert!(state.set_channel_plugin_bypassed(0, true));
        assert!(state.channels[0].plugin_bypassed);
        assert!(state.set_channel_plugin_bypassed(0, false));
        assert!(!state.channels[0].plugin_bypassed);

        // Clearing removes the plugin from the model and the manager.
        assert!(state.clear_channel_plugin(0));
        assert!(!state.channel_has_plugin(0));
        assert!(state.channels[0].plugin_id.is_empty());
        assert!(!manager.has_plugin(session));
        assert!(!state.clear_channel_plugin(0), "nothing left to clear");
        assert!(!state.toggle_channel_plugin_bypass(0), "nothing to bypass");
        assert!(!state.toggle_channel_plugin_bypass(7), "unknown channel");

        // Selecting through set_channel_plugin with an empty id clears too.
        assert!(state.set_channel_plugin(0, rm_audio::plugins::NATIVE_PASSTHROUGH_ID));
        assert!(state.channel_has_plugin(0));
        assert!(state.set_channel_plugin(0, "   "));
        assert!(!state.channel_has_plugin(0));
        assert_eq!(state.status_text, "plugin cleared");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(feature = "clap-plugins")]
    #[test]
    fn the_plugin_badge_cycles_none_through_each_effect_and_back() {
        let (mut state, _manager, root) = plugin_state("plugin-cycle");
        assert!(state.cycle_channel_plugin(0));
        assert_eq!(
            state.channels[0].plugin_id,
            rm_audio::plugins::NATIVE_GAIN_ID
        );
        assert!(state.cycle_channel_plugin(0));
        assert_eq!(
            state.channels[0].plugin_id,
            rm_audio::plugins::NATIVE_PASSTHROUGH_ID
        );
        assert!(state.cycle_channel_plugin(0));
        assert!(state.channels[0].plugin_id.is_empty());
        assert_eq!(state.status_text, "plugin cleared");
        // With no manager attached the cycle reports that nothing is offered.
        let root2 = temp_root("plugin-cycle-none");
        let paths = RustMixerPaths::under(&root2);
        let mut bare = AppState::new(paths, DEFAULT_PROFILE_NAME, true).expect("state");
        let profile = ChannelProfile::for_session(SessionGuid("g-bare".to_owned()));
        bare.channels
            .push(ChannelViewModel::from_profile(&profile, "Bare"));
        assert!(!bare.cycle_channel_plugin(0));
        assert_eq!(bare.status_text, "no plugins available");
        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::remove_dir_all(&root2);
    }

    #[cfg(feature = "clap-plugins")]
    #[test]
    fn plugin_callbacks_reach_the_window_and_the_window_mirrors_the_model() {
        let (state, _manager, root) = plugin_state("plugin-window");
        let ui = crate::test_platform::new_window();
        state.sync_to_window(&ui);
        assert!(ui.get_plugin_enabled());
        assert_eq!(
            ui.get_plugin_status().as_str(),
            "native:gain-trim, native:passthrough"
        );
        assert_eq!(
            ui.get_channels()
                .row_data(0)
                .expect("channel 0")
                .plugin_id
                .as_str(),
            ""
        );
        assert!(
            !ui.get_channels()
                .row_data(0)
                .expect("channel 0")
                .plugin_bypassed
        );

        let state = Arc::new(Mutex::new(state));
        super::wire_plugin_callbacks(&ui, Arc::clone(&state));

        // Clicking the plugin badge loads the first effect.
        ui.invoke_channel_plugin_requested(0);
        assert_eq!(
            ui.get_channels()
                .row_data(0)
                .expect("channel 0")
                .plugin_id
                .as_str(),
            rm_audio::plugins::NATIVE_GAIN_ID
        );
        assert!(ui.get_status_text().as_str().starts_with("plugin: "));
        // A second click moves to the next effect.
        ui.invoke_channel_plugin_requested(0);
        assert_eq!(
            ui.get_channels()
                .row_data(0)
                .expect("channel 0")
                .plugin_id
                .as_str(),
            rm_audio::plugins::NATIVE_PASSTHROUGH_ID
        );
        // The bypass button flips the flag on the model.
        ui.invoke_channel_plugin_bypass_toggled(0);
        assert!(
            ui.get_channels()
                .row_data(0)
                .expect("channel 0")
                .plugin_bypassed
        );
        assert_eq!(ui.get_status_text().as_str(), "plugin bypassed");
        ui.invoke_channel_plugin_bypass_toggled(0);
        assert!(
            !ui.get_channels()
                .row_data(0)
                .expect("channel 0")
                .plugin_bypassed
        );
        assert_eq!(ui.get_status_text().as_str(), "plugin enabled");
        // A negative index is ignored.
        ui.invoke_channel_plugin_requested(-1);
        ui.invoke_channel_plugin_bypass_toggled(-1);
        assert_eq!(
            ui.get_channels()
                .row_data(0)
                .expect("channel 0")
                .plugin_id
                .as_str(),
            rm_audio::plugins::NATIVE_PASSTHROUGH_ID
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    // ======================================================================
    // SETTINGS PANEL (§0.6, §0.8, §0.11)
    // ======================================================================

    #[test]
    fn settings_panel_opens_closes_and_publishes_the_profile() {
        use super::{AppState, DEFAULT_PROFILE_NAME};
        use rm_config::types::RustMixerPaths;

        let root = temp_root("settings-open");
        let mut state =
            AppState::new(RustMixerPaths::under(&root), DEFAULT_PROFILE_NAME, true).expect("state");
        let ui = crate::test_platform::new_window();
        state.sync_to_window(&ui);
        assert!(!ui.get_settings_open());
        assert_eq!(ui.get_settings_theme().as_str(), "Dark");
        assert_eq!(ui.get_settings_theme_path().as_str(), "");
        assert_eq!(ui.get_settings_language().as_str(), "en");
        assert_eq!(ui.get_settings_view_mode().as_str(), "FullColumn");
        assert!(ui.get_settings_backup_auto());
        assert_eq!(ui.get_settings_backup_days_text().as_str(), "30");
        assert_eq!(ui.get_settings_backup_files_text().as_str(), "50");
        assert!(!ui.get_settings_diagnostic_wav());
        assert_eq!(
            ui.get_settings_profile_name().as_str(),
            DEFAULT_PROFILE_NAME
        );
        assert_eq!(ui.get_settings_labels().title.as_str(), "Settings");
        assert_eq!(ui.get_settings_hotkeys().row_count(), 5);
        assert_eq!(
            ui.get_settings_hotkeys()
                .row_data(0)
                .expect("row")
                .key
                .as_str(),
            "mute_monitor"
        );

        state.open_settings();
        state.publish_settings(&ui);
        assert!(ui.get_settings_open());
        assert_eq!(ui.get_settings_status().as_str(), "Settings applied");
        state.close_settings();
        state.publish_settings(&ui);
        assert!(!ui.get_settings_open());

        // The window callbacks drive the same transitions.
        crate::app::wire_settings_callbacks(&ui, Arc::new(parking_lot::Mutex::new(state)));
        ui.invoke_settings_open_requested();
        assert!(ui.get_settings_open());
        ui.invoke_settings_closed();
        assert!(!ui.get_settings_open());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn settings_theme_language_and_view_mode_edits_apply_immediately() {
        use super::{AppState, DEFAULT_PROFILE_NAME};
        use rm_config::types::{RustMixerPaths, UiTheme, UiViewMode};

        let root = temp_root("settings-theme");
        let mut state =
            AppState::new(RustMixerPaths::under(&root), DEFAULT_PROFILE_NAME, true).expect("state");
        let ui = crate::test_platform::new_window();

        assert!(state.set_theme_choice("Light"));
        assert_eq!(state.profile.ui_theme, UiTheme::Light);
        state.publish_theme(&ui);
        assert_eq!(ui.get_theme_bg().as_argb_encoded(), 0xffeff1f5);
        assert!(state.set_theme_choice("System"));
        assert_eq!(state.profile.ui_theme, UiTheme::System);
        assert!(!state.set_theme_choice("Neon"));
        assert_eq!(state.profile.ui_theme, UiTheme::System);

        // Custom palette path creates the variant and is stored trimmed.
        assert!(state.set_theme_path("  palettes/ocean.toml  "));
        assert_eq!(
            state.profile.ui_theme,
            UiTheme::Custom {
                palette_toml_path: "palettes/ocean.toml".to_owned()
            }
        );
        state.publish_settings(&ui);
        assert_eq!(ui.get_settings_theme().as_str(), "Custom");
        assert_eq!(ui.get_settings_theme_path().as_str(), "palettes/ocean.toml");
        // An empty path keeps the default palette file name.
        assert!(state.set_theme_path("   "));
        assert_eq!(
            state.profile.ui_theme,
            UiTheme::Custom {
                palette_toml_path: "palette.toml".to_owned()
            }
        );

        // Language: only the supported tags are accepted.
        assert!(state.set_ui_language("es"));
        assert_eq!(state.profile.ui_language, "es");
        assert_eq!(state.status_text, "listo");
        state.publish_labels(&ui);
        assert_eq!(ui.get_monitor_bus_title().as_str(), "Bus Monitor");
        assert!(!state.set_ui_language("fr"));
        assert_eq!(state.profile.ui_language, "es");
        state.publish_settings(&ui);
        assert_eq!(ui.get_settings_labels().title.as_str(), "Ajustes");
        assert_eq!(
            ui.get_settings_hotkeys()
                .row_data(0)
                .expect("row")
                .label
                .as_str(),
            "Silenciar monitor"
        );

        // View mode: choice name round-trip, unknown rejected.
        assert!(state.set_view_mode_choice("Compact"));
        assert_eq!(state.profile.ui_view_mode, UiViewMode::Compact);
        state.publish_view_mode(&ui);
        assert_eq!((ui.get_view_width(), ui.get_view_height()), (640, 320));
        assert!(!state.set_view_mode_choice("Huge"));
        assert_eq!(state.profile.ui_view_mode, UiViewMode::Compact);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn settings_backup_thresholds_and_diagnostic_toggle_are_bounded() {
        use super::{AppState, DEFAULT_PROFILE_NAME};
        use crate::settings::{
            BACKUP_DAYS_MAX, BACKUP_DAYS_MIN, BACKUP_FILES_MAX, BACKUP_FILES_MIN,
        };
        use rm_config::types::RustMixerPaths;

        let root = temp_root("settings-backup");
        let mut state =
            AppState::new(RustMixerPaths::under(&root), DEFAULT_PROFILE_NAME, true).expect("state");
        let ui = crate::test_platform::new_window();

        assert!(state.toggle_backup_auto());
        assert!(!state.profile.backup.auto_backup_on_close);
        assert!(state.toggle_backup_auto());
        assert!(state.profile.backup.auto_backup_on_close);

        assert_eq!(state.step_backup_days(1), 31);
        assert_eq!(state.step_backup_days(-1), 30);
        // Clamped at both ends of the documented range.
        for _ in 0..100 {
            state.step_backup_days(-1);
        }
        assert_eq!(state.profile.backup.max_age_days, BACKUP_DAYS_MIN);
        assert_eq!(state.step_backup_days(5000), BACKUP_DAYS_MAX);
        state.step_backup_days(-1);
        assert_eq!(state.profile.backup.max_age_days, BACKUP_DAYS_MAX - 1);

        assert_eq!(state.step_backup_files(1), 51);
        for _ in 0..2000 {
            state.step_backup_files(1);
        }
        assert_eq!(state.profile.backup.max_files, BACKUP_FILES_MAX);
        assert_eq!(state.step_backup_files(-5000), BACKUP_FILES_MIN);

        // Diagnostic toggle flips and explains itself on the panel status.
        assert!(!state.diagnostic_wav);
        assert!(state.toggle_diagnostic_wav());
        assert!(state.diagnostic_wav);
        assert!(state.settings_status.contains("diagnostic WAV"));
        assert!(!state.toggle_diagnostic_wav());
        assert!(!state.diagnostic_wav);
        state.step_backup_days(1);
        state.publish_settings(&ui);
        assert_eq!(
            ui.get_settings_backup_days_text().as_str(),
            state.profile.backup.max_age_days.to_string()
        );
        assert!(!ui.get_settings_diagnostic_wav());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn settings_hotkeys_and_profiles_edit_the_profile() {
        use super::{AppState, DEFAULT_PROFILE_NAME};
        use rm_config::types::RustMixerPaths;

        let root = temp_root("settings-hotkeys");
        let mut state =
            AppState::new(RustMixerPaths::under(&root), DEFAULT_PROFILE_NAME, true).expect("state");
        let ui = crate::test_platform::new_window();

        // Hotkey edit marks the map dirty for the hotkey timer.
        assert!(!state.take_hotkeys_dirty());
        assert!(state.set_hotkey("mute_monitor", " Ctrl+Shift+M "));
        assert_eq!(
            state.profile.hotkeys.mute_monitor.as_deref(),
            Some("Ctrl+Shift+M")
        );
        assert!(state.take_hotkeys_dirty());
        assert!(!state.take_hotkeys_dirty());
        assert!(!state.set_hotkey("unknown", "Ctrl+A"));
        assert!(!state.take_hotkeys_dirty());
        // Clearing a binding.
        assert!(state.set_hotkey("mute_monitor", ""));
        assert_eq!(state.profile.hotkeys.mute_monitor, None);
        assert!(state.take_hotkeys_dirty());
        assert!(state.set_hotkey("toggle_mini_mode", "Ctrl+Shift+Space"));
        assert!(state.take_hotkeys_dirty());
        state.publish_settings(&ui);
        let rows = ui.get_settings_hotkeys();
        let mini = rows
            .iter()
            .find(|row| row.key.as_str() == "toggle_mini_mode")
            .expect("toggle_mini_mode row");
        assert_eq!(mini.value_text.as_str(), "Ctrl+Shift+Space");

        // save-as writes a new profile file and lists both.
        let mut fresh =
            AppState::new(RustMixerPaths::under(&root), DEFAULT_PROFILE_NAME, true).expect("state");
        rm_config::save_profile(&fresh.paths, &fresh.profile).expect("save default");
        fresh.set_settings_profile_name("  Gaming  ");
        assert_eq!(fresh.settings_profile_name, "Gaming");
        fresh.set_settings_profile_name("Gaming");
        let path = fresh.save_settings_profile_as().expect("save as");
        assert_eq!(path, fresh.paths.profiles.join("Gaming.toml"));
        assert_eq!(fresh.profile.name, "Gaming");
        assert!(path.exists());
        assert!(fresh.settings_status.contains("profile saved"));
        fresh.publish_settings(&ui);
        let profiles = ui.get_settings_profiles();
        assert!(profiles
            .iter()
            .any(|entry| entry.name.as_str() == "Gaming" && entry.active));
        assert!(profiles
            .iter()
            .any(|entry| entry.name.as_str() == DEFAULT_PROFILE_NAME && !entry.active));

        // An invalid name is rejected and reported on the panel status.
        fresh.set_settings_profile_name("bad/name");
        assert!(fresh.save_settings_profile_as().is_err());
        assert!(fresh.settings_status.contains("Invalid value"));

        // Switching to another existing profile loads it; unknown names fail.
        assert!(fresh.choose_settings_profile(DEFAULT_PROFILE_NAME));
        assert_eq!(fresh.profile.name, DEFAULT_PROFILE_NAME);
        assert_eq!(fresh.settings_profile_name, DEFAULT_PROFILE_NAME);
        assert!(!fresh.choose_settings_profile("../missing"));
        assert!(fresh.settings_status.contains("Invalid value"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn settings_window_callbacks_drive_every_control() {
        use super::{AppState, DEFAULT_PROFILE_NAME};
        use rm_config::types::{RustMixerPaths, UiTheme, UiViewMode};

        let root = temp_root("settings-callbacks");
        let state = Arc::new(parking_lot::Mutex::new(
            AppState::new(RustMixerPaths::under(&root), DEFAULT_PROFILE_NAME, true).expect("state"),
        ));
        let ui = crate::test_platform::new_window();
        state.lock().sync_to_window(&ui);
        crate::app::wire_settings_callbacks(&ui, Arc::clone(&state));

        ui.invoke_settings_open_requested();
        assert!(state.lock().settings_open);
        ui.invoke_settings_theme_chosen("Light".into());
        assert_eq!(state.lock().profile.ui_theme, UiTheme::Light);
        assert_eq!(ui.get_theme_bg().as_argb_encoded(), 0xffeff1f5);
        ui.invoke_settings_theme_path_changed("ocean.toml".into());
        assert_eq!(
            state.lock().profile.ui_theme,
            UiTheme::Custom {
                palette_toml_path: "ocean.toml".to_owned()
            }
        );
        // The theme callback republishes the palette: the missing custom file
        // falls back to the dark background (Light was published above).
        assert_eq!(ui.get_theme_bg().as_argb_encoded(), 0xff1e1e2e);
        ui.invoke_settings_language_chosen("es".into());
        assert_eq!(state.lock().profile.ui_language, "es");
        assert_eq!(ui.get_monitor_bus_title().as_str(), "Bus Monitor");
        ui.invoke_settings_view_mode_chosen("Mini".into());
        assert_eq!(state.lock().profile.ui_view_mode, UiViewMode::Mini);
        assert!(!ui.get_show_channels());
        ui.invoke_settings_backup_auto_toggled();
        assert!(!state.lock().profile.backup.auto_backup_on_close);
        ui.invoke_settings_backup_days_changed(1);
        assert_eq!(state.lock().profile.backup.max_age_days, 31);
        ui.invoke_settings_backup_files_changed(-1);
        assert_eq!(state.lock().profile.backup.max_files, 49);
        ui.invoke_settings_diagnostic_wav_toggled();
        assert!(state.lock().diagnostic_wav);
        ui.invoke_settings_hotkey_changed("mute_stream".into(), "Ctrl+Shift+S".into());
        assert_eq!(
            state.lock().profile.hotkeys.mute_stream.as_deref(),
            Some("Ctrl+Shift+S")
        );
        ui.invoke_settings_profile_name_edited("Studio".into());
        assert_eq!(state.lock().settings_profile_name, "Studio");
        ui.invoke_settings_profile_save_requested();
        assert_eq!(state.lock().profile.name, "Studio");
        assert!(state.lock().paths.profiles.join("Studio.toml").exists());
        ui.invoke_settings_profile_chosen(DEFAULT_PROFILE_NAME.into());
        assert_eq!(state.lock().profile.name, DEFAULT_PROFILE_NAME);
        ui.invoke_settings_closed();
        assert!(!state.lock().settings_open);
        let _ = std::fs::remove_dir_all(&root);
    }

    // ======================================================================
    // §0.6 new-app notice, §3.3 visibility / devices / profiles, §0.9 recovery
    // ======================================================================

    /// Builds a state with `count` profile-backed channels named `App0..`.
    fn state_with_channels(tag: &str, count: usize) -> (AppState, std::path::PathBuf) {
        let root = temp_root(tag);
        let paths = RustMixerPaths::under(&root);
        let mut state = AppState::new(paths, DEFAULT_PROFILE_NAME, true).expect("state");
        for index in 0..count {
            let guid = format!("g-{index}");
            let name = format!("App{index}");
            let mut profile = ChannelProfile::for_session(SessionGuid(guid.clone()));
            profile.custom_name = Some(name.clone());
            state.profile.channels.insert(guid.clone(), profile.clone());
            state.channels.push(ChannelViewModel {
                session_id: Some(SessionId::from_guid_str(&guid)),
                session_guid: Some(guid),
                name,
                volume: 0.5,
                peak_l: 0.0,
                peak_r: 0.0,
                muted: false,
                clipped: false,
                pending: false,
                loop_warning: false,
                has_error: false,
                bus: BusKind::Monitor,
                exclusive: false,
                plugin_id: String::new(),
                plugin_bypassed: false,
                visible: true,
            });
        }
        (state, root)
    }

    #[test]
    fn hiding_a_channel_leaves_the_strip_row_without_muting_it() {
        let (mut state, root) = state_with_channels("visibility-hide", 3);
        assert_eq!(state.channel_model().len(), 3);
        assert_eq!(state.hidden_channel_count(), 0);
        assert!(state.hidden_channel_model().is_empty());

        assert!(state.set_channel_visible(1, false));

        // The strip row loses the channel, the mixer state is untouched.
        let shown: Vec<String> = state
            .channel_model()
            .iter()
            .map(|channel| channel.name.to_string())
            .collect();
        assert_eq!(shown, vec!["App0".to_owned(), "App2".to_owned()]);
        assert!(!state.channels[1].visible);
        assert!(!state.channels[1].muted);
        assert!((state.channels[1].volume - 0.5).abs() < 1e-6);
        // The profile remembers the choice.
        assert!(!state.profile.channels["g-1"].visible);

        // Settings lists the hidden channel by its index in the full list.
        let hidden = state.hidden_channel_model();
        assert_eq!(hidden.len(), 1);
        assert_eq!(hidden[0].index, 1);
        assert_eq!(hidden[0].name.as_str(), "App1");
        assert_eq!(state.hidden_channel_count(), 1);

        // Showing it again restores the strip and the profile flag.
        assert!(state.set_channel_visible(1, true));
        assert_eq!(state.channel_model().len(), 3);
        assert!(state.profile.channels["g-1"].visible);
        assert!(state.hidden_channel_model().is_empty());

        // Out-of-range indices change nothing.
        assert!(!state.set_channel_visible(9, false));
        assert!(!state.set_channel_visible(usize::MAX, false));
        assert_eq!(state.channel_model().len(), 3);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn hiding_a_channel_reaches_the_engine_and_survives_a_restart() {
        use rm_audio::session::{SessionDescriptor, SessionRegistry};
        use std::sync::atomic::Ordering;

        let (mut state, root) = state_with_channels("visibility-engine", 1);
        let registry = Arc::new(SessionRegistry::new());
        let descriptor = SessionDescriptor::from_com("g-0", 77, "App0", "");
        let live = registry.insert(&descriptor, BusKind::Monitor);
        assert!(crate::audio_bridge::is_visible(&live));
        state.attach_registry(Arc::clone(&registry));

        assert!(state.set_channel_visible(0, false));
        assert!(!crate::audio_bridge::is_visible(&live));
        // The engine-side mute flag was never touched.
        assert_eq!(live.muted.load(Ordering::Acquire), 0);

        // Persisted and reloaded: the channel stays hidden (§3.3).
        state.save_on_close().expect("save");
        let reloaded = AppState::new(RustMixerPaths::under(&root), DEFAULT_PROFILE_NAME, true)
            .expect("reload");
        let channel = reloaded.profile.channels.get("g-0").expect("channel");
        assert!(!channel.visible);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_new_app_raises_a_pending_channel_and_a_dismissible_notice() {
        use rm_audio::types::SessionEvent;

        let (mut state, root) = state_with_channels("new-app-notice", 0);
        assert!(state.notice_text().is_none());

        let event = SessionEvent::Appeared {
            id: SessionId::from_guid_str("g-new"),
            guid: SessionGuid("g-new".to_owned()),
            pid: 4_242,
            display_name: "Firefox".to_owned(),
            exe_path: "firefox.exe".to_owned(),
        };
        assert!(state.apply_session_event(&event));

        // §0.6 "Option C": pending state plus a non-intrusive notice naming
        // the app; the notice is also shown on the status line.
        assert!(state.channels[0].pending);
        let notice = state.notice_text().expect("notice").to_owned();
        assert!(notice.contains("Firefox"), "{notice}");
        assert_eq!(state.status_text, notice);

        // The banner is published to the window and can be dismissed.
        let ui = crate::test_platform::new_window();
        state.publish_notice(&ui);
        assert!(ui.get_notice_visible());
        assert_eq!(ui.get_notice_text().as_str(), notice);
        assert!(state.dismiss_notice());
        assert!(!state.dismiss_notice());
        state.publish_notice(&ui);
        assert!(!ui.get_notice_visible());
        assert_eq!(ui.get_notice_text().as_str(), "");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn the_default_device_change_restarts_the_render_client_through_the_sink() {
        use super::DeviceRestartSink;
        use rm_audio::types::SessionEvent;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let (mut state, root) = state_with_channels("device-change", 0);
        let restarts = Arc::new(AtomicUsize::new(0));
        let seen = Arc::new(Mutex::new(Vec::<String>::new()));
        let restarts_for_sink = Arc::clone(&restarts);
        let seen_for_sink = Arc::clone(&seen);
        state.attach_device_restart_sink(DeviceRestartSink::new(move |device_id| {
            restarts_for_sink.fetch_add(1, Ordering::AcqRel);
            seen_for_sink.lock().push(device_id.to_owned());
            true
        }));

        let event = SessionEvent::DefaultDeviceChanged {
            new_device_id: "speakers-2".to_owned(),
        };
        assert!(!state.apply_session_event(&event));
        assert_eq!(restarts.load(Ordering::Acquire), 1);
        assert_eq!(seen.lock().as_slice(), ["speakers-2".to_owned()]);
        assert!(state.status_text.contains("speakers-2"));
        assert!(state.status_text.contains("restarted"));
        // The profile is not rewritten by a system-level device change.
        assert_eq!(state.profile.monitor_device_id, None);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn without_an_engine_a_default_device_change_is_only_reported() {
        use rm_audio::types::SessionEvent;

        let (mut state, root) = state_with_channels("device-change-off", 0);
        assert!(
            !state.apply_session_event(&SessionEvent::DefaultDeviceChanged {
                new_device_id: "hdmi".to_owned(),
            })
        );
        assert!(state.status_text.contains("hdmi"), "{}", state.status_text);
        assert!(
            !state.status_text.contains("restarted"),
            "{}",
            state.status_text
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn device_choices_reach_the_engine_the_profile_and_the_disk() {
        use super::DeviceRestartSink;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let (mut state, root) = state_with_channels("device-choice", 0);
        let monitor = Arc::new(Mutex::new(Vec::<String>::new()));
        let stream = Arc::new(Mutex::new(Vec::<Option<String>>::new()));
        let defaults = Arc::new(AtomicUsize::new(0));
        let monitor_for_sink = Arc::clone(&monitor);
        let stream_for_sink = Arc::clone(&stream);
        let defaults_for_sink = Arc::clone(&defaults);
        state.attach_device_restart_sink(
            DeviceRestartSink::new(move |_| {
                defaults_for_sink.fetch_add(1, Ordering::AcqRel);
                false
            })
            .with_monitor_setter(move |device| monitor_for_sink.lock().push(device.to_owned()))
            .with_stream_setter(move |device| {
                stream_for_sink.lock().push(device.map(str::to_owned));
            }),
        );

        state.set_monitor_device("  headset  ");
        assert_eq!(monitor.lock().as_slice(), ["headset".to_owned()]);
        assert_eq!(state.profile.monitor_device_id.as_deref(), Some("headset"));
        assert_eq!(state.monitor_device_label(), "headset");
        assert!(
            state.status_text.contains("headset"),
            "{}",
            state.status_text
        );

        state.set_stream_device("usb-dac");
        assert_eq!(stream.lock().as_slice(), [Some("usb-dac".to_owned())]);
        assert_eq!(state.profile.stream_device_id.as_deref(), Some("usb-dac"));
        assert_eq!(state.stream_device_label(), "usb-dac");

        // Both choices were written to the profile file right away (§3.3).
        let reloaded = AppState::new(RustMixerPaths::under(&root), DEFAULT_PROFILE_NAME, true)
            .expect("reload");
        assert_eq!(
            reloaded.profile.monitor_device_id.as_deref(),
            Some("headset")
        );
        assert_eq!(
            reloaded.profile.stream_device_id.as_deref(),
            Some("usb-dac")
        );

        // An empty id returns to the default device / the virtual device.
        state.set_monitor_device("   ");
        state.set_stream_device("");
        assert_eq!(state.profile.monitor_device_id, None);
        assert_eq!(state.profile.stream_device_id, None);
        assert_eq!(
            monitor.lock().as_slice(),
            ["headset".to_owned(), String::new()]
        );
        assert_eq!(stream.lock().as_slice(), [Some("usb-dac".to_owned()), None]);
        assert_eq!(state.monitor_device_label(), "(system default)");
        assert_eq!(state.stream_device_label(), "(not configured)");
        // The explicit choices never went through the default-device handler.
        assert_eq!(defaults.load(Ordering::Acquire), 0);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn beta_test_writes_a_report_and_updates_the_status_line() {
        let (mut state, root) = state_with_channels("beta-test", 1);
        let written = state.run_beta_test().expect("beta report");
        assert!(written.is_file(), "{}", written.display());
        let text = std::fs::read_to_string(&written).expect("report readable");
        assert!(text.contains("Informe Beta Test"), "{text}");
        assert!(!state.settings_status.is_empty());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn settings_output_device_edits_update_the_draft_and_the_profile() {
        let (mut state, root) = state_with_channels("settings-devices", 0);
        let ui = crate::test_platform::new_window();
        state.open_settings();
        state.publish_settings(&ui);
        assert_eq!(ui.get_settings_monitor_device().as_str(), "");
        assert_eq!(ui.get_settings_stream_device().as_str(), "");
        // The bus headers show what the profile says: no device configured.
        assert_eq!(ui.get_monitor_device().as_str(), "(system default)");
        assert_eq!(ui.get_stream_device().as_str(), "(not configured)");
        // The export path is proposed from the data directory on first open.
        let proposed_path = state.default_export_path();
        let proposed = proposed_path.display().to_string();
        assert_eq!(ui.get_settings_export_path().as_str(), proposed);
        // `Path::ends_with` compares components, not characters, so the same
        // expectation holds with the Windows separator (`exports\Default.toml`).
        assert!(
            proposed_path.ends_with("exports/Default.toml"),
            "{proposed}"
        );

        state.set_settings_monitor_device("headset");
        state.set_settings_stream_device("capture-card");
        state.publish_settings(&ui);
        assert_eq!(ui.get_settings_monitor_device().as_str(), "headset");
        assert_eq!(ui.get_settings_stream_device().as_str(), "capture-card");
        assert_eq!(ui.get_monitor_device().as_str(), "headset");
        assert_eq!(ui.get_stream_device().as_str(), "capture-card");
        // The Settings status line reports the applied change.
        assert!(!ui.get_settings_status().as_str().is_empty());
        assert_eq!(state.settings_monitor_device, "headset");
        assert_eq!(state.settings_stream_device, "capture-card");

        // Reopening the panel re-reads the profile, so a stale draft cannot
        // overwrite the stored choice.
        state.settings_monitor_device = "stale".to_owned();
        state.open_settings();
        assert_eq!(state.settings_monitor_device, "headset");
        assert_eq!(state.settings_stream_device, "capture-card");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn profiles_can_be_exported_as_toml_or_json_from_settings() {
        let (mut state, root) = state_with_channels("export", 1);
        state.profile.monitor_device_id = Some("headset".to_owned());

        let toml_target = root.join("out").join("Copy.toml");
        state.set_settings_export_path(&toml_target.display().to_string());
        assert!(state.export_settings_profile());
        let text = std::fs::read_to_string(&toml_target).expect("exported toml");
        assert!(text.contains("monitor_device_id = \"headset\""), "{text}");
        assert!(
            state.settings_status.contains("Copy.toml"),
            "{}",
            state.settings_status
        );

        let json_target = root.join("out").join("Copy.json");
        state.set_settings_export_path(&format!("  {}  ", json_target.display()));
        assert!(state.export_settings_profile());
        let value: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&json_target).expect("exported json"))
                .expect("json");
        assert_eq!(value["monitor_device_id"], "headset");

        // An empty path falls back to the proposed default path, so one click
        // always writes a file.
        let default_target = state.default_export_path();
        state.set_settings_export_path("   ");
        assert!(state.export_settings_profile());
        assert!(default_target.exists());
        assert_eq!(
            state.settings_export_path,
            default_target.display().to_string()
        );

        // A target that cannot be written is reported, never panics (§4.5).
        let blocker = root.join("blocker");
        std::fs::write(&blocker, "file").expect("blocker");
        state.set_settings_export_path(&blocker.join("Copy.toml").display().to_string());
        assert!(!state.export_settings_profile());
        assert!(!state.settings_status.is_empty());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn deleting_a_profile_never_removes_the_active_one() {
        let (mut state, root) = state_with_channels("delete-profile", 0);
        // The active profile is on disk too (startup writes it on close), plus
        // a second one.
        state.save_on_close().expect("save active");
        state.save_profile_as("Streaming").expect("save as");
        state
            .switch_profile(DEFAULT_PROFILE_NAME)
            .expect("switch back");
        assert!(root.join("profiles").join("Streaming.toml").exists());

        let remaining = state.delete_profile_named("Streaming").expect("delete");
        assert!(!remaining.iter().any(|name| name == "Streaming"));
        assert!(!root.join("profiles").join("Streaming.toml").exists());

        // The active profile is refused: the mixer needs it on disk.
        let refused = state.delete_profile_named(DEFAULT_PROFILE_NAME);
        assert!(matches!(
            refused,
            Err(rm_config::ConfigError::InvalidProfileName { .. })
        ));
        assert!(root.join("profiles").join("Default.toml").exists());

        // An invalid name never reaches the file system.
        assert!(state.delete_profile_named("../evil").is_err());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn deleting_through_the_settings_list_reports_the_reason() {
        let (mut state, root) = state_with_channels("settings-delete", 0);
        state.save_on_close().expect("save active");
        state.save_profile_as("Gaming").expect("save as");
        state
            .switch_profile(DEFAULT_PROFILE_NAME)
            .expect("switch back");

        let names = state.available_profiles();
        let active_index = names
            .iter()
            .position(|n| n == DEFAULT_PROFILE_NAME)
            .expect("active");
        let other_index = names.iter().position(|n| n == "Gaming").expect("other");

        // Deleting the active profile is refused with a translated reason.
        assert!(!state.delete_settings_profile(active_index));
        assert!(root.join("profiles").join("Default.toml").exists());
        assert!(!state.settings_status.is_empty());

        // Deleting the other one removes the file and says so.
        assert!(state.delete_settings_profile(other_index));
        assert!(!root.join("profiles").join("Gaming.toml").exists());
        assert!(
            state.settings_status.contains("Gaming"),
            "{}",
            state.settings_status
        );

        // An index past the end changes nothing.
        assert!(!state.delete_settings_profile(99));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn crash_recovery_is_logged_and_reported_on_the_status_line() {
        use rm_audio::types::SessionEvent;

        let (mut state, root) = state_with_channels("crash-recovery", 2);
        assert!(state.crash_recovery_log().is_none());
        let now = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_800_000_000);

        let path = state.record_crash_recovery(now).expect("crash log entry");
        assert_eq!(path, root.join("logs").join("crash.log"));
        let contents = std::fs::read_to_string(&path).expect("read crash.log");
        assert!(
            contents.contains("\"event\":\"crash_recovery\""),
            "{contents}"
        );
        assert!(contents.contains("\"channels\":2"), "{contents}");
        assert_eq!(state.crash_recovery_log(), Some(path.as_path()));

        // §0.9: the event is shown in the UI and names the log file.
        let _ = state.apply_session_event(&SessionEvent::CrashRecovered);
        assert!(
            state.status_text.starts_with("recovered from crash"),
            "{}",
            state.status_text
        );
        assert!(
            state.status_text.contains("crash.log"),
            "{}",
            state.status_text
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn crash_recovery_without_a_log_file_still_reports_the_recovery() {
        use rm_audio::types::SessionEvent;

        let (mut state, root) = state_with_channels("crash-recovery-nolog", 0);
        assert!(state.crash_recovery_log().is_none());
        let _ = state.apply_session_event(&SessionEvent::CrashRecovered);
        assert_eq!(state.status_text, "recovered from crash");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_broken_profile_is_set_aside_and_dumped_without_stopping_startup() {
        let root = temp_root("broken-profile");
        let paths = RustMixerPaths::under(&root);
        std::fs::create_dir_all(&paths.profiles).expect("profiles dir");
        std::fs::write(paths.profiles.join("Default.toml"), "not toml ===").expect("write broken");

        let mut state = AppState::new(paths, DEFAULT_PROFILE_NAME, true).expect("state");
        let recovery = state.profile_recovery().expect("recovery").clone();
        assert!(
            recovery.reason.contains("parse error"),
            "{}",
            recovery.reason
        );
        let preserved = recovery.preserved_at.clone().expect("preserved file");
        assert!(preserved.exists());
        // §0.9: a crash dump keeps the reason next to the broken file.
        let dump = recovery.crash_dump.clone().expect("crash dump");
        assert!(
            dump.starts_with(&root.join("backups").join("crash")),
            "{dump:?}"
        );
        let body = std::fs::read_to_string(&dump).expect("read dump");
        assert!(body.contains("\"event\":\"crash_recovery\""), "{body}");
        assert!(body.contains("parse error"), "{body}");
        // The notice and the status line both explain what happened.
        assert!(state
            .notice_text()
            .is_some_and(|text| text.contains("Default.toml.corrupt")));
        assert!(
            state.status_text.contains("defaults restored"),
            "{}",
            state.status_text
        );

        // The recovery entry mentions the broken profile too.
        state
            .record_crash_recovery(std::time::SystemTime::now())
            .expect("crash log");
        let log = std::fs::read_to_string(root.join("logs").join("crash.log")).expect("log");
        assert!(
            log.contains("previous run did not close cleanly; Profile parse error"),
            "{log}"
        );
        assert!(log.contains("Default.toml.corrupt-"), "{log}");
        assert!(log.contains("\"channels\":0"), "{log}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn settings_callbacks_for_devices_and_profiles_drive_the_state() {
        let root = temp_root("settings-callbacks");
        let state = Arc::new(Mutex::new(
            AppState::new(RustMixerPaths::under(&root), DEFAULT_PROFILE_NAME, true).expect("state"),
        ));
        let ui = crate::test_platform::new_window();
        super::wire_settings_callbacks(&ui, Arc::clone(&state));

        ui.invoke_settings_open_requested();
        assert!(ui.get_settings_open());

        ui.invoke_settings_monitor_device_changed("headset".into());
        assert_eq!(
            state.lock().profile.monitor_device_id.as_deref(),
            Some("headset")
        );
        assert_eq!(ui.get_settings_monitor_device().as_str(), "headset");
        assert_eq!(ui.get_monitor_device().as_str(), "headset");
        assert!(ui.get_status_text().as_str().contains("headset"));

        ui.invoke_settings_stream_device_changed("usb-dac".into());
        assert_eq!(
            state.lock().profile.stream_device_id.as_deref(),
            Some("usb-dac")
        );
        assert_eq!(ui.get_stream_device().as_str(), "usb-dac");

        ui.invoke_settings_export_path_changed(
            root.join("export.toml")
                .display()
                .to_string()
                .as_str()
                .into(),
        );
        ui.invoke_settings_profile_export_requested();
        assert!(root.join("export.toml").exists());

        // A second profile appears in the list and can be deleted again.
        {
            let mut guard = state.lock();
            guard.save_profile_as("Gaming").expect("save as");
            guard
                .switch_profile(DEFAULT_PROFILE_NAME)
                .expect("switch back");
        }
        ui.invoke_settings_open_requested();
        assert!(ui
            .get_settings_profiles()
            .iter()
            .any(|entry| entry.name.as_str() == "Gaming"));
        let names = state.lock().available_profiles();
        let index = names
            .iter()
            .position(|name| name == "Gaming")
            .expect("index");
        ui.invoke_settings_profile_delete_requested(i32::try_from(index).expect("index"));
        assert!(!root.join("profiles").join("Gaming.toml").exists());
        assert!(!ui
            .get_settings_profiles()
            .iter()
            .any(|entry| entry.name.as_str() == "Gaming"));

        // Deleting the active profile through the UI is refused.
        let names = state.lock().available_profiles();
        let active = names
            .iter()
            .position(|name| name == DEFAULT_PROFILE_NAME)
            .expect("active");
        ui.invoke_settings_profile_delete_requested(i32::try_from(active).expect("index"));
        assert!(root.join("profiles").join("Default.toml").exists());

        // An out-of-range index is ignored.
        ui.invoke_settings_profile_delete_requested(-1);
        ui.invoke_settings_profile_delete_requested(9_999);
        assert!(root.join("profiles").join("Default.toml").exists());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn hidden_channels_are_listed_and_restored_through_the_settings_callback() {
        let root = temp_root("hidden-callback");
        let paths = RustMixerPaths::under(&root);
        let state = Arc::new(Mutex::new(
            AppState::new(paths, DEFAULT_PROFILE_NAME, true).expect("state"),
        ));
        {
            let mut guard = state.lock();
            for index in 0..2 {
                let guid = format!("g-{index}");
                let mut profile = ChannelProfile::for_session(SessionGuid(guid.clone()));
                profile.custom_name = Some(format!("App{index}"));
                guard.profile.channels.insert(guid.clone(), profile.clone());
                guard.channels.push(ChannelViewModel {
                    session_id: Some(SessionId::from_guid_str(&guid)),
                    session_guid: Some(guid),
                    name: format!("App{index}"),
                    volume: 1.0,
                    peak_l: 0.0,
                    peak_r: 0.0,
                    muted: false,
                    clipped: false,
                    pending: false,
                    loop_warning: false,
                    has_error: false,
                    bus: BusKind::Monitor,
                    exclusive: false,
                    plugin_id: String::new(),
                    plugin_bypassed: false,
                    visible: true,
                });
            }
            assert!(guard.set_channel_visible(0, false));
        }
        let ui = crate::test_platform::new_window();
        super::wire_settings_callbacks(&ui, Arc::clone(&state));
        state.lock().publish_settings(&ui);

        assert_eq!(ui.get_settings_hidden_channels().row_count(), 1);
        assert_eq!(
            ui.get_settings_hidden_channels()
                .row_data(0)
                .expect("row")
                .index,
            0
        );

        ui.invoke_settings_channel_shown(0);
        assert!(state.lock().channels[0].visible);
        assert_eq!(ui.get_channels().row_count(), 2);
        assert_eq!(ui.get_settings_hidden_channels().row_count(), 0);

        // An invalid index is ignored.
        ui.invoke_settings_channel_shown(-1);
        ui.invoke_settings_channel_shown(42);
        assert_eq!(ui.get_channels().row_count(), 2);
        let _ = std::fs::remove_dir_all(&root);
    }
}
