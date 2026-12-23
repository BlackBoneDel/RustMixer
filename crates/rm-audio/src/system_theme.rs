//! Windows app-theme preference (`UiTheme::System`, §0.6).
//!
//! `UiTheme::System` follows the Windows light/dark preference. The value lives
//! under the current user's registry:
//!
//! ```text
//! HKCU\Software\Microsoft\Windows\CurrentVersion\Themes\Personalize
//! Value: "AppsUseLightTheme" (REG_DWORD) — 0 = dark apps, non-zero = light
//! ```
//!
//! Reading it needs `RegOpenKeyExW` / `RegQueryValueExW` from the `windows`
//! crate, which are `unsafe`; §6.3 permits `unsafe` only in `rm-audio`. The UI
//! crate therefore asks this module (`rm_audio::system_theme_preference`) and
//! never touches the registry directly (same arrangement as
//! [`crate::autostart`]).
//!
//! On non-Windows hosts the preference is [`SystemTheme::Unknown`] and the
//! caller falls back to the documented `Dark` palette.

/// Registry key that stores the per-user personalization settings.
pub const PERSONALIZE_KEY_PATH: &str = r"Software\Microsoft\Windows\CurrentVersion\Themes\Personalize";

/// Registry value that reports whether applications use the light theme.
pub const APPS_USE_LIGHT_THEME_VALUE: &str = "AppsUseLightTheme";

/// Resolved Windows app-theme preference.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SystemTheme {
    /// Windows is configured to use dark app surfaces (`AppsUseLightTheme = 0`).
    Dark,
    /// Windows is configured to use light app surfaces (`AppsUseLightTheme != 0`).
    Light,
    /// The preference could not be read (non-Windows host, missing key or
    /// value, or a registry type other than `REG_DWORD`).
    Unknown,
}

/// Interprets the raw `REG_DWORD` value of [`APPS_USE_LIGHT_THEME_VALUE`].
///
/// Windows writes `0` for dark and `1` for light; any other non-zero value is
/// treated as light, matching the documented "non-zero means light" contract.
#[must_use]
pub const fn interpret_dword(raw: u32) -> bool {
    raw != 0
}

/// Reads [`APPS_USE_LIGHT_THEME_VALUE`] from the current user's registry.
///
/// Returns `Some(true)` when applications use the light theme, `Some(false)`
/// when they use the dark theme, and `None` when the value is missing, has a
/// different type, or the registry cannot be opened (the caller then keeps the
/// `Dark` default).
#[must_use]
pub fn apps_use_light_theme() -> Option<bool> {
    #[cfg(windows)]
    {
        windows_impl::read_apps_use_light_theme()
    }
    #[cfg(not(windows))]
    {
        None
    }
}

/// Maps the result of reading `AppsUseLightTheme` onto a [`SystemTheme`].
///
/// `None` (value missing or unreadable) is [`SystemTheme::Unknown`] so the
/// caller falls back to the documented `Dark` palette.
#[must_use]
pub fn system_theme_from_preference(light: Option<bool>) -> SystemTheme {
    match light {
        Some(true) => SystemTheme::Light,
        Some(false) => SystemTheme::Dark,
        None => SystemTheme::Unknown,
    }
}

/// Resolves the Windows app-theme preference from [`apps_use_light_theme`].
#[must_use]
pub fn system_theme_preference() -> SystemTheme {
    system_theme_from_preference(apps_use_light_theme())
}

/// Interprets one `RegQueryValueExW` outcome for `AppsUseLightTheme`.
///
/// `query_succeeded` is `status == ERROR_SUCCESS` and `is_dword` is
/// `value_type == REG_DWORD`; anything else yields `None` (unknown), never a
/// guessed dark/light answer.
#[must_use]
pub fn interpret_query(query_succeeded: bool, is_dword: bool, raw: u32) -> Option<bool> {
    if !query_succeeded || !is_dword {
        return None;
    }
    Some(interpret_dword(raw))
}

#[cfg(windows)]
mod windows_impl {
    //! Thin `advapi32` registry wrappers (the only `unsafe` in this module).

    use super::{APPS_USE_LIGHT_THEME_VALUE, PERSONALIZE_KEY_PATH};
    use windows::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_SUCCESS};
    use windows::Win32::System::Registry::{
        RegCloseKey, RegOpenKeyExW, RegQueryValueExW, HKEY, HKEY_CURRENT_USER, KEY_QUERY_VALUE,
        REG_DWORD, REG_VALUE_TYPE,
    };

    /// Owns an open registry key and closes it on drop (§6.3 RAII rule).
    struct KeyGuard(HKEY);

    impl Drop for KeyGuard {
        fn drop(&mut self) {
            if !self.0.is_invalid() {
                // SAFETY: (1) `self.0` is a key opened by `RegOpenKeyExW` in
                // this module and no other owner exists. (2) The compiler
                // cannot see that the handle is closed exactly once;
                // `Drop::drop` runs once per guard. (3) Use-after-close cannot
                // happen because the guard is never copied or cloned.
                let _ = unsafe { RegCloseKey(self.0) };
            }
        }
    }

    /// Converts a Rust string into a NUL-terminated UTF-16 buffer.
    fn wide(text: &str) -> Vec<u16> {
        text.encode_utf16().chain(std::iter::once(0)).collect()
    }

    /// Opens `HKCU\...\Personalize` for reading, or `None` when the key is
    /// missing.
    fn open_personalize_key() -> Option<KeyGuard> {
        let subkey = wide(PERSONALIZE_KEY_PATH);
        let mut key = HKEY::default();
        // SAFETY: (1) `subkey` is a live NUL-terminated UTF-16 buffer that
        // outlives the call and `key` is a valid out pointer for one `HKEY`.
        // (2) The compiler cannot prove the buffer is NUL-terminated (the
        // `wide` helper appends the terminator) nor that the handle is closed;
        // it is wrapped in `KeyGuard` immediately below. (3) Aliasing or early
        // drop would break it; neither happens in this scope.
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
            return None;
        }
        if status != ERROR_SUCCESS {
            tracing::debug!(code = status.0, "Personalize registry key unreadable");
            return None;
        }
        Some(KeyGuard(key))
    }

    /// Reads `AppsUseLightTheme` as a `REG_DWORD`.
    pub(super) fn read_apps_use_light_theme() -> Option<bool> {
        let guard = open_personalize_key()?;
        let name = wide(APPS_USE_LIGHT_THEME_VALUE);
        let mut value_type = REG_VALUE_TYPE::default();
        let mut data: u32 = 0;
        let mut byte_len = u32::try_from(std::mem::size_of::<u32>()).unwrap_or(0);

        // SAFETY: (1) `guard` owns a live `HKEY`; `name` is a live
        // NUL-terminated UTF-16 buffer; `value_type`, `data` and `byte_len`
        // are valid out pointers and `data` is exactly four bytes with
        // `byte_len` set to that size, which is the documented `lpcbData`
        // contract. (2) The compiler cannot verify the buffers outlive the
        // call or that the API writes at most `byte_len` bytes. (3) Aliasing
        // or early drop would break it; none happens in this scope.
        let status = unsafe {
            RegQueryValueExW(
                guard.0,
                windows::core::PCWSTR(name.as_ptr()),
                None,
                Some(&mut value_type),
                Some(std::ptr::from_mut(&mut data).cast::<u8>()),
                Some(&mut byte_len),
            )
        };
        super::interpret_query(status == ERROR_SUCCESS, value_type == REG_DWORD, data)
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
        apps_use_light_theme, interpret_dword, interpret_query, system_theme_from_preference,
        system_theme_preference, SystemTheme, APPS_USE_LIGHT_THEME_VALUE, PERSONALIZE_KEY_PATH,
    };

    #[test]
    fn registry_paths_match_the_windows_personalize_key() {
        assert_eq!(
            PERSONALIZE_KEY_PATH,
            r"Software\Microsoft\Windows\CurrentVersion\Themes\Personalize"
        );
        assert_eq!(APPS_USE_LIGHT_THEME_VALUE, "AppsUseLightTheme");
    }

    #[test]
    fn dword_zero_is_dark_and_any_non_zero_is_light() {
        assert!(!interpret_dword(0));
        assert!(interpret_dword(1));
        assert!(interpret_dword(2));
        assert!(interpret_dword(u32::MAX));
    }

    #[test]
    fn non_windows_hosts_report_an_unknown_preference() {
        if cfg!(windows) {
            return;
        }
        assert_eq!(apps_use_light_theme(), None);
        assert_eq!(system_theme_preference(), SystemTheme::Unknown);
    }

    #[test]
    fn preference_maps_to_the_three_variants() {
        assert_eq!(
            system_theme_from_preference(Some(true)),
            SystemTheme::Light
        );
        assert_eq!(
            system_theme_from_preference(Some(false)),
            SystemTheme::Dark
        );
        assert_eq!(system_theme_from_preference(None), SystemTheme::Unknown);
        // The live function agrees with the mapping on this host.
        assert_eq!(
            system_theme_preference(),
            system_theme_from_preference(apps_use_light_theme())
        );
    }

    #[test]
    fn a_failed_or_odd_typed_query_is_unknown_not_dark() {
        assert_eq!(interpret_query(true, true, 1), Some(true));
        assert_eq!(interpret_query(true, true, 0), Some(false));
        // Value missing / access denied.
        assert_eq!(interpret_query(false, true, 0), None);
        // Value present but not REG_DWORD (e.g. REG_SZ).
        assert_eq!(interpret_query(true, false, 1), None);
        assert_eq!(interpret_query(false, false, 0), None);
    }
}
