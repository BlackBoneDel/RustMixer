//! Beta self-test probes (the Settings "Beta Test" report, §9.3).
//!
//! Small read-only measurements that the UI collects into a Markdown report
//! the user can share for support: whether the default render endpoint opens,
//! whether the Windows build supports process loopback, and how much CPU the
//! process itself has used since it started. Everything here is degradable:
//! a probe that cannot run on the current host returns an error or `None`
//! instead of panicking, so the report always renders.

use crate::error::AudioError;
use crate::system::detect_windows_capabilities;
use crate::wasapi::render::RenderClient;

/// Summary of the default render endpoint opened by [`probe_default_render_endpoint`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RenderEndpointSummary {
    /// Endpoint buffer length in frames (the render period at 48 kHz).
    pub buffer_frames: u32,
}

/// Opens the default render endpoint exactly like the engine does at startup
/// and reports its buffer length, without starting the stream.
///
/// # Errors
///
/// Returns [`AudioError`] when the endpoint cannot be opened (no default
/// device, COM unavailable, or a non-Windows host).
pub fn probe_default_render_endpoint() -> Result<RenderEndpointSummary, AudioError> {
    let client = RenderClient::open_default()?;
    Ok(RenderEndpointSummary {
        buffer_frames: client.buffer_frames(),
    })
}

/// Windows build number of the executing OS (`0` on non-Windows hosts).
#[must_use]
pub fn windows_build_number() -> u32 {
    detect_windows_capabilities().build_number
}

/// Whether the executing OS build supports process-loopback capture (§0.5
/// thread #3 gate, build 20348+).
#[must_use]
pub fn supports_process_loopback() -> bool {
    detect_windows_capabilities().supports_process_loopback()
}

/// CPU time of this process since it started, as a percentage of wall-clock
/// time over the same interval (`100.0` = one core saturated).
///
/// Returns `None` on hosts where the counters are unavailable. The value is a
/// since-start average, useful to spot a runaway render loop but not a
/// instantaneous reading.
#[must_use]
pub fn process_cpu_percent() -> Option<f32> {
    platform_cpu_percent()
}

/// Converts a Windows `FILETIME` (100 ns ticks since 1601) to ticks.
#[cfg(windows)]
#[must_use]
const fn filetime_ticks(time: windows::Win32::Foundation::FILETIME) -> u64 {
    ((time.dwHighDateTime as u64) << 32) | (time.dwLowDateTime as u64)
}

/// Windows implementation of [`process_cpu_percent`] via `GetProcessTimes`.
#[cfg(windows)]
fn platform_cpu_percent() -> Option<f32> {
    use windows::Win32::Foundation::FILETIME;
    use windows::Win32::System::SystemInformation::GetSystemTimeAsFileTime;
    use windows::Win32::System::Threading::{GetCurrentProcess, GetProcessTimes};

    let mut created = FILETIME::default();
    let mut exited = FILETIME::default();
    let mut kernel = FILETIME::default();
    let mut user = FILETIME::default();
    let mut now = FILETIME::default();
    // SAFETY: every pointer targets a live stack `FILETIME` for the duration
    // of the call; `GetCurrentProcess` returns a pseudo-handle that must not
    // be closed. No pointers escape this function.
    unsafe {
        GetProcessTimes(
            GetCurrentProcess(),
            &raw mut created,
            &raw mut exited,
            &raw mut kernel,
            &raw mut user,
        )
        .ok()?;
        GetSystemTimeAsFileTime(&raw mut now);
    }
    let elapsed = filetime_ticks(now).checked_sub(filetime_ticks(created))?;
    if elapsed == 0 {
        return None;
    }
    let cpu = filetime_ticks(kernel) + filetime_ticks(user);
    Some((cpu as f64 / elapsed as f64 * 100.0) as f32)
}

/// Unix implementation of [`process_cpu_percent`] from `/proc/self/stat`
/// (Linux; other Unix hosts report `None` because the file is absent).
#[cfg(unix)]
fn platform_cpu_percent() -> Option<f32> {
    // `/proc/self/stat` field 2 (`comm`) is parenthesised and may contain
    // spaces, so split everything after the last ')'.
    let stat = std::fs::read_to_string("/proc/self/stat").ok()?;
    let after_comm = stat.rsplit_once(')')?.1;
    let fields: Vec<&str> = after_comm.split_whitespace().collect();
    // After `comm`, field 3 (state) is index 0: utime (14) is 11, stime (15)
    // is 12 and starttime (22) is 19.
    let utime: u64 = fields.get(11)?.trim().parse().ok()?;
    let stime: u64 = fields.get(12)?.trim().parse().ok()?;
    let starttime: u64 = fields.get(19)?.trim().parse().ok()?;
    let uptime_text = std::fs::read_to_string("/proc/uptime").ok()?;
    let uptime_seconds: f64 = uptime_text.split_whitespace().next()?.parse().ok()?;
    // `sysconf(_SC_CLK_TCK)` is 100 on every Linux target we ship for.
    const TICKS_PER_SECOND: f64 = 100.0;
    let elapsed_seconds = uptime_seconds - (starttime as f64 / TICKS_PER_SECOND);
    if elapsed_seconds <= 0.0 {
        return None;
    }
    let cpu_seconds = (utime + stime) as f64 / TICKS_PER_SECOND;
    Some((cpu_seconds / elapsed_seconds * 100.0) as f32)
}

/// Fallback of [`process_cpu_percent`] on hosts without counters.
#[cfg(not(any(windows, unix)))]
fn platform_cpu_percent() -> Option<f32> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loopback_support_matches_the_build_threshold() {
        let build = windows_build_number();
        assert_eq!(
            supports_process_loopback(),
            build >= crate::types::WindowsCapabilities::MIN_BUILD_PROCESS_LOOPBACK
        );
    }

    #[test]
    fn cpu_percent_is_none_or_a_finite_non_negative_average() {
        if let Some(percent) = process_cpu_percent() {
            assert!(percent.is_finite() && percent >= 0.0, "percent: {percent}");
        }
    }

    #[cfg(not(windows))]
    #[test]
    fn endpoint_probe_reports_unavailable_off_windows() {
        assert!(probe_default_render_endpoint().is_err());
    }
}
