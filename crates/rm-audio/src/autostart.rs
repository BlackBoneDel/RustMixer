//! Start-with-Windows registration (§0.11).
//!
//! §0.11 fixes the startup contract verbatim:
//!
//! ```text
//! HKCU\Software\Microsoft\Windows\CurrentVersion\Run
//! Value: "RustMixer" = "C:\...\rustmixer.exe" --minimized
//! ```
//!
//! This module owns that registry value. It lives in `rm-audio` because §6.3
//! permits `unsafe` only in `rm-audio` (the `windows` crate exposes
//! `RegCreateKeyExW` / `RegSetValueExW` / `RegDeleteValueW` as `unsafe fn`);
//! see `docs/implementation-notes.md` deviation 30. The UI crate calls the
//! safe functions below and never touches the registry directly.
//!
//! The registry path pieces are always built here (`RUN_KEY_PATH`,
//! [`autostart_command`]), so the exe path a caller passes is only ever a
//! string that is quoted and suffixed with `--minimized`.

use crate::error::AudioError;

/// Registry key that holds the per-user startup entries.
pub const RUN_KEY_PATH: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";

/// Name of the value written under [`RUN_KEY_PATH`].
pub const AUTOSTART_VALUE_NAME: &str = "RustMixer";

/// Command-line flag passed to the executable at Windows startup.
pub const MINIMIZED_FLAG: &str = "--minimized";

/// Builds the command line stored in the `RustMixer` registry value.
///
/// The executable path is always double-quoted (paths may contain spaces) and
/// the result always ends with `--minimized`.
#[must_use]
pub fn autostart_command(exe_path: &str) -> String {
    format!("\"{exe_path}\" {MINIMIZED_FLAG}")
}

/// Returns `true` when `command` is a startup entry the mixer would write:
/// a quoted executable followed by `--minimized`.
#[must_use]
pub fn is_autostart_command(command: &str) -> bool {
    let trimmed = command.trim();
    trimmed.starts_with('"')
        && trimmed.ends_with(MINIMIZED_FLAG)
        && trimmed.len() > MINIMIZED_FLAG.len()
}

/// Registers (or refreshes) the `RustMixer` startup entry for `exe_path`.
///
/// On non-Windows hosts the call is a successful no-op so `cargo check` and
/// the unit tests run everywhere.
///
/// # Errors
///
/// Returns [`AudioError::Unexpected`] when the registry key or value cannot be
/// written (for example when the user policy blocks `Run` entries).
pub fn enable_autostart(exe_path: &str) -> Result<(), AudioError> {
    let command = autostart_command(exe_path);
    #[cfg(windows)]
    {
        windows_impl::write_run_value(AUTOSTART_VALUE_NAME, &command)
    }
    #[cfg(not(windows))]
    {
        let _ = command;
        tracing::debug!(%exe_path, "autostart registration is a no-op on non-Windows hosts");
        Ok(())
    }
}

/// Removes the `RustMixer` startup entry.
///
/// A missing value is success (the mixer is simply not registered), so the
/// call is idempotent.
///
/// # Errors
///
/// Returns [`AudioError::Unexpected`] when the registry key cannot be opened
/// or the value cannot be deleted for a reason other than "value not found".
pub fn disable_autostart() -> Result<(), AudioError> {
    #[cfg(windows)]
    {
        windows_impl::delete_run_value(AUTOSTART_VALUE_NAME)
    }
    #[cfg(not(windows))]
    {
        Ok(())
    }
}

/// Returns the command line registered for [`AUTOSTART_VALUE_NAME`].
///
/// `Ok(None)` means the value does not exist (the mixer is not registered).
///
/// # Errors
///
/// Returns [`AudioError::Unexpected`] when the registry key cannot be opened
/// for a reason other than "key not found".
pub fn read_autostart_command() -> Result<Option<String>, AudioError> {
    #[cfg(windows)]
    {
        windows_impl::read_run_value(AUTOSTART_VALUE_NAME)
    }
    #[cfg(not(windows))]
    {
        Ok(None)
    }
}

/// Returns `true` when the mixer is registered to start with Windows.
#[must_use]
pub fn is_autostart_enabled() -> bool {
    matches!(read_autostart_command(), Ok(Some(_)))
}

#[cfg(windows)]
mod windows_impl {
    //! Thin `advapi32` registry wrappers (the only `unsafe` in this module).

    use super::RUN_KEY_PATH;
    use crate::error::AudioError;
    use windows::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_SUCCESS, WIN32_ERROR};
    use windows::Win32::System::Registry::{
        RegCloseKey, RegCreateKeyExW, RegDeleteValueW, RegOpenKeyExW, RegQueryValueExW,
        RegSetValueExW, HKEY, HKEY_CURRENT_USER, KEY_QUERY_VALUE, KEY_SET_VALUE,
        REG_OPTION_NON_VOLATILE, REG_SZ, REG_VALUE_TYPE,
    };

    /// Owns an open registry key and closes it on drop (§6.3 RAII rule).
    struct KeyGuard(HKEY);

    impl Drop for KeyGuard {
        fn drop(&mut self) {
            if !self.0.is_invalid() {
                // SAFETY: (1) `self.0` is a key opened by `RegCreateKeyExW` or
                // `RegOpenKeyExW` in this module and no other owner exists.
                // (2) The compiler cannot see that the handle is only closed
                // once; `Drop::drop` runs once per guard. (3) Use-after-close
                // cannot happen because the guard is never copied or cloned.
                let _ = unsafe { RegCloseKey(self.0) };
            }
        }
    }

    /// Converts a Rust string into a NUL-terminated UTF-16 buffer.
    fn wide(text: &str) -> Vec<u16> {
        text.encode_utf16().chain(std::iter::once(0)).collect()
    }

    /// Converts a `WIN32_ERROR` into an [`AudioError`].
    fn to_error(code: WIN32_ERROR, action: &str) -> AudioError {
        AudioError::Unexpected(format!("{action} failed (Win32 error {})", code.0))
    }

    /// Writes `value_name = command` under `HKCU\...\Run`.
    pub(super) fn write_run_value(value_name: &str, command: &str) -> Result<(), AudioError> {
        let subkey = wide(RUN_KEY_PATH);
        let mut key = HKEY::default();

        // SAFETY: (1) `subkey` is a live NUL-terminated UTF-16 buffer that
        // outlives the call; `key` is a valid out pointer for one `HKEY`.
        // (2) The compiler cannot verify that the returned handle is closed;
        // it is wrapped in `KeyGuard` immediately below. (3) The invariant
        // breaks if the buffers were dropped early or the handle escaped; the
        // guard owns the handle until `Drop`, which is the only close.
        let status = unsafe {
            RegCreateKeyExW(
                HKEY_CURRENT_USER,
                windows::core::PCWSTR(subkey.as_ptr()),
                None,
                windows::core::PCWSTR::null(),
                REG_OPTION_NON_VOLATILE,
                KEY_SET_VALUE,
                None,
                &mut key,
                None,
            )
        };
        if status != ERROR_SUCCESS {
            return Err(to_error(status, "RegCreateKeyExW"));
        }
        let guard = KeyGuard(key);

        let name = wide(value_name);
        // A REG_SZ value is the UTF-16 code units including the final NUL;
        // `RegSetValueExW` takes the bytes and uses the slice length as
        // `cbdata`.
        let bytes: Vec<u8> = wide(command)
            .iter()
            .flat_map(|unit| unit.to_ne_bytes())
            .collect();

        // SAFETY: (1) `guard` owns a live `HKEY`; `name` and `bytes` are live
        // buffers that outlive the call. (2) The compiler cannot prove the
        // value name is NUL-terminated; `wide` appends the terminating 0.
        // (3) Aliasing or early drop would break it; neither happens in this
        // scope.
        let status = unsafe {
            RegSetValueExW(
                guard.0,
                windows::core::PCWSTR(name.as_ptr()),
                None,
                REG_SZ,
                Some(bytes.as_slice()),
            )
        };
        if status != ERROR_SUCCESS {
            return Err(to_error(status, "RegSetValueExW"));
        }
        Ok(())
    }

    /// Opens `HKCU\...\Run` for reading, or `None` when the key is missing.
    fn open_run_key() -> Result<Option<KeyGuard>, AudioError> {
        let subkey = wide(RUN_KEY_PATH);
        let mut key = HKEY::default();
        // SAFETY: (1) `subkey` is a live NUL-terminated UTF-16 buffer and
        // `key` is a valid out pointer. (2) The compiler cannot verify the
        // out pointer is written only on success; on any non-success status
        // the value is never read below. (3) The buffer outlives the call.
        let status = unsafe {
            RegOpenKeyExW(
                HKEY_CURRENT_USER,
                windows::core::PCWSTR(subkey.as_ptr()),
                None,
                KEY_QUERY_VALUE,
                &mut key,
            )
        };
        if status == ERROR_FILE_NOT_FOUND {
            return Ok(None);
        }
        if status != ERROR_SUCCESS {
            return Err(to_error(status, "RegOpenKeyExW"));
        }
        Ok(Some(KeyGuard(key)))
    }

    /// Removes `value_name` from `HKCU\...\Run`; a missing value is success.
    pub(super) fn delete_run_value(value_name: &str) -> Result<(), AudioError> {
        let subkey = wide(RUN_KEY_PATH);
        let mut key = HKEY::default();
        // SAFETY: (1) `subkey` is a live NUL-terminated UTF-16 buffer and
        // `key` is a valid out pointer. (2) The compiler cannot verify the
        // out pointer on failure; it is only used on `ERROR_SUCCESS`.
        // (3) The buffer outlives the call.
        let status = unsafe {
            RegOpenKeyExW(
                HKEY_CURRENT_USER,
                windows::core::PCWSTR(subkey.as_ptr()),
                None,
                KEY_SET_VALUE,
                &mut key,
            )
        };
        if status == ERROR_FILE_NOT_FOUND {
            return Ok(());
        }
        if status != ERROR_SUCCESS {
            return Err(to_error(status, "RegOpenKeyExW"));
        }
        let guard = KeyGuard(key);
        let name = wide(value_name);
        // SAFETY: (1) `guard` owns a live `HKEY`; `name` is a live
        // NUL-terminated UTF-16 buffer. (2) The compiler cannot check the
        // NUL terminator; `wide` appends it. (3) Neither buffer nor guard is
        // dropped before the call.
        let status = unsafe { RegDeleteValueW(guard.0, windows::core::PCWSTR(name.as_ptr())) };
        if status == ERROR_FILE_NOT_FOUND || status == ERROR_SUCCESS {
            return Ok(());
        }
        Err(to_error(status, "RegDeleteValueW"))
    }

    /// Reads `value_name` from `HKCU\...\Run`, if present.
    pub(super) fn read_run_value(value_name: &str) -> Result<Option<String>, AudioError> {
        let Some(guard) = open_run_key()? else {
            return Ok(None);
        };
        let name = wide(value_name);
        let mut value_type = REG_VALUE_TYPE::default();
        let mut byte_len: u32 = 0;

        // First call: query the size and type only.
        // SAFETY: (1) `guard` owns a live `HKEY`; `name` is a live
        // NUL-terminated UTF-16 buffer; `value_type` and `byte_len` are valid
        // out pointers. (2) The compiler cannot verify the two-pass protocol
        // (`lpdata = None` on the sizing pass); passing `None` for the data
        // pointer with a valid `lpcbdata` is the documented way to size the
        // value. (3) The buffers outlive both calls.
        let status = unsafe {
            RegQueryValueExW(
                guard.0,
                windows::core::PCWSTR(name.as_ptr()),
                None,
                Some(&mut value_type),
                None,
                Some(&mut byte_len),
            )
        };
        if status == ERROR_FILE_NOT_FOUND {
            return Ok(None);
        }
        if status != ERROR_SUCCESS {
            return Err(to_error(status, "RegQueryValueExW"));
        }
        if value_type != REG_SZ || byte_len == 0 {
            return Ok(None);
        }

        // Round the byte length up to a whole number of UTF-16 code units.
        let units = (byte_len as usize).div_ceil(2);
        let mut buffer = vec![0u16; units];
        let mut read_len = byte_len;
        // SAFETY: (1) `buffer` has exactly `read_len` bytes and is a valid
        // mutable out buffer; `read_len` is the size of that buffer.
        // (2) The compiler cannot check that the API writes at most
        // `read_len` bytes; that is the documented contract of `lpcbdata`.
        // (3) `buffer` outlives the call and is not aliased.
        let status = unsafe {
            RegQueryValueExW(
                guard.0,
                windows::core::PCWSTR(name.as_ptr()),
                None,
                Some(&mut value_type),
                Some(buffer.as_mut_ptr().cast::<u8>()),
                Some(&mut read_len),
            )
        };
        if status != ERROR_SUCCESS {
            return Err(to_error(status, "RegQueryValueExW"));
        }
        let used = (read_len as usize).div_ceil(2);
        let end = buffer.iter().position(|&unit| unit == 0).unwrap_or(used);
        Ok(Some(String::from_utf16_lossy(&buffer[..end])))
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
    clippy::unwrap_used
)]
mod tests {
    use super::{
        autostart_command, disable_autostart, enable_autostart, is_autostart_command,
        is_autostart_enabled, read_autostart_command, AUTOSTART_VALUE_NAME, MINIMIZED_FLAG,
        RUN_KEY_PATH,
    };

    #[test]
    fn registry_path_and_value_name_match_the_spec() {
        assert_eq!(
            RUN_KEY_PATH,
            r"Software\Microsoft\Windows\CurrentVersion\Run"
        );
        assert_eq!(AUTOSTART_VALUE_NAME, "RustMixer");
        assert_eq!(MINIMIZED_FLAG, "--minimized");
    }

    #[test]
    fn command_quotes_the_executable_and_appends_minimized() {
        assert_eq!(
            autostart_command(r"C:\Program Files\RustMixer\rustmixer.exe"),
            r#""C:\Program Files\RustMixer\rustmixer.exe" --minimized"#
        );
        assert_eq!(
            autostart_command(r"C:\RustMixer\rustmixer.exe"),
            r#""C:\RustMixer\rustmixer.exe" --minimized"#
        );
    }

    #[test]
    fn autostart_command_detection_rejects_partial_values() {
        assert!(is_autostart_command(
            r#""C:\RustMixer\rustmixer.exe" --minimized"#
        ));
        assert!(is_autostart_command(
            "  \"C:/RustMixer/rustmixer.exe\" --minimized  "
        ));
        assert!(!is_autostart_command(r#""C:\RustMixer\rustmixer.exe""#));
        assert!(!is_autostart_command("rustmixer.exe --minimized"));
        assert!(!is_autostart_command(""));
        assert!(!is_autostart_command("--minimized"));
        assert!(!is_autostart_command(
            r#""C:\RustMixer\rustmixer.exe" --normal"#
        ));
    }

    #[test]
    fn non_windows_hosts_treat_autostart_as_absent() {
        if cfg!(windows) {
            return;
        }
        assert!(read_autostart_command().expect("read").is_none());
        assert!(!is_autostart_enabled());
        enable_autostart(r"C:\RustMixer\rustmixer.exe").expect("enable");
        assert!(read_autostart_command().expect("read").is_none());
        disable_autostart().expect("disable");
    }
}
