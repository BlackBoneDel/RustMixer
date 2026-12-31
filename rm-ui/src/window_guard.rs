//! Visibility watchdog for the main window (§0.11 startup experience).
//!
//! History: on the tester's Windows 11 machine the process ran (v0.3.0–
//! v0.3.3) with no window anywhere. The 0.3.3 watchdog already forced
//! the window visible — but it was spawned *after* `ui.show()`, so when
//! the main thread blocked inside native window creation (the winit
//! backend probing the GPU stack is the prime suspect: process alive,
//! 0 % CPU, a few MB, no window, no error), the watchdog never started.
//!
//! This iteration therefore spawns the watchdog *before* the window is
//! created and gives it two chances (~3 s and ~12 s) to find the window:
//! found but hidden/minimized/off-screen forces it to the centre of the
//! primary display; still absent at the second check relaunches the
//! process once with `SLINT_BACKEND=winit-software` (CPU rendering, no
//! GPU probe) and exits the wedged instance — the
//! `RUSTMIXER_RELAUNCHED` marker and the single-instance retry loop
//! prevent races and relaunch loops. When a relaunch is not applicable
//! (the user pinned a backend themselves) it raises the fatal-startup
//! message box. Every step lands in `startup.log` via
//! `startup_checkpoint`.

/// Grace before the first check: a healthy start shows the window
/// within a fraction of a second. (A user who minimizes the window
/// within the grace period gets it restored once — accepted quirk.)
#[cfg(windows)]
const FIRST_CHECK_MS: u64 = 3_000;

/// Additional wait before declaring the window missing and acting on
/// the software-rendering relaunch.
#[cfg(windows)]
const SECOND_CHECK_MS: u64 = 9_000;

/// Pause after spawning the relaunched process so it can take the
/// single-instance mutex before this wedged instance exits.
#[cfg(windows)]
const RELAUNCH_EXIT_DELAY_MS: u64 = 400;

/// Slint backend value that forces CPU (software) rendering — no GPU
/// context creation, bypassing wedged graphics drivers.
#[cfg(windows)]
const SOFTWARE_BACKEND: &str = "winit-software";

/// Env var marking a process as the one-shot software-backend relaunch
/// (also honoured by `single_instance` for its retry loop).
#[cfg(windows)]
const RELAUNCHED_ENV: &str = "RUSTMIXER_RELAUNCHED";

/// Title of the main window (kept in sync with `title:` in `ui/main.slint`
/// and with `single_instance`'s lookup).
#[cfg(windows)]
const WINDOW_TITLE: &str = "RustMixer";

/// Spawns the visibility watchdog thread (Windows only; a no-op elsewhere).
///
/// Call *before* creating the main window, on non-minimized starts only:
/// the watchdog must already be running in case window creation itself
/// blocks. It checks twice (see the module docs), forces the window
/// visible when needed, and relaunches once with software rendering
/// when the window never appears.
pub fn spawn_visibility_watchdog() {
    platform_spawn();
}

/// Windows implementation: one thread, two checks, one-shot relaunch.
#[cfg(windows)]
fn platform_spawn() {
    std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(FIRST_CHECK_MS));
        if ensure_main_window_visible() {
            return;
        }
        crate::startup_checkpoint("visibility watchdog: no window at first check; waiting");
        std::thread::sleep(std::time::Duration::from_millis(SECOND_CHECK_MS));
        if ensure_main_window_visible() {
            return;
        }
        if relaunch_with_software_backend() {
            crate::startup_checkpoint(
                "visibility watchdog: relaunched with software rendering; exiting wedged instance",
            );
            std::thread::sleep(std::time::Duration::from_millis(RELAUNCH_EXIT_DELAY_MS));
            std::process::exit(0);
        }
        crate::startup_checkpoint("visibility watchdog: main window NOT FOUND");
        crate::show_startup_error(
            "la ventana principal no apareció tras el arranque; el detalle quedó en logs\\startup.log (adjunta también el informe --beta-report)",
        );
    });
}

/// Non-Windows fallback: there is no native window to lose.
#[cfg(not(windows))]
fn platform_spawn() {}

/// Finds the main window by title; when present, makes sure it is
/// visible on the primary display (forcing it to the centre when it is
/// hidden, minimized or off-screen).
///
/// Returns `true` when the window exists (and is now visible) and
/// `false` when no window with our title exists at all.
#[cfg(windows)]
fn ensure_main_window_visible() -> bool {
    use windows::Win32::Foundation::RECT;
    use windows::Win32::UI::WindowsAndMessaging::{
        FindWindowW, GetSystemMetrics, GetWindowRect, IsIconic, IsWindowVisible, SM_CXSCREEN,
        SM_CYSCREEN, SWP_NOSIZE, SWP_SHOWWINDOW, SW_RESTORE, SetForegroundWindow, SetWindowPos,
        ShowWindow, HWND_TOP,
    };
    use windows::core::PCWSTR;

    let title: Vec<u16> = WINDOW_TITLE.encode_utf16().chain([0]).collect();
    // SAFETY: a null class name matches any class; `title` is NUL-terminated
    // and outlives the call.
    let found = unsafe { FindWindowW(PCWSTR::null(), PCWSTR(title.as_ptr())) };
    let hwnd = match found {
        Ok(hwnd) if !hwnd.is_invalid() => hwnd,
        _ => return false,
    };

    // SAFETY: both calls only read OS state.
    let (screen_w, screen_h) = unsafe {
        (
            GetSystemMetrics(SM_CXSCREEN),
            GetSystemMetrics(SM_CYSCREEN),
        )
    };
    let mut rect = RECT::default();
    // SAFETY: `rect` is a live, aligned local the API writes into.
    let rect_ok = unsafe { GetWindowRect(hwnd, &mut rect) }.is_ok();
    let (win_w, win_h) = if rect_ok {
        (
            rect.right.saturating_sub(rect.left),
            rect.bottom.saturating_sub(rect.top),
        )
    } else {
        (0, 0)
    };
    let off_screen = rect_ok
        && (rect.left < 0 || rect.top < 0 || rect.left >= screen_w || rect.top >= screen_h);
    // SAFETY: both calls only read OS state.
    let (visible, iconic) =
        unsafe { (IsWindowVisible(hwnd).as_bool(), IsIconic(hwnd).as_bool()) };
    if visible && !iconic && !off_screen {
        crate::startup_checkpoint("visibility watchdog: main window visible");
        return true;
    }
    let (x, y) = centered_top_left(screen_w, screen_h, win_w, win_h);
    // SAFETY: `hwnd` came from `FindWindowW` above; these calls only
    // forward it to the window manager.
    unsafe {
        let _ = ShowWindow(hwnd, SW_RESTORE);
        let _ = SetWindowPos(
            hwnd,
            Some(HWND_TOP),
            x,
            y,
            0,
            0,
            SWP_NOSIZE | SWP_SHOWWINDOW,
        );
        let _ = SetForegroundWindow(hwnd);
    }
    crate::startup_checkpoint(
        "visibility watchdog: window was hidden/minimized/off-screen; forced to centre",
    );
    true
}

/// Relaunches this executable once with the software-rendering backend
/// (same arguments, `SLINT_BACKEND=winit-software` plus the
/// `RUSTMIXER_RELAUNCHED` marker) so a wedged GPU probe is bypassed.
///
/// Returns `false` when a relaunch is not applicable (the user pinned a
/// backend, this process already is the relaunch, the executable path
/// cannot be resolved, or the spawn failed).
#[cfg(windows)]
fn relaunch_with_software_backend() -> bool {
    let backend_set = std::env::var_os("SLINT_BACKEND").is_some();
    let already_relaunched = std::env::var_os(RELAUNCHED_ENV).is_some();
    if !relaunch_decision(backend_set, already_relaunched) {
        return false;
    }
    let Ok(exe) = std::env::current_exe() else {
        return false;
    };
    std::process::Command::new(exe)
        .args(std::env::args_os().skip(1))
        .env("SLINT_BACKEND", SOFTWARE_BACKEND)
        .env(RELAUNCHED_ENV, "1")
        .spawn()
        .is_ok()
}

/// Whether a wedged startup may relaunch with software rendering: only
/// once, and only when the user has not pinned a backend themselves.
#[cfg(any(windows, test))]
fn relaunch_decision(backend_already_set: bool, already_relaunched: bool) -> bool {
    !backend_already_set && !already_relaunched
}

/// Top-left corner that centres a `win_w` x `win_h` window on a
/// `screen_w` x `screen_h` display, clamped to the screen origin.
#[cfg(any(windows, test))]
fn centered_top_left(screen_w: i32, screen_h: i32, win_w: i32, win_h: i32) -> (i32, i32) {
    let x = (screen_w.saturating_sub(win_w) / 2).max(0);
    let y = (screen_h.saturating_sub(win_h) / 2).max(0);
    (x, y)
}

#[cfg(test)]
mod tests {
    use super::{centered_top_left, relaunch_decision};

    #[test]
    fn centres_a_smaller_window() {
        assert_eq!(centered_top_left(1920, 1080, 820, 420), (550, 330));
    }

    #[test]
    fn clamps_an_oversized_window_to_the_origin() {
        assert_eq!(centered_top_left(800, 600, 1024, 768), (0, 0));
        assert_eq!(centered_top_left(1920, 1080, 0, 0), (960, 540));
    }

    #[test]
    fn relaunch_only_once_and_only_when_backend_unpinned() {
        assert!(relaunch_decision(false, false));
        assert!(!relaunch_decision(true, false));
        assert!(!relaunch_decision(false, true));
        assert!(!relaunch_decision(true, true));
    }
}
