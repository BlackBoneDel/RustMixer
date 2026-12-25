//! RustMixer crash watchdog (§0.9, §10 Step 7).
//!
//! The watchdog is a small companion binary that keeps the user's ears safe: if
//! `rustmixer.exe` crashes or is killed, every Windows audio session it was
//! mixing is left at whatever attenuated volume the user had set, and system
//! sounds could be left inaudible. The watchdog notices the parent's death
//! through the `RustMixerControl` named pipe and restores every session's
//! `ISimpleAudioVolume` to `1.0` within two seconds.
//!
//! Design constraints:
//!
//! - §11.3 resolved: the watchdog speaks the `rm-ipc` pipe protocol and reads
//!   the state snapshot the UI publishes; it does **not** depend on `rm-audio`.
//! - Restoring `ISimpleAudioVolume` uses the Win32 COM API directly through the
//!   `windows` crate (`IMMDeviceEnumerator` → default render endpoint →
//!   `IAudioSessionManager2` → enumerate sessions → `ISimpleAudioVolume::SetMasterVolume(1.0)`).
//! - The watchdog never panics in production code: every failure is logged and
//!   the loop keeps watching (`anyhow` is the binary-level error type, §4.1).
//! - The restore must complete in under 2 seconds (§0.9).

// `Context` is imported by the `windows_impl` module, which is the only
// place that calls `.context(..)`.
use anyhow::Result;
use std::time::Duration;

/// How often the watchdog probes the control pipe, in milliseconds.
const POLL_INTERVAL_MS: u64 = 500;

/// Time budget for the volume restore, in milliseconds (§0.9: < 2 s).
const RESTORE_BUDGET_MS: u64 = 2_000;

/// Number of pipe probes attempted while waiting for the mixer to start.
const STARTUP_PROBES: u32 = 10;

/// Name of the control pipe, as published by `rm-ipc`.
const PIPE_PATH: &str = rm_ipc::PIPE_PATH;

/// Entry point: waits for the mixer's control pipe to go away, then restores
/// volumes (§0.9).
fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
        .with_ansi(false)
        .init();

    tracing::info!(pipe = PIPE_PATH, "rm-watchdog starting");

    // Phase 1: wait until the mixer's pipe is reachable. If the pipe is not up
    // yet, keep polling: the watchdog is started by the mixer right after the
    // IPC server, and a manual start must also work. The pipe is the only
    // liveness signal the watchdog needs.
    match wait_for_pipe() {
        Ok(()) => tracing::info!("control pipe reachable; watching"),
        Err(error) => {
            tracing::warn!(%error, "control pipe never became reachable; staying idle");
            return Ok(());
        }
    }

    // Phase 2: watch the pipe. When the pipe disappears, the mixer has exited
    // (crashed or was killed): restore every session volume to 1.0. A clean
    // close also closes the pipe, so this restore-on-disconnect is deliberately
    // conservative — restoring the user's ears matters more than leaving
    // volumes alone (§0.9: "restaura todos los volúmenes a 1.0 en < 2 s").
    loop {
        match probe_pipe() {
            PipeState::Alive => std::thread::sleep(Duration::from_millis(POLL_INTERVAL_MS)),
            PipeState::Gone => {
                tracing::warn!("control pipe disconnected; restoring session volumes");
                break;
            }
        }
    }

    let started = std::time::Instant::now();
    restore_all_volumes();
    let elapsed = started.elapsed();
    if elapsed > Duration::from_millis(RESTORE_BUDGET_MS) {
        tracing::warn!(
            elapsed_ms = elapsed.as_millis(),
            "volume restore exceeded the 2 s budget"
        );
    } else {
        tracing::info!(elapsed_ms = elapsed.as_millis(), "volumes restored");
    }
    Ok(())
}

/// Blocking wait until the named pipe accepts a connection.
fn wait_for_pipe() -> Result<()> {
    // A fixed attempt budget keeps the watchdog from spinning forever when the
    // mixer is simply not installed or the pipe was never created.
    for attempt in 0..STARTUP_PROBES {
        if matches!(probe_pipe(), PipeState::Alive) {
            tracing::debug!(attempt, "control pipe answered ping");
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(POLL_INTERVAL_MS));
    }
    anyhow::bail!("control pipe {PIPE_PATH} did not accept a connection within 5 s")
}

/// Result of a liveness probe against the control pipe.
enum PipeState {
    /// The server answered the `Ping` with `Pong`.
    Alive,
    /// The pipe could not be opened or did not answer.
    Gone,
}

/// Opens the pipe, sends `Ping`, and reports whether the server answered.
fn probe_pipe() -> PipeState {
    match rm_ipc::server::client::connect() {
        Ok(mut client) => match client.ping() {
            Ok(()) => PipeState::Alive,
            Err(error) => {
                tracing::warn!(%error, "control pipe ping failed");
                PipeState::Gone
            }
        },
        Err(_) => PipeState::Gone,
    }
}

/// Restores every audio session's volume to `1.0`.
///
/// On Windows this enumerates the default render endpoint's sessions through
/// `IAudioSessionManager2` and calls `ISimpleAudioVolume::SetMasterVolume(1.0)`
/// and `SetMute(false)` per session. On other hosts (compile checks only) it is
/// a no-op.
fn restore_all_volumes() {
    #[cfg(windows)]
    {
        if let Err(error) = windows_impl::restore_default_endpoint_sessions() {
            tracing::error!(%error, "failed to restore session volumes");
        }
    }
    #[cfg(not(windows))]
    {
        tracing::warn!("volume restoration is Windows-only; skipping");
    }
}

#[cfg(windows)]
mod windows_impl {
    //! Win32 COM volume restoration (direct API, no `rm-audio` dependency).

    use anyhow::{Context, Result};
    use windows::core::Interface;
    use windows::Win32::Media::Audio::{
        eConsole, eRender, IAudioSessionControl, IAudioSessionControl2, IAudioSessionManager2,
        IMMDeviceEnumerator, ISimpleAudioVolume, MMDeviceEnumerator,
    };
    use windows::Win32::System::Com::{
        CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_ALL, COINIT_MULTITHREADED,
    };

    /// Restores every session on the default render endpoint to unity volume
    /// and unmuted.
    ///
    /// # Errors
    ///
    /// Returns an error when COM cannot be initialized or the default endpoint
    /// cannot be opened. Per-session failures are logged and skipped so one
    /// stubborn session cannot prevent the others from being restored.
    pub(super) fn restore_default_endpoint_sessions() -> Result<()> {
        // SAFETY: standard COM apartment initialization; paired with exactly
        // one `CoUninitialize` below because `com_initialized` is set only on
        // success. No pointers are passed.
        let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        let com_initialized = hr.is_ok();

        let result = (|| -> Result<()> {
            // SAFETY: creates the well-known device enumerator class; the
            // returned interface is owned by this scope.
            let enumerator: IMMDeviceEnumerator =
                unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) }
                    .context("create MMDeviceEnumerator")?;

            // SAFETY: `enumerator` is live; the call returns an owned device.
            let device = unsafe { enumerator.GetDefaultAudioEndpoint(eRender, eConsole) }
                .context("get default render endpoint")?;

            // SAFETY: `device` is live; `Activate` returns an owned session
            // manager interface.
            let manager: IAudioSessionManager2 = unsafe { device.Activate(CLSCTX_ALL, None) }
                .context("activate IAudioSessionManager2")?;

            // SAFETY: `manager` is live; the enumerator is owned by this scope.
            let sessions = unsafe { manager.GetSessionEnumerator() }
                .context("get session enumerator")?;

            // SAFETY: `sessions` is live; `GetCount` has no pointer arguments.
            let count = unsafe { sessions.GetCount() }.context("count sessions")?;

            for index in 0..count {
                // SAFETY: `index` is within `0..count`. Per-session failures are
                // logged and skipped.
                let control = match unsafe { sessions.GetSession(index) } {
                    Ok(control) => control,
                    Err(error) => {
                        tracing::debug!(index, %error, "session skipped");
                        continue;
                    }
                };
                restore_one_session(&control);
            }
            Ok(())
        })();

        if com_initialized {
            // SAFETY: balances the successful `CoInitializeEx` above on the
            // same thread.
            unsafe { CoUninitialize() };
        }
        result
    }

    /// Restores one session's volume to `1.0` and clears its mute flag.
    fn restore_one_session(control: &IAudioSessionControl) {
        // SAFETY: `control` is a live COM interface; the cast runs
        // `QueryInterface` for `ISimpleAudioVolume`.
        let volume: ISimpleAudioVolume = match control.cast() {
            Ok(volume) => volume,
            Err(error) => {
                tracing::debug!(%error, "session has no ISimpleAudioVolume");
                return;
            }
        };

        let label = session_label(control);

        // SAFETY: `volume` is live. `SetMasterVolume(1.0, null)` applies to the
        // whole session; a null event-context pointer means no context.
        if let Err(error) = unsafe { volume.SetMasterVolume(1.0, std::ptr::null()) } {
            tracing::warn!(session = %label, %error, "SetMasterVolume failed");
        }
        // SAFETY: `volume` is live; unmuting the session on restore.
        if let Err(error) = unsafe { volume.SetMute(false, std::ptr::null()) } {
            tracing::warn!(session = %label, %error, "SetMute failed");
        }
    }

    /// Builds a diagnostic label for a session (display name, then instance
    /// identifier, then PID).
    fn session_label(control: &IAudioSessionControl) -> String {
        // SAFETY: `control` is live; `GetDisplayName` returns an owned PWSTR.
        let name = unsafe { control.GetDisplayName() }
            .ok()
            .and_then(|pwstr| unsafe { pwstr.to_string() }.ok())
            .unwrap_or_default();
        if !name.is_empty() {
            return name;
        }
        match control.cast::<IAudioSessionControl2>() {
            Ok(control2) => {
                // SAFETY: `control2` is live; the PWSTR is owned by us.
                let pid = unsafe { control2.GetProcessId() }.unwrap_or(0);
                format!("pid {pid}")
            }
            Err(_) => "unknown session".to_owned(),
        }
    }
}

#[cfg(test)]
// Test code relaxes the production lint policy for readability (§6.2 allows
// local `#[allow]` with a justification).
#[allow(
    clippy::arithmetic_side_effects,
    clippy::expect_used,
    clippy::missing_docs_in_private_items,
    clippy::unwrap_used
)]
mod tests {
    use super::{PIPE_PATH, POLL_INTERVAL_MS, RESTORE_BUDGET_MS, STARTUP_PROBES};

    #[test]
    fn watchdog_constants_match_the_specification() {
        assert_eq!(PIPE_PATH, r"\\.\pipe\RustMixerControl");
        assert_eq!(POLL_INTERVAL_MS, 500);
        assert_eq!(RESTORE_BUDGET_MS, 2_000);
        assert_eq!(STARTUP_PROBES, 10);
    }

    #[test]
    fn startup_wait_is_bounded_to_five_seconds() {
        assert_eq!(
            u64::from(STARTUP_PROBES) * POLL_INTERVAL_MS / 1_000,
            5_u64
        );
    }

    #[test]
    fn pipe_path_is_the_rm_ipc_path() {
        assert_eq!(PIPE_PATH, rm_ipc::PIPE_PATH);
    }

}
