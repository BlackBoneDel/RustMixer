//! Load, validate and save [`AppProfile`] files as TOML.
//!
//! Profiles live in `%LOCALAPPDATA%\RustMixer\profiles\<name>.toml` (§0.8) and
//! one file holds exactly one profile. Writes go through a temporary file and
//! an atomic rename so a crash can never leave a half-written profile behind.

use crate::error::ConfigError;
use crate::types::{AppProfile, RustMixerPaths};
use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
};

/// Highest `format_version` this build can load and write.
pub const CURRENT_FORMAT_VERSION: u32 = 1;

/// Maximum length of a profile name, in characters.
pub const MAX_PROFILE_NAME_LEN: usize = 64;

/// Characters that are not allowed in a profile name on Windows.
const FORBIDDEN_NAME_CHARS: [char; 9] = ['/', '\\', ':', '*', '?', '"', '<', '>', '|'];

/// Validates a profile name and returns it unchanged when it is safe to use as
/// a file name.
///
/// A valid name is 1..=[`MAX_PROFILE_NAME_LEN`] characters long, contains no
/// control characters and none of `/ \ : * ? " < > |`, and does not start or
/// end with a space or a dot.
///
/// # Errors
///
/// Returns [`ConfigError::InvalidProfileName`] when the name is rejected.
pub fn validate_profile_name(name: &str) -> Result<(), ConfigError> {
    let invalid = |reason: &str| ConfigError::InvalidProfileName {
        name: format!("{name:?} ({reason})"),
    };

    if name.is_empty() {
        return Err(invalid("empty"));
    }
    if name.chars().count() > MAX_PROFILE_NAME_LEN {
        return Err(invalid("too long"));
    }
    if name.chars().any(char::is_control) {
        return Err(invalid("contains a control character"));
    }
    if name.chars().any(|c| FORBIDDEN_NAME_CHARS.contains(&c)) {
        return Err(invalid("contains a forbidden character"));
    }
    if name.starts_with(' ') || name.starts_with('.') || name.ends_with(' ') || name.ends_with('.')
    {
        return Err(invalid("starts or ends with a space or a dot"));
    }
    Ok(())
}

/// Returns the canonical path of the profile called `name`.
///
/// Does not touch the file system: the directory may not exist yet.
///
/// # Errors
///
/// Returns [`ConfigError::InvalidProfileName`] when `name` is not a valid
/// profile name.
pub fn profile_path(paths: &RustMixerPaths, name: &str) -> Result<PathBuf, ConfigError> {
    validate_profile_name(name)?;
    Ok(paths.profiles.join(format!("{name}.toml")))
}

/// Parses a profile from TOML text that was read from `path`.
///
/// `path` is only used to fill in error messages.
///
/// # Errors
///
/// - [`ConfigError::ParseError`] when `contents` is not valid TOML for
///   [`AppProfile`].
/// - [`ConfigError::UnsupportedVersion`] when the file declares a
///   `format_version` newer than [`CURRENT_FORMAT_VERSION`].
pub fn parse_profile(path: &Path, contents: &str) -> Result<AppProfile, ConfigError> {
    let profile: AppProfile = toml::from_str(contents).map_err(|source| ConfigError::ParseError {
        path: path.display().to_string(),
        source,
    })?;

    if profile.format_version > CURRENT_FORMAT_VERSION {
        return Err(ConfigError::UnsupportedVersion {
            actual: profile.format_version,
            max: CURRENT_FORMAT_VERSION,
        });
    }

    Ok(profile)
}

/// Serializes a profile to TOML text.
///
/// # Errors
///
/// - [`ConfigError::UnsupportedVersion`] when the profile declares a
///   `format_version` newer than [`CURRENT_FORMAT_VERSION`].
/// - [`ConfigError::WriteError`] when the profile cannot be represented as
///   TOML. The `path` field is `"<memory>"` because nothing was written yet.
pub fn serialize_profile(profile: &AppProfile) -> Result<String, ConfigError> {
    if profile.format_version > CURRENT_FORMAT_VERSION {
        return Err(ConfigError::UnsupportedVersion {
            actual: profile.format_version,
            max: CURRENT_FORMAT_VERSION,
        });
    }

    toml::to_string_pretty(profile).map_err(|source| ConfigError::WriteError {
        path: "<memory>".to_owned(),
        source: std::io::Error::new(std::io::ErrorKind::InvalidData, source.to_string()),
    })
}

/// Loads the profile stored at `path`.
///
/// # Errors
///
/// - [`ConfigError::ProfileNotFound`] when the file does not exist.
/// - [`ConfigError::WriteError`] (with the underlying I/O error) when the file
///   cannot be read for any other reason.
/// - [`ConfigError::ParseError`] / [`ConfigError::UnsupportedVersion`] for
///   invalid contents.
pub fn load_profile(path: &Path) -> Result<AppProfile, ConfigError> {
    let path_str = path.display().to_string();
    let contents = match fs::read_to_string(path) {
        Ok(contents) => contents,
        Err(source) if source.kind() == std::io::ErrorKind::NotFound => {
            return Err(ConfigError::ProfileNotFound { path: path_str });
        }
        Err(source) => {
            return Err(ConfigError::WriteError {
                path: path_str,
                source,
            });
        }
    };
    parse_profile(path, &contents)
}

/// Loads the named profile, or returns [`AppProfile::default()`] when no file
/// exists for that name yet.
///
/// # Errors
///
/// - [`ConfigError::InvalidProfileName`] when `name` is invalid.
/// - [`ConfigError::ParseError`] / [`ConfigError::UnsupportedVersion`] when
///   the file exists but cannot be loaded.
pub fn load_or_default(paths: &RustMixerPaths, name: &str) -> Result<AppProfile, ConfigError> {
    let path = profile_path(paths, name)?;
    match load_profile(&path) {
        Ok(profile) => Ok(profile),
        Err(ConfigError::ProfileNotFound { .. }) => Ok(AppProfile {
            name: name.to_owned(),
            ..AppProfile::default()
        }),
        Err(other) => Err(other),
    }
}

/// Saves `profile` under its own name with an atomic write.
///
/// Creates the `profiles` directory when needed. The TOML text is written to
/// `<name>.toml.tmp` and then renamed over `<name>.toml`; the temporary file is
/// removed on failure.
///
/// # Errors
///
/// - [`ConfigError::InvalidProfileName`] when `profile.name` is invalid.
/// - [`ConfigError::DirectoryCreate`] when the `profiles` directory cannot be
///   created.
/// - [`ConfigError::WriteError`] / [`ConfigError::UnsupportedVersion`] when
///   the profile cannot be serialized or written.
pub fn save_profile(paths: &RustMixerPaths, profile: &AppProfile) -> Result<PathBuf, ConfigError> {
    save_profile_as(paths, &profile.name, profile)
}

/// Saves `profile` into the file called `name`, which may differ from
/// `profile.name`.
///
/// The persistent backup written on close uses this to store a snapshot of the
/// profile under a timestamped name without changing `profile.name` itself.
/// The write is atomic exactly like [`save_profile`].
///
/// # Errors
///
/// Same as [`save_profile`], with `name` validated instead of `profile.name`.
pub fn save_profile_as(
    paths: &RustMixerPaths,
    name: &str,
    profile: &AppProfile,
) -> Result<PathBuf, ConfigError> {
    let path = profile_path(paths, name)?;
    let text = serialize_profile(profile)?;

    fs::create_dir_all(&paths.profiles).map_err(|source| ConfigError::DirectoryCreate {
        path: paths.profiles.display().to_string(),
        source,
    })?;

    let tmp_path = path.with_extension("toml.tmp");
    let write_err = |source: std::io::Error| ConfigError::WriteError {
        path: path.display().to_string(),
        source,
    };

    let write_result = (|| -> std::io::Result<()> {
        let mut file = fs::File::create(&tmp_path)?;
        file.write_all(text.as_bytes())?;
        file.sync_all()?;
        Ok(())
    })();
    if let Err(source) = write_result {
        // Best effort: a stale temp file is harmless but undesirable.
        let _ = fs::remove_file(&tmp_path);
        return Err(write_err(source));
    }

    if let Err(source) = fs::rename(&tmp_path, &path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(write_err(source));
    }

    Ok(path)
}

/// Deletes the named profile file.
///
/// Removing a profile that does not exist is not an error.
///
/// # Errors
///
/// - [`ConfigError::InvalidProfileName`] when `name` is invalid.
/// - [`ConfigError::WriteError`] when the file exists but cannot be removed.
pub fn delete_profile(paths: &RustMixerPaths, name: &str) -> Result<(), ConfigError> {
    let path = profile_path(paths, name)?;
    match fs::remove_file(&path) {
        Ok(()) => Ok(()),
        Err(source) if source.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(source) => Err(ConfigError::WriteError {
            path: path.display().to_string(),
            source,
        }),
    }
}

/// Lists the names of the profiles stored in `paths.profiles`, sorted.
///
/// Only `*.toml` files are listed; temporary `*.toml.tmp` files are ignored.
/// A missing `profiles` directory yields an empty list.
///
/// # Errors
///
/// Returns [`ConfigError::BackupRead`] when the directory exists but cannot be
/// read.
pub fn list_profiles(paths: &RustMixerPaths) -> Result<Vec<String>, ConfigError> {
    let entries = match fs::read_dir(&paths.profiles) {
        Ok(entries) => entries,
        Err(source) if source.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(source) => {
            return Err(ConfigError::BackupRead {
                path: paths.profiles.display().to_string(),
                source,
            });
        }
    };

    let mut names = Vec::new();
    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(source) => {
                tracing::warn!(error = %source, "skipping unreadable profiles directory entry");
                continue;
            }
        };
        let path = entry.path();
        if path.extension().and_then(std::ffi::OsStr::to_str) != Some("toml") {
            continue;
        }
        if let Some(stem) = path.file_stem().and_then(std::ffi::OsStr::to_str) {
            names.push(stem.to_owned());
        }
    }
    names.sort();
    Ok(names)
}

#[cfg(test)]
// Test code relaxes the production lint policy for readability (§6.2 allows
// local `#[allow]` with a justification); tests use `expect` / `unwrap`
// (§4.1 permits them under `#[cfg(test)]`), index freely, and do arithmetic on
// known-small values.
#[allow(
    clippy::arithmetic_side_effects,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::missing_docs_in_private_items,
    clippy::panic,
    clippy::unwrap_used
)]
mod tests {
    use super::{
        delete_profile, list_profiles, load_or_default, load_profile, parse_profile, profile_path,
        save_profile, save_profile_as, serialize_profile, validate_profile_name,
        CURRENT_FORMAT_VERSION,
    };
    use crate::error::ConfigError;
    use crate::types::{
        AppProfile, BackupConfig, BusKind, ChannelProfile, DspConfig, HotkeyMap, RustMixerPaths,
        SessionGuid, UiTheme, UiViewMode,
    };
    use std::fs;
    use std::path::PathBuf;

    /// A fresh, unique scratch directory under the system temp directory.
    fn temp_root(tag: &str) -> PathBuf {
        let unique = format!(
            "rm-config-test-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos())
        );
        let root = std::env::temp_dir().join(unique);
        fs::create_dir_all(&root).expect("create temp root");
        root
    }

    /// A profile populated with one channel and non-default settings.
    fn sample_profile() -> AppProfile {
        let mut profile = AppProfile {
            name: "Streaming".to_owned(),
            master_monitor_vol: 0.75,
            master_stream_vol: 0.6,
            monitor_device_id: Some("{0.0.0.00000000}.{monitor}".to_owned()),
            stream_device_id: Some("{0.0.0.00000000}.{stream}".to_owned()),
            hotkeys: HotkeyMap {
                mute_monitor: Some("Ctrl+Shift+M".to_owned()),
                mute_stream: None,
                toggle_mini_mode: Some("Ctrl+Shift+Space".to_owned()),
                volume_up_monitor: Some("Ctrl+Alt+Up".to_owned()),
                volume_down_monitor: Some("Ctrl+Alt+Down".to_owned()),
            },
            ui_theme: UiTheme::Custom {
                palette_toml_path: "palettes/ocean.toml".to_owned(),
            },
            ui_language: "en".to_owned(),
            ui_view_mode: UiViewMode::Compact,
            backup: BackupConfig {
                auto_backup_on_close: false,
                max_age_days: 12,
                max_files: 7,
            },
            ..AppProfile::default()
        };
        let guid = SessionGuid("spotify.exe|1234|{guid}".to_owned());
        let mut channel = ChannelProfile::for_session(guid.clone());
        channel.custom_name = Some("Music".to_owned());
        channel.fader_volume = 0.42;
        channel.muted = true;
        channel.bus = BusKind::Stream;
        channel.order = 3;
        channel.visible = false;
        channel.dsp = DspConfig {
            gain_db: 3.5,
            limiter_enabled: true,
            ducking_target: true,
            ..DspConfig::default()
        };
        profile.channels.insert(guid.0.clone(), channel);
        profile
    }

    #[test]
    fn default_profile_matches_canonical_values() {
        let profile = AppProfile::default();
        assert_eq!(profile.name, "Default");
        assert_eq!(profile.format_version, CURRENT_FORMAT_VERSION);
        assert_eq!(profile.ui_language, "en");
        assert_eq!(profile.ui_theme, UiTheme::Dark);
        assert_eq!(profile.ui_view_mode, UiViewMode::FullColumn);
        assert_eq!(profile.master_monitor_vol, 1.0);
        assert_eq!(profile.master_stream_vol, 1.0);
        assert!(profile.channels.is_empty());
        assert_eq!(profile.backup.max_age_days, 30);
        assert_eq!(profile.backup.max_files, 50);
        assert!(profile.backup.auto_backup_on_close);
    }

    #[test]
    fn toml_round_trip_preserves_every_field() {
        let original = sample_profile();
        let text = serialize_profile(&original).expect("serialize");
        let parsed =
            parse_profile(&PathBuf::from("memory.toml"), &text).expect("parse serialized profile");

        assert_eq!(parsed.name, original.name);
        assert_eq!(parsed.format_version, original.format_version);
        assert_eq!(parsed.master_monitor_vol, original.master_monitor_vol);
        assert_eq!(parsed.master_stream_vol, original.master_stream_vol);
        assert_eq!(parsed.monitor_device_id, original.monitor_device_id);
        assert_eq!(parsed.stream_device_id, original.stream_device_id);
        assert_eq!(parsed.hotkeys.mute_monitor.as_deref(), Some("Ctrl+Shift+M"));
        assert_eq!(parsed.hotkeys.toggle_mini_mode.as_deref(), Some("Ctrl+Shift+Space"));
        assert_eq!(parsed.ui_theme, original.ui_theme);
        assert_eq!(parsed.ui_language, "en");
        assert_eq!(parsed.ui_view_mode, UiViewMode::Compact);
        assert!(!parsed.backup.auto_backup_on_close);
        assert_eq!(parsed.backup.max_age_days, 12);
        assert_eq!(parsed.backup.max_files, 7);
        assert_eq!(parsed.channels.len(), 1);

        let channel = parsed.channels.values().next().expect("one channel");
        assert_eq!(channel.session_guid.0, "spotify.exe|1234|{guid}");
        assert_eq!(channel.custom_name.as_deref(), Some("Music"));
        assert_eq!(channel.fader_volume, 0.42);
        assert!(channel.muted);
        assert_eq!(channel.bus, BusKind::Stream);
        assert_eq!(channel.order, 3);
        assert!(!channel.visible);
        assert_eq!(channel.dsp.gain_db, 3.5);
        assert!(channel.dsp.limiter_enabled);
        assert!(channel.dsp.ducking_target);
        assert_eq!(channel.dsp.ducking_reduction_db, -12.0);
        assert_eq!(channel.dsp.comp_threshold_db, -18.0);
        // §11.5 errata: the reduction must stay negative when serialized.
        assert!(text.contains("ducking_reduction_db = -12.0"));
    }

    #[test]
    fn json_round_trip_matches_toml_round_trip() {
        let original = sample_profile();
        let json = serde_json::to_string(&original).expect("serialize json");
        let from_json: AppProfile = serde_json::from_str(&json).expect("parse json");
        let from_toml = parse_profile(&PathBuf::from("memory.toml"), &serialize_profile(&original).expect("serialize"))
            .expect("parse toml");
        assert_eq!(
            serde_json::to_string(&from_json).expect("serialize json"),
            serde_json::to_string(&from_toml).expect("serialize json")
        );
    }

    #[test]
    fn minimal_toml_uses_serde_defaults_only_where_present() {
        // `AppProfile` has no serde defaults: every field is required. A missing
        // field must be reported as a parse error, never silently defaulted.
        // (Only this test needs to unwrap; it is isolated from the others.)
        let result = parse_profile(&PathBuf::from("broken.toml"), "name = \"Default\"\n");
        assert!(matches!(result, Err(ConfigError::ParseError { .. })));
    }

    #[test]
    fn future_format_version_is_rejected() {
        let mut profile = sample_profile();
        profile.format_version = CURRENT_FORMAT_VERSION + 1;
        let text = toml::to_string_pretty(&profile).expect("serialize raw");
        assert!(matches!(
            parse_profile(&PathBuf::from("future.toml"), &text),
            Err(ConfigError::UnsupportedVersion { actual: 2, max: 1 })
        ));
        assert!(matches!(
            serialize_profile(&profile),
            Err(ConfigError::UnsupportedVersion { actual: 2, max: 1 })
        ));
    }

    #[test]
    fn profile_name_validation_accepts_reasonable_names() {
        for name in ["Default", "Streaming", "Gaming 2", "My-Profile_1", "Música"] {
            assert!(validate_profile_name(name).is_ok(), "{name} should be valid");
        }
    }

    #[test]
    fn profile_name_limit_is_64_characters() {
        assert_eq!(super::MAX_PROFILE_NAME_LEN, 64);
        let at_limit = "a".repeat(super::MAX_PROFILE_NAME_LEN);
        assert!(validate_profile_name(&at_limit).is_ok());
        let over_limit = "a".repeat(super::MAX_PROFILE_NAME_LEN + 1);
        assert!(matches!(
            validate_profile_name(&over_limit),
            Err(ConfigError::InvalidProfileName { .. })
        ));
    }

    #[test]
    fn profile_name_validation_rejects_unsafe_names() {
        let too_long = "a".repeat(super::MAX_PROFILE_NAME_LEN + 1);
        for name in [
            "",
            " ",
            ".",
            "..",
            " leading",
            "trailing ",
            "trailing.",
            "a/b",
            "a\\b",
            "C:name",
            "a*b",
            "a?b",
            "a\"b",
            "a<b",
            "a>b",
            "a|b",
            "line\nbreak",
            too_long.as_str(),
        ] {
            assert!(
                matches!(validate_profile_name(name), Err(ConfigError::InvalidProfileName { .. })),
                "{name:?} should be rejected"
            );
        }
    }

    #[test]
    fn profile_path_rejects_invalid_names() {
        let root = temp_root("bad-path");
        let paths = RustMixerPaths::under(&root);
        for name in ["", "..", "a/b", "a\\b", "C:name"] {
            assert!(
                matches!(profile_path(&paths, name), Err(ConfigError::InvalidProfileName { .. })),
                "{name:?} must not produce a path"
            );
        }
        let ok = profile_path(&paths, "Streaming").expect("valid name");
        assert_eq!(ok, paths.profiles.join("Streaming.toml"));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn serialize_profile_rejects_a_future_format_version() {
        let mut profile = AppProfile::default();
        profile.format_version = CURRENT_FORMAT_VERSION + 1;
        assert!(matches!(
            serialize_profile(&profile),
            Err(ConfigError::UnsupportedVersion { .. })
        ));
    }

    #[test]
    fn parse_profile_rejects_a_future_format_version() {
        let path = PathBuf::from("future.toml");
        let base = serialize_profile(&AppProfile::default()).expect("serialize default");
        for version in [CURRENT_FORMAT_VERSION + 1, u32::MAX] {
            let text = base.replace(
                &format!("format_version = {CURRENT_FORMAT_VERSION}"),
                &format!("format_version = {version}"),
            );
            assert_ne!(text, base, "the default profile must state its format version");
            assert!(
                matches!(
                    parse_profile(&path, &text),
                    Err(ConfigError::UnsupportedVersion { .. })
                ),
                "format_version {version} must be rejected"
            );
        }
    }

    #[test]
    fn save_then_load_round_trips_through_disk() {
        let root = temp_root("roundtrip");
        let paths = RustMixerPaths::under(&root);
        let profile = sample_profile();

        let saved = save_profile(&paths, &profile).expect("save");
        assert_eq!(saved, paths.profiles.join("Streaming.toml"));
        assert!(saved.exists());
        // The atomic-write temp file must not be left behind.
        assert!(!paths.profiles.join("Streaming.toml.tmp").exists());

        let loaded = load_profile(&saved).expect("load");
        assert_eq!(loaded.name, profile.name);
        assert_eq!(loaded.channels.len(), 1);
        assert_eq!(loaded.ui_view_mode, UiViewMode::Compact);

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn save_overwrites_existing_profile_atomically() {
        let root = temp_root("overwrite");
        let paths = RustMixerPaths::under(&root);
        let mut profile = sample_profile();
        save_profile(&paths, &profile).expect("first save");

        profile.master_monitor_vol = 0.25;
        save_profile(&paths, &profile).expect("second save");

        let loaded = load_profile(&paths.profiles.join("Streaming.toml")).expect("load");
        assert_eq!(loaded.master_monitor_vol, 0.25);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn save_profile_as_uses_the_explicit_file_name() {
        let root = temp_root("save-as");
        let paths = RustMixerPaths::under(&root);
        let profile = sample_profile();
        let saved = save_profile_as(&paths, "Streaming.backup-1", &profile).expect("save as");
        assert_eq!(saved, paths.profiles.join("Streaming.backup-1.toml"));
        let loaded = load_profile(&saved).expect("load");
        // The profile keeps its logical name; only the file name changed.
        assert_eq!(loaded.name, "Streaming");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn load_missing_profile_reports_not_found() {
        let root = temp_root("missing");
        let paths = RustMixerPaths::under(&root);
        let result = load_profile(&paths.profiles.join("Nope.toml"));
        assert!(matches!(result, Err(ConfigError::ProfileNotFound { .. })));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn load_or_default_creates_default_when_absent() {
        let root = temp_root("default");
        let paths = RustMixerPaths::under(&root);
        let profile = load_or_default(&paths, "Gaming").expect("default");
        assert_eq!(profile.name, "Gaming");
        assert_eq!(profile.format_version, CURRENT_FORMAT_VERSION);
        assert_eq!(profile.ui_language, "en");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn load_or_default_propagates_corrupt_files() {
        let root = temp_root("corrupt");
        let paths = RustMixerPaths::under(&root);
        fs::create_dir_all(&paths.profiles).expect("mkdir");
        fs::write(paths.profiles.join("Broken.toml"), "this is not toml ====").expect("write");
        let result = load_or_default(&paths, "Broken");
        assert!(matches!(result, Err(ConfigError::ParseError { .. })));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn list_profiles_is_sorted_and_ignores_temp_files() {
        let root = temp_root("list");
        let paths = RustMixerPaths::under(&root);
        for name in ["Zeta", "Alpha", "Mid"] {
            let profile = AppProfile {
                name: name.to_owned(),
                ..AppProfile::default()
            };
            save_profile(&paths, &profile).expect("save");
        }
        fs::write(paths.profiles.join("Stale.toml.tmp"), "partial").expect("write tmp");
        fs::write(paths.profiles.join("notes.txt"), "ignore me").expect("write txt");

        let names = list_profiles(&paths).expect("list");
        assert_eq!(names, vec!["Alpha", "Mid", "Zeta"]);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn list_profiles_on_missing_directory_is_empty() {
        let root = temp_root("list-missing");
        let paths = RustMixerPaths::under(&root);
        assert!(list_profiles(&paths).expect("list").is_empty());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn delete_profile_removes_file_and_tolerates_absence() {
        let root = temp_root("delete");
        let paths = RustMixerPaths::under(&root);
        save_profile(&paths, &sample_profile()).expect("save");
        let path = profile_path(&paths, "Streaming").expect("path");
        assert!(path.exists());

        delete_profile(&paths, "Streaming").expect("delete");
        assert!(!path.exists());
        // Deleting twice and deleting an unknown name are both no-ops.
        delete_profile(&paths, "Streaming").expect("delete again");
        delete_profile(&paths, "NeverExisted").expect("delete unknown");

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn saving_a_profile_with_an_invalid_name_fails() {
        let root = temp_root("invalid-name");
        let paths = RustMixerPaths::under(&root);
        let profile = AppProfile {
            name: "bad/name".to_owned(),
            ..AppProfile::default()
        };
        assert!(matches!(
            save_profile(&paths, &profile),
            Err(ConfigError::InvalidProfileName { .. })
        ));
        let _ = fs::remove_dir_all(&root);
    }
}
