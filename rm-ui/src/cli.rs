//! Command-line options of `rustmixer.exe` (§0.11).
//!
//! §0.11 registers the executable under
//! `HKCU\Software\Microsoft\Windows\CurrentVersion\Run` as
//! `"C:\...\rustmixer.exe" --minimized`, so `--minimized` must keep the main
//! window hidden at startup and let the tray icon own the event loop.
//!
//! Unknown arguments are ignored with a warning instead of aborting: a stale
//! shortcut or an installer-written flag must never prevent the mixer from
//! starting (§4.5 degradable behavior).

/// Parsed command-line options.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CliOptions {
    /// `true` when `--minimized` was passed: start without showing the window.
    pub minimized: bool,
    /// Maintenance action for the §0.11 startup entry: `Some(true)` registers
    /// the current executable, `Some(false)` removes the registration.
    pub autostart: Option<bool>,
    /// `true` when the portable distribution is in use (§0.7): the Stream Bus
    /// is disabled because the portable `.zip` ships no virtual audio device.
    pub portable: bool,
    /// Beta Test report mode: `Some(None)` writes the default report under
    /// `<logs>/`, `Some(Some(path))` writes to `path`, `None` is normal startup.
    pub beta_report: Option<Option<String>>,
}

/// Flag that starts the window hidden (written by the §0.11 startup entry).
pub const MINIMIZED_ARG: &str = rm_audio::MINIMIZED_FLAG;

/// Flag that registers the current executable under the §0.11 Run key.
pub const ENABLE_AUTOSTART_ARG: &str = "--enable-autostart";

/// Flag that removes the §0.11 Run key value.
pub const DISABLE_AUTOSTART_ARG: &str = "--disable-autostart";

/// Flag that runs in portable mode (§0.7 `.zip` distribution): the Stream Bus
/// is disabled ("Stream Bus desactivado en portable mode").
pub const PORTABLE_ARG: &str = "--portable";

/// Flag that writes the Beta Test report and exits before creating any
/// window or audio thread. Accepts an optional `=PATH` destination.
pub const BETA_REPORT_ARG: &str = "--beta-report";

/// Environment variable that enables the Beta Test report with an explicit
/// destination path (or `1`/`true`/`yes` for the default logs location).
pub const BETA_REPORT_ENV: &str = "RUSTMIXER_BETA_REPORT";

/// Environment variable that turns on portable mode without a flag.
///
/// The portable launcher writes `RUSTMIXER_PORTABLE=1` so a double-clicked
/// `rustmixer.exe` behaves the same as `rustmixer.exe --portable`.
pub const PORTABLE_ENV: &str = "RUSTMIXER_PORTABLE";

/// Interprets the textual value of [`PORTABLE_ENV`].
#[must_use]
pub fn env_enables_portable(value: &str) -> bool {
    let normalised = value.trim().to_ascii_lowercase();
    normalised == "1" || normalised == "true" || normalised == "yes"
}

/// Applies `portable` to the Stream Bus availability (§0.7).
///
/// The Stream Bus needs the `RustMixer Stream` virtual device that only the
/// `.msi` installs, so portable mode always reports it as disabled.
#[must_use]
pub fn stream_bus_available(process_loopback: bool, portable: bool) -> bool {
    process_loopback && !portable
}

/// Parses the arguments that follow the executable name.
///
/// Recognized: `--minimized` (also `-m`). Everything else is logged and
/// ignored. Matching is exact: `--minimized=1` is not a valid flag.
#[must_use]
pub fn parse_args<I, S>(args: I) -> CliOptions
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let mut options = CliOptions::default();
    for arg in args {
        let value = arg.as_ref();
        if value == BETA_REPORT_ARG {
            options.beta_report = Some(None);
            continue;
        }
        if let Some(path) = value.strip_prefix("--beta-report=") {
            if !path.is_empty() {
                options.beta_report = Some(Some(path.to_owned()));
            }
            continue;
        }
        match value {
            MINIMIZED_ARG | "-m" => options.minimized = true,
            ENABLE_AUTOSTART_ARG => options.autostart = Some(true),
            DISABLE_AUTOSTART_ARG => options.autostart = Some(false),
            PORTABLE_ARG => options.portable = true,
            other => tracing::warn!(argument = other, "ignoring unknown command-line argument"),
        }
    }
    options
}

/// Parses `args` and folds the portable environment variable into the result.
///
/// `env` is the lookup used for [`PORTABLE_ENV`]; split out from
/// [`parse_env_args`] so the environment merge can be tested without touching
/// the process environment (shared by every test in the binary).
#[must_use]
pub fn parse_args_with_env<I, S>(args: I, env: impl Fn(&str) -> Option<String>) -> CliOptions
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let mut options = parse_args(args);
    if env(PORTABLE_ENV).is_some_and(|value| env_enables_portable(&value)) {
        options.portable = true;
    }
    if options.beta_report.is_none() {
        if let Some(value) = env(BETA_REPORT_ENV) {
            let trimmed = value.trim();
            if env_enables_portable(trimmed) {
                options.beta_report = Some(None);
            } else if !trimmed.is_empty() {
                options.beta_report = Some(Some(trimmed.to_owned()));
            }
        }
    }
    options
}

/// Parses `std::env::args().skip(1)` and folds in [`PORTABLE_ENV`].
#[must_use]
pub fn parse_env_args() -> CliOptions {
    parse_args_with_env(std::env::args().skip(1), |key| std::env::var(key).ok())
}

/// Environment variable that turns on diagnostic WAV recording (§3.1
/// `AudioEngineConfig::diagnostic_wav`) when set to `1`/`true`.
pub const DIAGNOSTIC_WAV_ENV: &str = "RUSTMIXER_DIAGNOSTIC_WAV";

/// Environment variable that overrides the recording directory
/// (`AudioEngineConfig::diagnostic_path`).
pub const DIAGNOSTIC_PATH_ENV: &str = "RUSTMIXER_DIAGNOSTIC_PATH";

/// Builds the [`rm_audio::types::AudioEngineConfig`] for this process.
///
/// Defaults are the canonical format; diagnostic WAV recording is off unless
/// `RUSTMIXER_DIAGNOSTIC_WAV` asks for it, in which case files go to
/// `RUSTMIXER_DIAGNOSTIC_PATH` or `<logs>/diagnostics`. Recording still
/// requires the `diagnostics` feature in `rm-audio` (without it the engine logs
/// a warning and runs unrecorded).
#[must_use]
pub fn engine_config(
    paths: &rm_config::types::RustMixerPaths,
    env: impl Fn(&str) -> Option<String>,
) -> rm_audio::types::AudioEngineConfig {
    let mut config = rm_audio::types::AudioEngineConfig::default();
    let requested = env(DIAGNOSTIC_WAV_ENV).is_some_and(|value| {
        let value = value.trim().to_ascii_lowercase();
        value == "1" || value == "true" || value == "yes"
    });
    if requested {
        let directory = env(DIAGNOSTIC_PATH_ENV)
            .filter(|path| !path.trim().is_empty())
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|| paths.logs.join("diagnostics"));
        config.diagnostic_wav = true;
        config.diagnostic_path = Some(directory);
    }
    config
}

/// Applies the `--enable-autostart` / `--disable-autostart` maintenance
/// action for `exe_path`.
///
/// Returns `Ok(true)` when an action ran, in which case the caller exits
/// without opening the window: the flags are an installer/scripts entry point
/// for §0.11, not a way to run the mixer.
///
/// # Errors
///
/// Returns the [`rm_audio::AudioError`] raised when the `Run` registry value
/// cannot be written or deleted.
pub fn apply_autostart_action(
    action: Option<bool>,
    exe_path: &str,
) -> Result<bool, rm_audio::AudioError> {
    match action {
        None => Ok(false),
        Some(true) => {
            rm_audio::enable_autostart(exe_path)?;
            tracing::info!(%exe_path, "registered the Windows startup entry");
            Ok(true)
        },
        Some(false) => {
            rm_audio::disable_autostart()?;
            tracing::info!("removed the Windows startup entry");
            Ok(true)
        },
    }
}

#[cfg(test)]
// Test code relaxes the production lint policy for readability (§6.2 allows
// local `#[allow]` with a justification).
#[allow(
    clippy::expect_used,
    clippy::missing_docs_in_private_items,
    clippy::unwrap_used
)]
mod tests {
    use super::{
        apply_autostart_action, parse_args, parse_args_with_env, CliOptions, BETA_REPORT_ENV,
        DISABLE_AUTOSTART_ARG, ENABLE_AUTOSTART_ARG, MINIMIZED_ARG,
    };

    #[test]
    fn the_minimized_flag_from_the_startup_entry_is_recognized() {
        assert_eq!(MINIMIZED_ARG, "--minimized");
        assert!(parse_args(["--minimized"]).minimized);
        assert!(parse_args(["-m"]).minimized);
    }

    #[test]
    fn autostart_maintenance_flags_set_the_action() {
        assert_eq!(ENABLE_AUTOSTART_ARG, "--enable-autostart");
        assert_eq!(DISABLE_AUTOSTART_ARG, "--disable-autostart");
        assert_eq!(parse_args(["--enable-autostart"]).autostart, Some(true));
        assert_eq!(parse_args(["--disable-autostart"]).autostart, Some(false));
        // The last flag wins when both are given.
        assert_eq!(
            parse_args(["--enable-autostart", "--disable-autostart"]).autostart,
            Some(false)
        );
    }

    #[test]
    fn engine_config_enables_diagnostic_recording_only_when_asked() {
        use super::{engine_config, DIAGNOSTIC_PATH_ENV, DIAGNOSTIC_WAV_ENV};
        use rm_config::types::RustMixerPaths;
        use std::collections::HashMap;

        let root = std::env::temp_dir().join(format!(
            "rm-ui-cli-diag-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos())
        ));
        let paths = RustMixerPaths::under(&root);

        // No env: defaults, recording off.
        let defaults = engine_config(&paths, |_| None);
        assert!(!defaults.diagnostic_wav);
        assert!(defaults.diagnostic_path.is_none());
        assert_eq!(defaults.buffer_frames, 480);
        assert_eq!(defaults.sample_rate, 48_000);
        assert_eq!(defaults.channels, 2);

        // Truthy values enable recording under <logs>/diagnostics.
        for value in ["1", "true", "TRUE", " yes "] {
            let env = HashMap::from([(DIAGNOSTIC_WAV_ENV, value)]);
            let config = engine_config(&paths, |key| env.get(key).map(|v| (*v).to_owned()));
            assert!(
                config.diagnostic_wav,
                "value {value:?} should enable recording"
            );
            assert_eq!(config.diagnostic_path, Some(paths.logs.join("diagnostics")));
        }

        // Falsy values keep recording off.
        for value in ["0", "false", "", "no"] {
            let env = HashMap::from([(DIAGNOSTIC_WAV_ENV, value)]);
            let config = engine_config(&paths, |key| env.get(key).map(|v| (*v).to_owned()));
            assert!(
                !config.diagnostic_wav,
                "value {value:?} must not enable recording"
            );
            assert!(config.diagnostic_path.is_none());
        }

        // An explicit path overrides the default directory.
        let env = HashMap::from([(DIAGNOSTIC_WAV_ENV, "1"), (DIAGNOSTIC_PATH_ENV, r"C:\diag")]);
        let config = engine_config(&paths, |key| env.get(key).map(|v| (*v).to_owned()));
        assert_eq!(
            config.diagnostic_path,
            Some(std::path::PathBuf::from(r"C:\diag"))
        );
        // A blank path falls back to <logs>/diagnostics.
        let env = HashMap::from([(DIAGNOSTIC_WAV_ENV, "1"), (DIAGNOSTIC_PATH_ENV, "  ")]);
        let config = engine_config(&paths, |key| env.get(key).map(|v| (*v).to_owned()));
        assert_eq!(config.diagnostic_path, Some(paths.logs.join("diagnostics")));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn autostart_action_runs_only_when_requested_and_registers_the_exe_path() {
        assert!(!apply_autostart_action(None, r"C:\RustMixer\rustmixer.exe").expect("none"));
        assert!(apply_autostart_action(Some(true), r"C:\RustMixer\rustmixer.exe").expect("enable"));
        if cfg!(windows) {
            assert_eq!(
                rm_audio::read_autostart_command().expect("read").as_deref(),
                Some(r#""C:\RustMixer\rustmixer.exe" --minimized"#)
            );
        }
        assert!(apply_autostart_action(Some(false), "").expect("disable"));
        if cfg!(windows) {
            assert!(rm_audio::read_autostart_command().expect("read").is_none());
        }
    }

    #[test]
    fn no_arguments_means_a_normal_visible_start() {
        let empty: [&str; 0] = [];
        assert_eq!(
            parse_args(empty),
            CliOptions {
                minimized: false,
                autostart: None,
                portable: false,
                beta_report: None,
            }
        );
    }

    #[test]
    fn the_portable_flag_and_env_disable_the_stream_bus() {
        use super::{
            env_enables_portable, parse_args_with_env, stream_bus_available, PORTABLE_ARG,
            PORTABLE_ENV,
        };
        assert_eq!(PORTABLE_ARG, "--portable");
        assert_eq!(PORTABLE_ENV, "RUSTMIXER_PORTABLE");
        assert!(parse_args(["--portable"]).portable);
        assert!(!parse_args(std::iter::empty::<String>()).portable);
        // The flag parses alongside the other flags.
        let both = parse_args(["--portable", "--minimized", "--enable-autostart"]);
        assert!(both.portable && both.minimized && both.autostart == Some(true));
        for truthy in ["1", "true", "TRUE", " yes "] {
            assert!(env_enables_portable(truthy), "{truthy:?}");
        }
        for falsy in ["", "0", "false", "no", "off"] {
            assert!(!env_enables_portable(falsy), "{falsy:?}");
        }
        // The environment merge mirrors the flag.
        let portable_env = |key: &str| (key == PORTABLE_ENV).then(|| "1".to_owned());
        assert!(parse_args_with_env(std::iter::empty::<String>(), portable_env).portable);
        assert!(!parse_args_with_env(std::iter::empty::<String>(), |_| None).portable);
        assert!(
            !parse_args_with_env(std::iter::empty::<String>(), |key| {
                (key == PORTABLE_ENV).then(|| "0".to_owned())
            })
            .portable
        );
        // §0.7: portable mode always disables the Stream Bus.
        assert!(stream_bus_available(true, false));
        assert!(!stream_bus_available(true, true));
        assert!(!stream_bus_available(false, false));
        assert!(!stream_bus_available(false, true));
    }

    #[test]
    fn unknown_and_malformed_arguments_are_ignored() {
        assert_eq!(
            parse_args(["--minimized=1", "--unknown", "value"]),
            CliOptions {
                minimized: false,
                autostart: None,
                portable: false,
                beta_report: None,
            }
        );
        // A valid flag still wins when it appears next to unknown ones.
        assert!(parse_args(["--unknown", "--minimized"]).minimized);
        assert_eq!(
            parse_args(std::iter::empty::<String>()),
            CliOptions {
                minimized: false,
                autostart: None,
                portable: false,
                beta_report: None,
            }
        );
    }

    #[test]
    fn beta_report_flag_accepts_an_optional_path() {
        assert_eq!(parse_args(["--beta-report"]).beta_report, Some(None));
        assert_eq!(
            parse_args(["--beta-report=C:/tmp/beta.md"]).beta_report,
            Some(Some("C:/tmp/beta.md".to_owned()))
        );
        // An empty destination falls back to the default logs location.
        assert_eq!(parse_args(["--beta-report="]).beta_report, None);
    }

    #[test]
    fn beta_report_env_var_enables_the_report() {
        let flag_only = parse_args_with_env(std::iter::empty::<String>(), |key| {
            (key == BETA_REPORT_ENV).then(|| "1".to_owned())
        });
        assert_eq!(flag_only.beta_report, Some(None));
        let with_path = parse_args_with_env(std::iter::empty::<String>(), |key| {
            (key == BETA_REPORT_ENV).then(|| "C:/tmp/beta.md".to_owned())
        });
        assert_eq!(
            with_path.beta_report,
            Some(Some("C:/tmp/beta.md".to_owned()))
        );
        // The explicit flag wins over the environment.
        let flag_wins = parse_args_with_env(["--beta-report"], |key| {
            (key == BETA_REPORT_ENV).then(|| "C:/tmp/other.md".to_owned())
        });
        assert_eq!(flag_wins.beta_report, Some(None));
    }
}
