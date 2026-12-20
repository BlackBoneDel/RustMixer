//! Coordination with `rm-watchdog` (§0.9).
//!
//! The watchdog companion binary restores every audio session's volume to `1.0`
//! within two seconds when `rustmixer.exe` dies unexpectedly. This module owns
//! the engine-side record that lets the next start tell a crash apart from a
//! clean close: a marker file written while the mixer is running and removed
//! on a clean shutdown.
//!
//! * Marker present at startup → the previous run did not shut down cleanly →
//!   the caller emits [`crate::types::SessionEvent::CrashRecovered`] so the UI
//!   can show the §0.9 notice, and the marker is rewritten for this run.
//! * Marker removed on a clean close → the next start is silent.
//!
//! The marker is a tiny text file under `%LOCALAPPDATA%\RustMixer\logs\`, so
//! the module has no dependency on `rm-config` (the engine only needs a path).

use std::path::{Path, PathBuf};
use std::sync::Mutex;

/// Name of the run marker file, relative to the logs directory.
pub const RUN_MARKER_FILE: &str = "runtime.marker";

/// Contents written into the run marker (process id of the running mixer).
#[must_use]
pub fn marker_contents(pid: u32) -> String {
    format!("pid={pid}\n")
}

/// Returns the marker path inside `logs_dir`.
#[must_use]
pub fn marker_path(logs_dir: &Path) -> PathBuf {
    logs_dir.join(RUN_MARKER_FILE)
}

/// Tracks whether the current run wrote a crash-recovery marker.
#[derive(Debug, Default)]
pub struct WatchdogState {
    /// Marker path for the current run, when a logs directory was provided.
    marker: Mutex<Option<PathBuf>>,
    /// Whether this run recovered from a previous crash.
    recovered: Mutex<bool>,
}

impl WatchdogState {
    /// Creates the state and evaluates the marker in `logs_dir`.
    ///
    /// Returns the state together with `true` when a marker from a previous
    /// run was found (meaning the previous run crashed). The marker is
    /// rewritten for the current process so the next start behaves the same
    /// way if this run also dies.
    #[must_use]
    pub fn begin(logs_dir: &Path, pid: u32) -> (Self, bool) {
        let path = marker_path(logs_dir);
        let recovered = path.exists();
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let _ = std::fs::write(&path, marker_contents(pid));
        (
            Self {
                marker: Mutex::new(Some(path)),
                recovered: Mutex::new(recovered),
            },
            recovered,
        )
    }

    /// Creates an inert state with no marker file (used when no logs
    /// directory is available, e.g. `%LOCALAPPDATA%` unset).
    #[must_use]
    pub fn disabled() -> Self {
        Self::default()
    }

    /// Returns `true` when this run recovered from a previous crash.
    #[must_use]
    pub fn recovered_from_crash(&self) -> bool {
        self.recovered.lock().map(|flag| *flag).unwrap_or(false)
    }

    /// Removes the run marker on a clean shutdown.
    ///
    /// After this call the next start sees no marker and does not report a
    /// crash recovery.
    pub fn finish_clean(&self) {
        if let Ok(marker) = self.marker.lock() {
            if let Some(path) = marker.as_ref() {
                let _ = std::fs::remove_file(path);
            }
        }
    }

    /// Returns the marker path, when the state owns one.
    #[must_use]
    pub fn marker(&self) -> Option<PathBuf> {
        self.marker.lock().ok().and_then(|marker| marker.clone())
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
    use super::{marker_contents, marker_path, WatchdogState, RUN_MARKER_FILE};

    fn temp_logs(tag: &str) -> std::path::PathBuf {
        let unique = format!(
            "rm-watchdog-test-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos())
        );
        let dir = std::env::temp_dir().join(unique);
        std::fs::create_dir_all(&dir).expect("create temp logs dir");
        dir
    }

    #[test]
    fn marker_path_uses_the_logs_directory() {
        let dir = temp_logs("path");
        let path = marker_path(&dir);
        assert!(path.ends_with(RUN_MARKER_FILE));
        assert_eq!(path.parent(), Some(dir.as_path()));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn marker_contents_carry_the_pid() {
        assert_eq!(marker_contents(4242), "pid=4242\n");
    }

    #[test]
    fn first_run_is_not_a_crash_and_clean_close_removes_the_marker() {
        let dir = temp_logs("first");
        let (state, recovered) = WatchdogState::begin(&dir, 111);
        assert!(!recovered);
        assert!(!state.recovered_from_crash());
        assert!(marker_path(&dir).exists());
        assert_eq!(state.marker(), Some(marker_path(&dir)));

        state.finish_clean();
        assert!(!marker_path(&dir).exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn leftover_marker_means_the_previous_run_crashed() {
        let dir = temp_logs("crash");
        // Simulate a crash: begin and never call finish_clean.
        let (crashed, recovered) = WatchdogState::begin(&dir, 222);
        assert!(!recovered);
        drop(crashed);
        assert!(marker_path(&dir).exists());

        let (state, recovered) = WatchdogState::begin(&dir, 333);
        assert!(recovered);
        assert!(state.recovered_from_crash());
        // The marker is rewritten with the new pid for this run.
        let contents = std::fs::read_to_string(marker_path(&dir)).expect("read marker");
        assert_eq!(contents, "pid=333\n");
        state.finish_clean();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn disabled_state_owns_no_marker() {
        let state = WatchdogState::disabled();
        assert!(!state.recovered_from_crash());
        assert!(state.marker().is_none());
        state.finish_clean();
    }
}
