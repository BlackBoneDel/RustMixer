//! Launcher for the crash watchdog companion binary (`rm-watchdog.exe`, §0.9).
//!
//! `rm-watchdog.exe` ships next to `rustmixer.exe` and watches the
//! `RustMixerControl` named pipe: when the pipe disappears (the mixer crashed
//! or was killed) it restores every audio session volume to `1.0` within two
//! seconds. Nothing else starts it, so the mixer spawns it right after the IPC
//! pipe server is up; the watchdog's own bounded startup wait (5 s) covers the
//! small race between the spawn and the pipe becoming reachable.
//!
//! Degradable (§4.5): a missing watchdog binary or a failed spawn is logged
//! and never stops the mixer from running.
//!
//! The child is intentionally **not** waited on: it must outlive the mixer so
//! it can notice the mixer's death. On a clean close the mixer asks the
//! watchdog to stop through the control pipe (`IpcServer::request_stop`
//! disconnects clients), and the watchdog exits on its own after the restore
//! budget; `Child` is simply dropped.

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};

/// File name of the watchdog binary shipped next to `rustmixer.exe`.
pub const WATCHDOG_EXE: &str = "rm-watchdog.exe";

/// File name of the watchdog binary on non-Windows hosts (tests, `cargo
/// check` on Linux): no extension.
pub const WATCHDOG_BIN: &str = "rm-watchdog";

/// Returns the watchdog path for `exe_dir` (the directory of `rustmixer.exe`).
///
/// On Windows the binary always carries the `.exe` extension; on other hosts
/// (unit tests / compile checks) the extension-less name is used.
#[must_use]
pub fn watchdog_path_for(exe_dir: &Path) -> PathBuf {
    if cfg!(windows) {
        exe_dir.join(WATCHDOG_EXE)
    } else {
        exe_dir.join(WATCHDOG_BIN)
    }
}

/// Returns the directory that contains the running executable, when it can be
/// determined.
#[must_use]
pub fn current_exe_dir() -> Option<PathBuf> {
    std::env::current_exe()
        .ok()
        .and_then(|path| path.parent().map(Path::to_path_buf))
}

/// Environment variable that disables the watchdog launch (`1` / `true` /
/// `yes`), mirroring `RUSTMIXER_DIAGNOSTIC_WAV` (see [`crate::cli`]).
///
/// Used by tests and by the debug builds to run the mixer without spawning a
/// companion process.
pub const DISABLE_ENV: &str = "RUSTMIXER_NO_WATCHDOG";

/// Interprets the textual value of [`DISABLE_ENV`].
#[must_use]
pub fn env_disables_watchdog(value: &str) -> bool {
    let normalised = value.trim().to_ascii_lowercase();
    normalised == "1" || normalised == "true" || normalised == "yes"
}

/// Reads [`DISABLE_ENV`] from the process environment.
#[must_use]
pub fn watchdog_launch_disabled() -> bool {
    std::env::var(DISABLE_ENV).is_ok_and(|value| env_disables_watchdog(&value))
}

/// Launches the watchdog binary that sits next to `rustmixer.exe`.
///
/// Returns `Ok(Some(child))` when the watchdog was spawned, `Ok(None)` when
/// the binary is not next to the mixer (portable/test layouts) and `Err` when
/// the spawn itself failed. The caller logs either outcome and keeps running;
/// the returned [`Child`] is owned by the caller for the process lifetime.
///
/// # Errors
///
/// Returns the [`std::io::Error`] of the failed spawn; the mixer treats it as
/// non-fatal (the watchdog only matters after a crash).
pub fn launch_watchdog_for(exe_dir: &Path) -> Result<Option<Child>, std::io::Error> {
    run_watchdog(exe_dir, watchdog_launch_disabled())
}

/// Launches the watchdog next to `exe_dir` unless `disabled` is set.
///
/// Split out from [`launch_watchdog_for`] so the decision can be tested
/// without touching the process environment (which is shared by every test in
/// the binary).
///
/// # Errors
///
/// Returns the [`std::io::Error`] of the failed spawn.
pub fn run_watchdog(exe_dir: &Path, disabled: bool) -> Result<Option<Child>, std::io::Error> {
    if disabled {
        tracing::info!("watchdog launch disabled by {DISABLE_ENV}");
        return Ok(None);
    }
    let path = watchdog_path_for(exe_dir);
    if !path.is_file() {
        tracing::debug!(path = %path.display(), "watchdog binary not found next to the mixer");
        return Ok(None);
    }
    let child = Command::new(&path)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    tracing::info!(path = %path.display(), pid = child.id(), "watchdog launched");
    Ok(Some(child))
}

/// Launches the watchdog that sits next to the current executable.
///
/// Convenience wrapper around [`launch_watchdog_for`] used by `main.rs`; never
/// fails the caller (a missing executable directory is logged and skipped).
#[must_use]
pub fn launch_watchdog() -> Option<Child> {
    let Some(dir) = current_exe_dir() else {
        tracing::warn!("cannot resolve the executable directory; watchdog not launched");
        return None;
    };
    match launch_watchdog_for(&dir) {
        Ok(child) => child,
        Err(error) => {
            tracing::warn!(%error, "failed to launch the watchdog; continuing without it");
            None
        },
    }
}

#[cfg(test)]
// Test code relaxes the production lint policy for readability (§6.2 allows
// local `#[allow]` with a justification); tests use `expect` / `unwrap`
// (§4.1 permits them under `#[cfg(test)]`).
#[allow(
    clippy::arithmetic_side_effects,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::missing_docs_in_private_items,
    clippy::unwrap_used
)]
mod tests {
    use super::{
        current_exe_dir, env_disables_watchdog, launch_watchdog_for, run_watchdog,
        watchdog_path_for, DISABLE_ENV, WATCHDOG_BIN, WATCHDOG_EXE,
    };
    use std::path::Path;

    #[test]
    fn watchdog_path_sits_next_to_the_mixer_executable() {
        let dir = Path::new("/opt/rustmixer");
        let path = watchdog_path_for(dir);
        assert_eq!(path.parent(), Some(dir));
        if cfg!(windows) {
            assert_eq!(
                path.file_name().and_then(|n| n.to_str()),
                Some(WATCHDOG_EXE)
            );
            assert_eq!(WATCHDOG_EXE, "rm-watchdog.exe");
        } else {
            assert_eq!(
                path.file_name().and_then(|n| n.to_str()),
                Some(WATCHDOG_BIN)
            );
            assert_eq!(WATCHDOG_BIN, "rm-watchdog");
        }
    }

    #[test]
    fn a_missing_watchdog_is_not_an_error() {
        let root = std::env::temp_dir().join(format!(
            "rm-ui-watchdog-missing-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos())
        ));
        std::fs::create_dir_all(&root).expect("temp dir");
        let child = launch_watchdog_for(&root).expect("missing binary is Ok(None)");
        assert!(child.is_none());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn the_disable_switch_accepts_the_documented_values() {
        assert_eq!(DISABLE_ENV, "RUSTMIXER_NO_WATCHDOG");
        for truthy in ["1", "true", "TRUE", " yes ", "Yes"] {
            assert!(
                env_disables_watchdog(truthy),
                "{truthy:?} disables the launch"
            );
        }
        for falsy in ["", "0", "false", "no", "off", "2", "y"] {
            assert!(!env_disables_watchdog(falsy), "{falsy:?} keeps the launch");
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_disabled_launch_skips_an_existing_watchdog_binary() {
        use std::os::unix::fs::PermissionsExt;

        let root = std::env::temp_dir().join(format!(
            "rm-ui-watchdog-present-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos())
        ));
        std::fs::create_dir_all(&root).expect("temp dir");
        let script = root.join(WATCHDOG_BIN);
        std::fs::write(&script, "#!/bin/sh\nexit 0\n").expect("write script");
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755))
            .expect("chmod script");

        // Disabled: the existing binary is ignored.
        let skipped = run_watchdog(&root, true).expect("disabled launch is Ok(None)");
        assert!(skipped.is_none());

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_disabled_launch_never_touches_the_filesystem() {
        let root = std::env::temp_dir().join(format!(
            "rm-ui-watchdog-disabled-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos())
        ));
        std::fs::create_dir_all(&root).expect("temp dir");
        // Even a path whose binary exists is skipped when disabled.
        let child = run_watchdog(&root, true).expect("disabled launch is Ok(None)");
        assert!(child.is_none());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn the_executable_directory_is_resolvable_in_tests() {
        let dir = current_exe_dir().expect("current exe dir");
        assert!(dir.is_dir());
    }
}
