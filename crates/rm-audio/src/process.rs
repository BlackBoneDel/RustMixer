//! Process metadata helpers: executable path resolution and display names.
//!
//! Used by the COM/MTA thread when a session is discovered to fill in
//! [`crate::types::SessionEvent::Appeared::exe_path`] and the default display
//! name. On non-Windows hosts these helpers return empty strings so the crate
//! still checks on a Linux CI runner.

/// Maximum length, in UTF-16 code units, of the executable path buffer.
pub const MAX_EXE_PATH_CHARS: usize = 32_768;

/// Returns the full path of the executable backing `pid`, or an empty string
/// when it cannot be resolved (protected process, PID 0, non-Windows host).
#[must_use]
pub fn executable_path_for_pid(pid: u32) -> String {
    #[cfg(windows)]
    {
        windows_impl::executable_path(pid)
    }
    #[cfg(not(windows))]
    {
        let _ = pid;
        String::new()
    }
}

/// Returns the final component of `path`, splitting on both `/` and `\`.
///
/// Windows paths are parsed identically on every host, so behaviour does not
/// depend on the platform the tests run on.
#[must_use]
pub fn file_name_of(path: &str) -> &str {
    let trimmed = path.trim_end_matches(['/', '\\']);
    match trimmed.rsplit(['/', '\\']).next() {
        Some(name) => name,
        None => "",
    }
}

/// Returns the file name of `path` without its extension.
///
/// A leading dot is kept, so `".hidden"` has the stem `".hidden"` and a name
/// like `".."` yields an empty stem.
#[must_use]
pub fn file_stem_of(path: &str) -> &str {
    let name = file_name_of(path);
    if name == "." || name == ".." {
        return "";
    }
    match name.rsplit_once('.') {
        Some((stem, _extension)) if !stem.is_empty() => stem,
        _ => name,
    }
}

/// Derives a display name from an executable path: the file stem, or `"Unknown"`
/// when the path is empty or has no stem.
#[must_use]
pub fn display_name_from_path(exe_path: &str) -> String {
    let stem = file_stem_of(exe_path);
    if stem.is_empty() {
        "Unknown".to_owned()
    } else {
        stem.to_owned()
    }
}

#[cfg(windows)]
mod windows_impl {
    //! Win32 implementation of [`super::executable_path_for_pid`].

    use super::MAX_EXE_PATH_CHARS;
    use windows::Win32::Foundation::CloseHandle;
    use windows::Win32::System::Threading::{
        OpenProcess, QueryFullProcessImageNameW, PROCESS_NAME_WIN32,
        PROCESS_QUERY_LIMITED_INFORMATION,
    };

    /// Queries the full image path of `pid` with
    /// `OpenProcess` + `QueryFullProcessImageNameW`.
    pub(super) fn executable_path(pid: u32) -> String {
        if pid == 0 {
            return String::new();
        }

        // SAFETY: `OpenProcess` takes only scalar parameters. The returned
        // handle is owned by us and closed below by the RAII guard.
        let process = match unsafe {
            OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid)
        } {
            Ok(handle) => handle,
            Err(_) => return String::new(),
        };

        let guard = HandleGuard(process);
        let mut buffer = vec![0u16; MAX_EXE_PATH_CHARS];
        let mut size = u32::try_from(buffer.len()).unwrap_or(0);

        // SAFETY: `buffer` is a live, writable slice of `size` UTF-16 units and
        // `size` is updated in place by the API. `PROCESS_NAME_WIN32` requests
        // the Win32 path format. The handle in `guard` stays alive until this
        // function returns.
        let result = unsafe {
            QueryFullProcessImageNameW(
                guard.0,
                PROCESS_NAME_WIN32,
                windows::core::PWSTR(buffer.as_mut_ptr()),
                &mut size,
            )
        };

        if result.is_err() {
            return String::new();
        }
        let len = usize::try_from(size).unwrap_or(0).min(buffer.len());
        String::from_utf16_lossy(&buffer[..len])
    }

    /// RAII wrapper that closes a process handle on drop.
    pub(super) struct HandleGuard(pub(super) windows::Win32::Foundation::HANDLE);

    impl Drop for HandleGuard {
        fn drop(&mut self) {
            // SAFETY: `self.0` was produced by a successful `OpenProcess` and is
            // owned exclusively by this guard; it is closed exactly once here.
            let _ = unsafe { CloseHandle(self.0) };
        }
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
    use super::{
        display_name_from_path, executable_path_for_pid, file_name_of, file_stem_of,
    };

    #[test]
    fn display_name_is_the_file_stem() {
        assert_eq!(display_name_from_path(r"C:\Program Files\Spotify\Spotify.exe"), "Spotify");
        assert_eq!(display_name_from_path("/usr/bin/vlc"), "vlc");
        assert_eq!(display_name_from_path(""), "Unknown");
        assert_eq!(display_name_from_path(".."), "Unknown");
    }

    #[test]
    fn file_name_splits_on_both_separators() {
        assert_eq!(file_name_of(r"C:\X\obs64.exe"), "obs64.exe");
        assert_eq!(file_name_of("/usr/bin/vlc"), "vlc");
        assert_eq!(file_name_of(r"C:\X\"), "X");
        assert_eq!(file_name_of(""), "");
    }

    #[test]
    fn file_stem_strips_one_extension_only() {
        assert_eq!(file_stem_of(r"C:\X\app.tar.gz"), "app.tar");
        assert_eq!(file_stem_of(".hidden"), ".hidden");
        assert_eq!(file_stem_of(".."), "");
        assert_eq!(file_stem_of("noext"), "noext");
    }

    #[test]
    fn pid_zero_has_no_executable() {
        assert!(executable_path_for_pid(0).is_empty());
    }
}
