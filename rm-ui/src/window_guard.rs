//! Visibility watchdog for the main window (§0.11 startup experience).
//!
//! `ui.show()` alone cannot guarantee that a window is actually visible:
//! on the tester's Windows 11 machine the process ran for days (v0.3.0–
//! v0.3.2) with no window anywhere — the native window can end up
//! minimized, parked on a disconnected/virtual display, or never created
//! at all when the platform backend misbehaves. This watchdog closes that
//! hole: a few seconds after a windowed start (never for `--minimized`)
//! it looks the window up by title and either confirms it is visible on
//! the primary display, forces it back to the centre, or — when there is
//! no window at all — says so on screen instead of failing silently.
//! Every outcome lands in `startup.log` via `startup_checkpoint`.

/// Grace period before the watchdog inspects the window: a healthy start
/// shows it within a fraction of a second; anything still wrong after
/// this is pathological. (A user who minimized the window within the
/// grace period gets it restored once — an accepted, documented quirk.)
#[cfg(windows)]
const WATCHDOG_DELAY_MS: u64 = 3_000;

/// Title of the main window (kept in sync with `title:` in `ui/main.slint`
/// and with `single_instance`'s lookup).
#[cfg(windows)]
const WINDOW_TITLE: &str = "RustMixer";

/// Spawns the visibility watchdog thread (Windows only; a no-op elsewhere).
///
/// Call right after the early `ui.show()` of a non-minimized start. The
/// thread sleeps briefly, then makes sure the main window actually exists
/// and is visible, forcing it to the centre of the primary display when
/// it is hidden, minimized or off-screen. When no window exists it
/// raises the fatal-startup message box so the failure is never silent.
pub fn spawn_visibility_watchdog() {
    platform_spawn();
}

/// Windows implementation: one thread that checks after the grace period.
#[cfg(windows)]
fn platform_spawn() {
    std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(WATCHDOG_DELAY_MS));
        ensure_main_window_visible();
    });
}

/// Non-Windows fallback: there is no native window to lose.
#[cfg(not(windows))]
fn platform_spawn() {}

/// Finds the main window by title and makes sure it is visible on the
/// primary display, forcing it to the centre when it is not.
#[cfg(windows)]
fn ensure_main_window_visible() {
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
        _ => {
            crate::startup_checkpoint("visibility watchdog: main window NOT FOUND");
            crate::show_startup_error(
                "la ventana principal no apareció tras el arranque; el detalle quedó en logs\\startup.log (adjunta también el informe --beta-report)",
            );
            return;
        },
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
        return;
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
    use super::centered_top_left;

    #[test]
    fn centres_a_smaller_window() {
        assert_eq!(centered_top_left(1920, 1080, 820, 420), (550, 330));
    }

    #[test]
    fn clamps_an_oversized_window_to_the_origin() {
        assert_eq!(centered_top_left(800, 600, 1024, 768), (0, 0));
        assert_eq!(centered_top_left(1920, 1080, 0, 0), (960, 540));
    }
}
