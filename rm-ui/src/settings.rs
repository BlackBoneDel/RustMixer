//! Settings panel view-model and helpers (§0.6, §0.8, §0.11).
//!
//! The Settings overlay (`rm-ui/ui/components/settings_panel.slint`) edits the
//! active profile's user-facing settings:
//!
//! * UI theme (`Dark` / `Light` / `System` / `Custom` + `palette.toml` path);
//! * UI language (`en` / `es`, §6.4);
//! * view mode (`Full Column` / `Compact` / `Mini`, §0.6);
//! * backup thresholds (`auto_backup_on_close`, `max_age_days`, `max_files` —
//!   §0.8 "Umbral configurable en Settings UI");
//! * diagnostic WAV recording (§3.1 `AudioEngineConfig::diagnostic_wav`);
//! * global hotkey bindings (`HotkeyMap`);
//! * the saved-profiles list (`save-as` / switch).
//!
//! This module holds the pure helpers (choice names, bounds, label/row
//! builders); `AppState` owns the `&mut self` transitions and the persistence
//! (`save_profile` / `save_on_close`).

use crate::ui::{ProfileEntryModel, SettingRowModel, SettingsLabels};
use rm_config::types::{HotkeyMap, UiTheme, UiViewMode};

/// Default `palette.toml` file name used when the `Custom` theme has no path.
pub const DEFAULT_PALETTE_FILE: &str = "palette.toml";

/// Choice label of [`UiTheme::Dark`].
pub const THEME_DARK: &str = "Dark";
/// Choice label of [`UiTheme::Light`].
pub const THEME_LIGHT: &str = "Light";
/// Choice label of [`UiTheme::System`].
pub const THEME_SYSTEM: &str = "System";
/// Choice label of [`UiTheme::Custom`].
pub const THEME_CUSTOM: &str = "Custom";

/// The four theme choices in panel order.
pub const THEME_CHOICES: [&str; 4] = [THEME_DARK, THEME_LIGHT, THEME_SYSTEM, THEME_CUSTOM];

/// Choice name of [`UiViewMode::FullColumn`].
pub const VIEW_FULL: &str = "FullColumn";
/// Choice name of [`UiViewMode::Compact`].
pub const VIEW_COMPACT: &str = "Compact";
/// Choice name of [`UiViewMode::Mini`].
pub const VIEW_MINI: &str = "Mini";

/// Lower bound of `BackupConfig::max_age_days` accepted by the panel.
pub const BACKUP_DAYS_MIN: u32 = 1;
/// Upper bound of `BackupConfig::max_age_days` accepted by the panel.
pub const BACKUP_DAYS_MAX: u32 = 3_650;
/// Lower bound of `BackupConfig::max_files` accepted by the panel.
pub const BACKUP_FILES_MIN: u32 = 1;
/// Upper bound of `BackupConfig::max_files` accepted by the panel.
pub const BACKUP_FILES_MAX: u32 = 1_000;

/// Hotkey map key of `HotkeyMap::mute_monitor`.
pub const HOTKEY_MUTE_MONITOR: &str = "mute_monitor";
/// Hotkey map key of `HotkeyMap::mute_stream`.
pub const HOTKEY_MUTE_STREAM: &str = "mute_stream";
/// Hotkey map key of `HotkeyMap::toggle_mini_mode`.
pub const HOTKEY_TOGGLE_MINI_MODE: &str = "toggle_mini_mode";
/// Hotkey map key of `HotkeyMap::volume_up_monitor`.
pub const HOTKEY_VOLUME_UP_MONITOR: &str = "volume_up_monitor";
/// Hotkey map key of `HotkeyMap::volume_down_monitor`.
pub const HOTKEY_VOLUME_DOWN_MONITOR: &str = "volume_down_monitor";

/// Editable hotkey rows in panel order: `(map key, i18n key, English fallback)`.
pub const HOTKEY_ROWS: [(&str, &str, &str); 5] = [
    (HOTKEY_MUTE_MONITOR, "settings.hotkey-mute-monitor", "Mute monitor"),
    (HOTKEY_MUTE_STREAM, "settings.hotkey-mute-stream", "Mute stream"),
    (
        HOTKEY_TOGGLE_MINI_MODE,
        "settings.hotkey-toggle-mini-mode",
        "Mini mode",
    ),
    (
        HOTKEY_VOLUME_UP_MONITOR,
        "settings.hotkey-volume-up-monitor",
        "Monitor vol +",
    ),
    (
        HOTKEY_VOLUME_DOWN_MONITOR,
        "settings.hotkey-volume-down-monitor",
        "Monitor vol -",
    ),
];

/// Returns the panel choice label of `theme`.
#[must_use]
pub fn theme_label(theme: &UiTheme) -> &'static str {
    match theme {
        UiTheme::Dark => THEME_DARK,
        UiTheme::Light => THEME_LIGHT,
        UiTheme::System => THEME_SYSTEM,
        UiTheme::Custom { .. } => THEME_CUSTOM,
    }
}

/// Parses a theme choice label back into a [`UiTheme`].
///
/// `Custom` keeps `current_path` as the palette file; any unknown label
/// returns `None` so a malformed callback argument cannot change the theme.
#[must_use]
pub fn parse_theme_choice(label: &str, current_path: &str) -> Option<UiTheme> {
    match label {
        THEME_DARK => Some(UiTheme::Dark),
        THEME_LIGHT => Some(UiTheme::Light),
        THEME_SYSTEM => Some(UiTheme::System),
        THEME_CUSTOM => Some(UiTheme::Custom {
            palette_toml_path: current_path.to_owned(),
        }),
        _ => None,
    }
}

/// Returns the palette file path of a `Custom` theme, or `""` for the
/// built-in themes.
#[must_use]
pub fn theme_path(theme: &UiTheme) -> &str {
    match theme {
        UiTheme::Custom { palette_toml_path } => palette_toml_path.as_str(),
        UiTheme::Dark | UiTheme::Light | UiTheme::System => "",
    }
}

/// Returns the panel choice name of `mode` (`"FullColumn"` / `"Compact"` /
/// `"Mini"`).
#[must_use]
pub fn view_mode_name(mode: &UiViewMode) -> &'static str {
    match mode {
        UiViewMode::FullColumn => VIEW_FULL,
        UiViewMode::Compact => VIEW_COMPACT,
        UiViewMode::Mini => VIEW_MINI,
    }
}

/// Parses a view mode choice name back into a [`UiViewMode`].
#[must_use]
pub fn parse_view_mode(name: &str) -> Option<UiViewMode> {
    match name {
        VIEW_FULL => Some(UiViewMode::FullColumn),
        VIEW_COMPACT => Some(UiViewMode::Compact),
        VIEW_MINI => Some(UiViewMode::Mini),
        _ => None,
    }
}

/// Applies `delta` to `current` (the panel sends ±1 per button press) and
/// clamps the result to `min..=max`, saturating instead of wrapping.
#[must_use]
pub fn stepped_u32(current: u32, delta: i32, min: u32, max: u32) -> u32 {
    let next = if delta < 0 {
        current.saturating_sub(delta.unsigned_abs())
    } else {
        current.saturating_add(delta.unsigned_abs())
    };
    next.clamp(min, max)
}

/// Returns the binding text of `key` in `map`, or `""` when unbound.
#[must_use]
pub fn hotkey_binding<'a>(map: &'a HotkeyMap, key: &str) -> &'a str {
    let slot = match key {
        HOTKEY_MUTE_MONITOR => &map.mute_monitor,
        HOTKEY_MUTE_STREAM => &map.mute_stream,
        HOTKEY_TOGGLE_MINI_MODE => &map.toggle_mini_mode,
        HOTKEY_VOLUME_UP_MONITOR => &map.volume_up_monitor,
        HOTKEY_VOLUME_DOWN_MONITOR => &map.volume_down_monitor,
        _ => return "",
    };
    slot.as_deref().unwrap_or("")
}

/// Writes `binding` into the `key` slot of `map`.
///
/// An empty (or whitespace-only) string clears the binding; anything else is
/// stored trimmed. Returns `false` for an unknown key (nothing changes).
pub fn set_hotkey_binding(map: &mut HotkeyMap, key: &str, binding: &str) -> bool {
    let slot = match key {
        HOTKEY_MUTE_MONITOR => &mut map.mute_monitor,
        HOTKEY_MUTE_STREAM => &mut map.mute_stream,
        HOTKEY_TOGGLE_MINI_MODE => &mut map.toggle_mini_mode,
        HOTKEY_VOLUME_UP_MONITOR => &mut map.volume_up_monitor,
        HOTKEY_VOLUME_DOWN_MONITOR => &mut map.volume_down_monitor,
        _ => return false,
    };
    let trimmed = binding.trim();
    *slot = if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_owned())
    };
    true
}

/// Builds the translated labels of the Settings panel for `language`.
#[must_use]
pub fn settings_labels(language: &str) -> SettingsLabels {
    let tr = |key: &str, fallback: &str| crate::i18n::translate_or(language, key, fallback);
    SettingsLabels {
        title: tr("settings.title", "Settings").into(),
        theme: tr("settings.theme", "Theme").into(),
        theme_path: tr("settings.theme-path", "Palette file").into(),
        language: tr("settings.language", "Language").into(),
        view_mode: tr("settings.view-mode", "View").into(),
        backup: tr("settings.backup", "Backups").into(),
        backup_auto: tr("settings.backup-auto", "Auto-backup on close").into(),
        backup_days: tr("settings.backup-days", "Max age (days)").into(),
        backup_files: tr("settings.backup-files", "Max files").into(),
        diagnostics: tr("settings.diagnostics", "Diagnostics").into(),
        diagnostic_wav: tr("settings.diagnostic-wav", "Record diagnostic WAV").into(),
        hotkeys: tr("settings.hotkeys", "Hotkeys").into(),
        profiles: tr("settings.profiles", "Profiles").into(),
        profile_name: tr("settings.profile-name", "Profile name").into(),
        save: tr("settings.save", "Save").into(),
        reset: tr("settings.reset", "Reset").into(),
        close: tr("settings.close", "Close").into(),
    }
}

/// Builds the hotkey rows of the panel for `language`.
#[must_use]
pub fn hotkey_rows(language: &str, map: &HotkeyMap) -> Vec<SettingRowModel> {
    HOTKEY_ROWS
        .iter()
        .map(|(key, label_key, fallback)| SettingRowModel {
            key: (*key).into(),
            label: crate::i18n::translate_or(language, label_key, fallback).into(),
            value_text: hotkey_binding(map, key).into(),
        })
        .collect()
}

/// Builds the profiles list of the panel (`active` marks the loaded profile).
#[must_use]
pub fn profile_entries(names: &[String], active: &str) -> Vec<ProfileEntryModel> {
    names
        .iter()
        .map(|name| ProfileEntryModel {
            name: name.as_str().into(),
            active: name == active,
        })
        .collect()
}

#[cfg(test)]
// Test code relaxes the production lint policy for readability (§6.2 allows
// local `#[allow]` with a justification); tests use `expect` / `unwrap`
// (§4.1 permits them under `#[cfg(test)]`).
#[allow(
    clippy::arithmetic_side_effects,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::missing_docs_in_private_items,
    clippy::unwrap_used
)]
mod tests {
    use super::{
        hotkey_binding, hotkey_rows, parse_theme_choice, parse_view_mode, profile_entries,
        set_hotkey_binding, settings_labels, stepped_u32, theme_label, theme_path, view_mode_name,
        BACKUP_DAYS_MAX, BACKUP_DAYS_MIN, BACKUP_FILES_MAX, BACKUP_FILES_MIN, HOTKEY_MUTE_MONITOR,
        HOTKEY_ROWS, HOTKEY_VOLUME_DOWN_MONITOR, THEME_CHOICES, VIEW_COMPACT, VIEW_FULL, VIEW_MINI,
    };
    use rm_config::types::{HotkeyMap, UiTheme, UiViewMode};

    #[test]
    fn theme_choices_round_trip_through_their_labels() {
        assert_eq!(THEME_CHOICES.len(), 4);
        assert_eq!(theme_label(&UiTheme::Dark), "Dark");
        assert_eq!(theme_label(&UiTheme::Light), "Light");
        assert_eq!(theme_label(&UiTheme::System), "System");
        assert_eq!(theme_label(&UiTheme::Custom { palette_toml_path: "x.toml".to_owned() }), "Custom");
        for label in THEME_CHOICES {
            let parsed = parse_theme_choice(label, "ocean.toml").expect("choice");
            assert_eq!(theme_label(&parsed), label);
        }
        assert_eq!(
            parse_theme_choice("Custom", "ocean.toml"),
            Some(UiTheme::Custom { palette_toml_path: "ocean.toml".to_owned() })
        );
        assert_eq!(parse_theme_choice("Neon", "x"), None);
        assert_eq!(theme_path(&UiTheme::Custom { palette_toml_path: "ocean.toml".to_owned() }), "ocean.toml");
        assert_eq!(theme_path(&UiTheme::Dark), "");
    }

    #[test]
    fn view_mode_names_round_trip() {
        for (mode, name) in [
            (UiViewMode::FullColumn, VIEW_FULL),
            (UiViewMode::Compact, VIEW_COMPACT),
            (UiViewMode::Mini, VIEW_MINI),
        ] {
            assert_eq!(view_mode_name(&mode), name);
            assert_eq!(parse_view_mode(name), Some(mode));
        }
        assert_eq!(parse_view_mode("Huge"), None);
    }

    #[test]
    fn stepped_values_clamp_to_the_backup_bounds() {
        assert_eq!(stepped_u32(30, 1, BACKUP_DAYS_MIN, BACKUP_DAYS_MAX), 31);
        assert_eq!(stepped_u32(30, -1, BACKUP_DAYS_MIN, BACKUP_DAYS_MAX), 29);
        assert_eq!(stepped_u32(BACKUP_DAYS_MIN, -1, BACKUP_DAYS_MIN, BACKUP_DAYS_MAX), BACKUP_DAYS_MIN);
        assert_eq!(stepped_u32(BACKUP_DAYS_MAX, 5, BACKUP_DAYS_MIN, BACKUP_DAYS_MAX), BACKUP_DAYS_MAX);
        assert_eq!(stepped_u32(BACKUP_FILES_MIN, -7, BACKUP_FILES_MIN, BACKUP_FILES_MAX), BACKUP_FILES_MIN);
        assert_eq!(stepped_u32(BACKUP_FILES_MAX, 7, BACKUP_FILES_MIN, BACKUP_FILES_MAX), BACKUP_FILES_MAX);
        // Bounds are the documented defaults in ascending order.
        assert!(BACKUP_DAYS_MIN < BACKUP_DAYS_MAX);
        assert!(BACKUP_FILES_MIN < BACKUP_FILES_MAX);
    }

    #[test]
    fn hotkey_bindings_read_write_and_clear() {
        let mut map = HotkeyMap::default();
        assert_eq!(hotkey_binding(&map, HOTKEY_MUTE_MONITOR), "");
        assert!(set_hotkey_binding(&mut map, HOTKEY_MUTE_MONITOR, " Ctrl+Shift+M "));
        assert_eq!(map.mute_monitor.as_deref(), Some("Ctrl+Shift+M"));
        assert_eq!(hotkey_binding(&map, HOTKEY_MUTE_MONITOR), "Ctrl+Shift+M");
        assert!(!set_hotkey_binding(&mut map, "bogus", "Ctrl+A"));
        assert!(set_hotkey_binding(&mut map, HOTKEY_MUTE_MONITOR, "   "));
        assert_eq!(map.mute_monitor, None);
        assert_eq!(hotkey_binding(&map, "bogus"), "");

        let rows = hotkey_rows("en", &map);
        assert_eq!(rows.len(), HOTKEY_ROWS.len());
        assert_eq!(rows.len(), 5);
        assert_eq!(rows[4].key.as_str(), HOTKEY_VOLUME_DOWN_MONITOR);
        assert_eq!(rows[0].label.as_str(), "Mute monitor");
        assert_eq!(rows[0].value_text.as_str(), "");
        let es = hotkey_rows("es", &map);
        assert_eq!(es[0].label.as_str(), "Silenciar monitor");
    }

    #[test]
    fn profile_entries_flag_the_active_profile() {
        let names = vec!["Alpha".to_owned(), "Mid".to_owned(), "Zeta".to_owned()];
        let entries = profile_entries(&names, "Mid");
        assert_eq!(entries.len(), 3);
        assert!(entries.iter().any(|e| e.name.as_str() == "Mid" && e.active));
        assert!(entries.iter().filter(|e| e.active).count() == 1);
        assert!(entries.iter().filter(|e| !e.active).count() == 2);
        assert!(profile_entries(&[], "Default").is_empty());
    }

    #[test]
    fn settings_labels_are_translated_and_complete() {
        let en = settings_labels("en");
        assert_eq!(en.title.as_str(), "Settings");
        assert_eq!(en.backup_days.as_str(), "Max age (days)");
        assert_eq!(en.close.as_str(), "Close");
        let es = settings_labels("es");
        assert_eq!(es.title.as_str(), "Ajustes");
        assert_eq!(es.backup_days.as_str(), "Antigüedad máx. (días)");
        assert_eq!(es.close.as_str(), "Cerrar");
        // A non-string entry of the catalog would be ignored; every label uses
        // the i18n table for the requested language.
        assert_eq!(settings_labels("fr").title.as_str(), "Settings");
    }
}
