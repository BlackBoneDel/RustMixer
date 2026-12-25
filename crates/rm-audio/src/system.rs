//! Windows capability detection (`RtlGetVersion`) — §0.3.
//!
//! `WindowsCapabilities` is detected once at startup and stored in a `OnceLock`
//! by the binary; this module is the only place that queries the OS version,
//! and the only `unsafe` block outside `wasapi/` and `session.rs` (the
//! `ntdll` entry point requires an FFI call — see
//! `docs/implementation-notes.md`, resolution of §11.9).

use crate::types::WindowsCapabilities;

/// Detects the running Windows version through `RtlGetVersion`.
///
/// `RtlGetVersion` is used instead of `GetVersionEx` because it reports the
/// real build number regardless of the manifest compatibility declarations.
///
/// On non-Windows hosts (used only by `cargo check` and unit tests on CI) this
/// returns a capability record with build `0` and process loopback disabled.
#[must_use]
pub fn detect_windows_capabilities() -> WindowsCapabilities {
    #[cfg(windows)]
    {
        windows_impl::detect()
    }
    #[cfg(not(windows))]
    {
        WindowsCapabilities::from_version(0, 0, 0)
    }
}

#[cfg(windows)]
mod windows_impl {
    //! `RtlGetVersion` wrapper: the only way to read the real Windows build
    //! number, which `GetVersionEx` lies about for unmanifested processes.

    use crate::types::WindowsCapabilities;
    use windows::Wdk::System::SystemServices::RtlGetVersion;
    use windows::Win32::System::SystemInformation::OSVERSIONINFOW;

    /// Queries `RtlGetVersion` and converts the result into
    /// [`WindowsCapabilities`].
    pub(super) fn detect() -> WindowsCapabilities {
        let mut info = OSVERSIONINFOW {
            dwOSVersionInfoSize: u32::try_from(std::mem::size_of::<OSVERSIONINFOW>()).unwrap_or(0),
            dwMajorVersion: 0,
            dwMinorVersion: 0,
            dwBuildNumber: 0,
            dwPlatformId: 0,
            szCSDVersion: [0; 128],
        };

        // SAFETY: `RtlGetVersion` writes into the caller-provided
        // `OSVERSIONINFOW`. `info` is a live, correctly aligned local of the
        // exact type the function expects and lives for the whole call;
        // `dwOSVersionInfoSize` is set to `size_of::<OSVERSIONINFOW>()` on the
        // line above, which is the precondition documented for the API. The
        // function does not retain the pointer, so aliasing cannot occur and no
        // other thread can observe the local while this stack frame owns it.
        let status = unsafe { RtlGetVersion(&mut info) };

        if status.0 == 0 {
            WindowsCapabilities::from_version(
                info.dwMajorVersion,
                info.dwMinorVersion,
                info.dwBuildNumber,
            )
        } else {
            // A failed RtlGetVersion (not expected on Windows) is reported as
            // build 0 so optional features stay disabled instead of guessing.
            WindowsCapabilities::from_version(0, 0, 0)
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
    use super::detect_windows_capabilities;
    use crate::types::WindowsCapabilities;

    #[test]
    fn detection_returns_a_consistent_record() {
        let caps = detect_windows_capabilities();
        assert_eq!(
            caps.process_loopback_available,
            caps.build_number >= WindowsCapabilities::MIN_BUILD_PROCESS_LOOPBACK
        );
        assert_eq!(
            caps.supports_process_loopback(),
            caps.process_loopback_available
        );
    }

    #[test]
    fn build_threshold_is_20348() {
        assert_eq!(WindowsCapabilities::MIN_BUILD_PROCESS_LOOPBACK, 20_348);
        let below = WindowsCapabilities::from_version(10, 0, 20_347);
        let at = WindowsCapabilities::from_version(10, 0, 20_348);
        let above = WindowsCapabilities::from_version(10, 0, 22_621);
        assert!(!below.supports_process_loopback());
        assert!(at.supports_process_loopback());
        assert!(above.supports_process_loopback());
    }
}
