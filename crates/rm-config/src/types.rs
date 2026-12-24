// crates/rm-config/src/types.rs
//
// Profile and configuration types for persistence.
// All types are serializable. No audio-thread or OS dependencies here.

// Note: ChannelProfile, SessionGuid and BusKind live in rm-audio::types (see
// §11.1/§11.2 of the canonical document) and are re-exported here for
// convenience. DspConfig is re-exported from rm-dsp because AppProfile
// consumers (rm-ui, tests) build ChannelProfile values without importing
// rm-dsp directly.
pub use rm_audio::types::{BusKind, ChannelProfile, SessionGuid};
pub use rm_dsp::types::DspConfig;

// ==============================================================================
// FULL APPLICATION PROFILE
// ==============================================================================

/// Complete application profile.
/// Stored at: `%LOCALAPPDATA%\RustMixer\profiles\<name>.toml`
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct AppProfile {
    /// Profile name shown in the UI (e.g. "Streaming", "Gaming", "Default").
    pub name: String,

    /// Profile file format version — for future migration.
    /// Current version: 1. Increment when the schema changes.
    pub format_version: u32,

    /// Known channels, keyed by SessionGuid string.
    pub channels: std::collections::HashMap<String, ChannelProfile>,

    /// Master volume for the Monitor Bus: 0.0..=1.0.
    pub master_monitor_vol: f32,

    /// Master volume for the Stream Bus: 0.0..=1.0.
    pub master_stream_vol: f32,

    /// IMMDevice ID for the Monitor Bus output.
    /// None = use the system default device.
    ///
    /// A profile written by v0.2.0 has no such key; it loads as `None`.
    #[serde(default)]
    pub monitor_device_id: Option<String>,

    /// IMMDevice ID for the Stream Bus output.
    /// None = "RustMixer Stream" virtual device.
    ///
    /// A profile written by v0.2.0 has no such key; it loads as `None`.
    #[serde(default)]
    pub stream_device_id: Option<String>,

    /// Global hotkey assignments.
    pub hotkeys: HotkeyMap,

    /// UI theme.
    pub ui_theme: UiTheme,

    /// UI language (BCP-47 tag, e.g. "en", "es"). See §11.4.
    pub ui_language: String,

    /// UI view mode at last save.
    pub ui_view_mode: UiViewMode,

    /// Automatic backup configuration.
    pub backup: BackupConfig,
}

impl Default for AppProfile {
    fn default() -> Self {
        Self {
            name: String::from("Default"),
            format_version: 1,
            channels: std::collections::HashMap::new(),
            master_monitor_vol: 1.0,
            master_stream_vol: 1.0,
            monitor_device_id: None,
            stream_device_id: None,
            hotkeys: HotkeyMap::default(),
            ui_theme: UiTheme::Dark,
            ui_language: String::from("en"),
            ui_view_mode: UiViewMode::FullColumn,
            backup: BackupConfig::default(),
        }
    }
}

// ==============================================================================
// HOTKEY MAP
// ==============================================================================

/// Global hotkey assignments.
/// Each `Option<String>` holds a hotkey string like `"Ctrl+Shift+M"`.
/// None = no hotkey assigned.
#[derive(Debug, Clone, Default, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct HotkeyMap {
    /// Toggles mute on the Monitor Bus.
    pub mute_monitor: Option<String>,
    /// Toggles mute on the Stream Bus.
    pub mute_stream: Option<String>,
    /// Switches the window between normal and Mini mode.
    pub toggle_mini_mode: Option<String>,
    /// Raises the Monitor Bus master volume.
    pub volume_up_monitor: Option<String>,
    /// Lowers the Monitor Bus master volume.
    pub volume_down_monitor: Option<String>,
}

// ==============================================================================
// UI THEME
// ==============================================================================

/// Visual theme for the UI.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum UiTheme {
    /// Dark theme (default).
    Dark,
    /// Light theme.
    Light,
    /// Follow the Windows system theme.
    System,
    /// Custom theme loaded from a TOML palette file.
    Custom {
        /// Path to the `palette.toml` file that defines the custom palette.
        palette_toml_path: String,
    },
}

// ==============================================================================
// UI VIEW MODE
// ==============================================================================

/// UI layout mode.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum UiViewMode {
    /// Full column layout: each channel is a vertical strip.
    FullColumn,
    /// Compact layout: channels are smaller, more fit horizontally.
    Compact,
    /// Mini mode: only master VU meters and bus volumes visible.
    Mini,
}

// ==============================================================================
// BACKUP CONFIGURATION
// ==============================================================================

/// Configuration for the automatic backup system.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct BackupConfig {
    /// Auto-backup session on clean close. Default: true.
    pub auto_backup_on_close: bool,

    /// Delete backups older than this many days. Default: 30.
    /// User can change in Settings UI.
    pub max_age_days: u32,

    /// Delete oldest backups if total count exceeds this. Default: 50.
    /// User can change in Settings UI.
    pub max_files: u32,
}

impl Default for BackupConfig {
    fn default() -> Self {
        Self {
            auto_backup_on_close: true,
            max_age_days: 30,
            max_files: 50,
        }
    }
}

// ==============================================================================
// FILE SYSTEM PATHS
// ==============================================================================

/// Canonical file system paths for RustMixer.
/// Built once at startup from `%LOCALAPPDATA%`. Stored in a `OnceLock` or passed
/// as a shared reference.
#[derive(Debug, Clone)]
pub struct RustMixerPaths {
    /// Root: `%LOCALAPPDATA%\RustMixer\`
    pub base: std::path::PathBuf,

    /// `%LOCALAPPDATA%\RustMixer\profiles\`
    pub profiles: std::path::PathBuf,

    /// `%LOCALAPPDATA%\RustMixer\backups\sessions\`
    pub backup_sessions: std::path::PathBuf,

    /// `%LOCALAPPDATA%\RustMixer\backups\crash\`
    pub backup_crash: std::path::PathBuf,

    /// `%LOCALAPPDATA%\RustMixer\logs\`
    pub logs: std::path::PathBuf,
}

impl RustMixerPaths {
    /// Builds all paths from `LOCALAPPDATA`.
    ///
    /// # Errors
    ///
    /// Returns [`ConfigError::LocalAppDataNotSet`] if the environment variable
    /// `LOCALAPPDATA` is not set (should never happen on Windows, but must be handled).
    pub fn from_env() -> Result<Self, crate::error::ConfigError> {
        let base = std::env::var("LOCALAPPDATA")
            .map(std::path::PathBuf::from)
            .map(|p| p.join("RustMixer"))
            .map_err(|_| crate::error::ConfigError::LocalAppDataNotSet)?;
        Ok(Self::under(&base))
    }

    /// Builds all paths rooted at `base` (the `RustMixer` directory).
    ///
    /// Used by [`RustMixerPaths::from_env`] and by tests, which must not touch
    /// the real `%LOCALAPPDATA%` tree.
    #[must_use]
    pub fn under(base: &std::path::Path) -> Self {
        let base = base.to_path_buf();
        Self {
            profiles: base.join("profiles"),
            backup_sessions: base.join("backups").join("sessions"),
            backup_crash: base.join("backups").join("crash"),
            logs: base.join("logs"),
            base,
        }
    }
}
