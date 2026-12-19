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
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CliOptions {
    /// `true` when `--minimized` was passed: start without showing the window.
    pub minimized: bool,
    /// Maintenance action for the §0.11 startup entry: `Some(true)` registers
    /// the current executable, `Some(false)` removes the registration.
    pub autostart: Option<bool>,
}

/// Flag that starts the window hidden (written by the §0.11 startup entry).
pub const MINIMIZED_ARG: &str = rm_audio::MINIMIZED_FLAG;

/// Flag that registers the current executable under the §0.11 Run key.
pub const ENABLE_AUTOSTART_ARG: &str = "--enable-autostart";

/// Flag that removes the §0.11 Run key value.
pub const DISABLE_AUTOSTART_ARG: &str = "--disable-autostart";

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
        match arg.as_ref() {
            MINIMIZED_ARG | "-m" => options.minimized = true,
            ENABLE_AUTOSTART_ARG => options.autostart = Some(true),
            DISABLE_AUTOSTART_ARG => options.autostart = Some(false),
            other => tracing::warn!(argument = other, "ignoring unknown command-line argument"),
        }
    }
    options
}

/// Parses `std::env::args().skip(1)`.
#[must_use]
pub fn parse_env_args() -> CliOptions {
    parse_args(std::env::args().skip(1))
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
        }
        Some(false) => {
            rm_audio::disable_autostart()?;
            tracing::info!("removed the Windows startup entry");
            Ok(true)
        }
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
        apply_autostart_action, parse_args, CliOptions, DISABLE_AUTOSTART_ARG,
        ENABLE_AUTOSTART_ARG, MINIMIZED_ARG,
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
    fn autostart_action_runs_only_when_requested_and_registers_the_exe_path() {
        assert!(!apply_autostart_action(None, r"C:\RustMixer\rustmixer.exe").expect("none"));
        assert!(
            apply_autostart_action(Some(true), r"C:\RustMixer\rustmixer.exe").expect("enable")
        );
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
            }
        );
    }

    #[test]
    fn unknown_and_malformed_arguments_are_ignored() {
        assert_eq!(
            parse_args(["--minimized=1", "--unknown", "value"]),
            CliOptions {
                minimized: false,
                autostart: None,
            }
        );
        // A valid flag still wins when it appears next to unknown ones.
        assert!(parse_args(["--unknown", "--minimized"]).minimized);
        assert_eq!(
            parse_args(std::iter::empty::<String>()),
            CliOptions {
                minimized: false,
                autostart: None,
            }
        );
    }
}
