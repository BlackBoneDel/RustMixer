//! Single-instance guard (§0.11 startup experience).
//!
//! RustMixer is a tray app: when it is started with `--minimized` (the
//! Windows startup entry) it lives in the tray with no visible window, and
//! Windows hides tray icons in the overflow area by default. Double-clicking
//! the executable again must therefore *reveal* the running instance instead
//! of launching a second, competing one (two engines would fight over the
//! same named pipe and profile). A named mutex (`Local\RustMixerSingleInstance`)
//! marks the first instance; a later launch finds the existing window by its
//! title, restores and foregrounds it, and exits.
//!
//! Degradable: when the mutex cannot be created the caller simply proceeds
//! without the guard — a second instance is harmless compared to not
//! starting at all (§4.5).

/// Title of the main window (kept in sync with `title:` in `ui/main.slint`).
const WINDOW_TITLE: &str = "RustMixer";

/// Guard whose lifetime marks this process as the single running instance.
pub struct SingleInstanceGuard {
    /// OS handle of the named mutex (Windows); the guard is a plain marker
    /// on other hosts.
    #[cfg(windows)]
    handle: windows::Win32::Foundation::HANDLE,
}

/// Tries to become the single running instance.
///
/// Returns `Some(guard)` for the first instance (keep it alive until the
/// event loop exits) and `None` when an instance is already running — in
/// that case the existing window has been restored and foregrounded and the
/// caller should exit quietly.
#[must_use]
pub fn acquire() -> Option<SingleInstanceGuard> {
    platform_acquire()
}

/// Releases the named mutex when the guard drops (Windows).
#[cfg(windows)]
impl Drop for SingleInstanceGuard {
    fn drop(&mut self) {
        if !self.handle.is_invalid() {
            // SAFETY: the handle comes from `CreateMutexW` in
            // `platform_acquire` and is closed exactly once, here.
            let _ = unsafe { windows::Win32::Foundation::CloseHandle(self.handle) };
        }
    }
}

/// Windows implementation based on a named mutex.
#[cfg(windows)]
fn platform_acquire() -> Option<SingleInstanceGuard> {
    use windows::core::PCWSTR;
    use windows::Win32::Foundation::{CloseHandle, GetLastError, ERROR_ALREADY_EXISTS, HANDLE};
    use windows::Win32::System::Threading::CreateMutexW;

    let name: Vec<u16> = "Local\\RustMixerSingleInstance\0".encode_utf16().collect();
    // A relaunched instance (window_guard's software-backend retry) races
    // its wedged parent for the mutex: give the parent a few seconds to
    // exit and release it before assuming a live instance owns it.
    let attempts: u32 = if std::env::var_os("RUSTMIXER_RELAUNCHED").is_some() {
        20
    } else {
        1
    };
    for attempt in 0..attempts {
        let is_last_attempt = attempt.saturating_add(1) >= attempts;
        // SAFETY: `name` is NUL-terminated and outlives the call; no
        // security attributes are passed.
        let created = unsafe { CreateMutexW(None, false, PCWSTR(name.as_ptr())) };
        let handle = match created {
            Ok(handle) => handle,
            Err(_) => {
                return Some(SingleInstanceGuard {
                    handle: HANDLE::default(),
                });
            },
        };
        // SAFETY: `GetLastError` only reads the calling thread's code.
        let already_exists = unsafe { GetLastError() } == ERROR_ALREADY_EXISTS;
        if !already_exists {
            return Some(SingleInstanceGuard { handle });
        }
        // SAFETY: `handle` came straight from `CreateMutexW` above and is
        // not stored anywhere else.
        let _ = unsafe { CloseHandle(handle) };
        if is_last_attempt {
            activate_main_window();
            return None;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    None
}

/// Restores and foregrounds the already-running main window, if found.
#[cfg(windows)]
fn activate_main_window() {
    use windows::core::PCWSTR;
    use windows::Win32::UI::WindowsAndMessaging::{
        BringWindowToTop, FindWindowW, SetForegroundWindow, ShowWindow, SW_RESTORE,
    };

    let title: Vec<u16> = WINDOW_TITLE.encode_utf16().chain([0]).collect();
    // SAFETY: a null class name matches any class; `title` is NUL-terminated
    // and outlives the call.
    let found = unsafe { FindWindowW(PCWSTR::null(), PCWSTR(title.as_ptr())) };
    let Ok(hwnd) = found else {
        return;
    };
    if hwnd.is_invalid() {
        return;
    }
    // SAFETY: `hwnd` came from `FindWindowW` just above; these calls only
    // forward it to the window manager.
    unsafe {
        let _ = ShowWindow(hwnd, SW_RESTORE);
        let _ = BringWindowToTop(hwnd);
        let _ = SetForegroundWindow(hwnd);
    }
}

/// Non-Windows fallback: every process is its own instance (tests, harness).
#[cfg(not(windows))]
fn platform_acquire() -> Option<SingleInstanceGuard> {
    Some(SingleInstanceGuard {})
}
