//! Themes and view modes of the Slint window (§0.6, §3.3).
//!
//! §0.6 fixes four themes — `Dark` (default), `Light`, `System` and `Custom`
//! (`palette.toml`) — and three view modes — `Full Column`, `Compact`, `Mini`.
//! This module resolves the profile's [`UiTheme`] / [`UiViewMode`] into the
//! concrete values the window consumes:
//!
//! * [`ThemePalette`] with the same 12 colour tokens the `.slint` themes
//!   define (`bg`, `surface`, `surface-raised`, `border`, `text`, `text-muted`,
//!   `accent`, `meter-track`, `meter-ok`, `meter-warn`, `meter-hot`, `clip`,
//!   `error`), published to the window as `rgb_to_u32`-encoded colours after
//!   the `ThemeDark`/`ThemeLight` defaults;
//! * [`ViewModeLayout`] with the window geometry each mode uses (`Mini` shows
//!   only the master buses);
//! * [`load_custom_palette`] parses a `palette.toml` file (colour tokens as
//!   `#rrggbb` / `#aarrggbb`), falling back to the built-in palette when the
//!   file is missing or invalid.
//!
//! `System` follows the Windows light/dark preference through
//! `rm_audio::system_theme_preference()` (the registry reader lives in
//! `rm-audio`, which owns every `unsafe` block of the workspace, §6.3). When
//! the preference cannot be read (non-Windows host, missing registry value)
//! it resolves to `Dark`, the documented default.

use rm_config::types::{UiTheme, UiViewMode};
use serde::Deserialize;
use std::path::Path;

/// The 12 colour tokens shared by `themes/dark.slint` and `themes/light.slint`.
///
/// Every token is stored as `0xAARRGGBB` (opaque: `0xFF......`) so the values
/// can be handed straight to Slint's `Color::from_argb_encoded`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ThemePalette {
    /// Window background.
    pub bg: u32,
    /// Card background.
    pub surface: u32,
    /// Raised surface (DSP panel).
    pub surface_raised: u32,
    /// Borders and separators.
    pub border: u32,
    /// Primary text.
    pub text: u32,
    /// Secondary text.
    pub text_muted: u32,
    /// Accent (faders, selected bus).
    pub accent: u32,
    /// VU meter track.
    pub meter_track: u32,
    /// VU meter zone below -3 dBFS.
    pub meter_ok: u32,
    /// VU meter zone from -3 dBFS to -1 dBFS.
    pub meter_warn: u32,
    /// VU meter zone from -1 dBFS up.
    pub meter_hot: u32,
    /// Clip indicator.
    pub clip: u32,
    /// Error/badge colour.
    pub error: u32,
}

impl ThemePalette {
    /// Dark palette (`themes/dark.slint`, the default).
    #[must_use]
    pub const fn dark() -> Self {
        Self {
            bg: 0xff1e1e2e,
            surface: 0xff2a2a3c,
            surface_raised: 0xff313244,
            border: 0xff45475a,
            text: 0xffcdd6f4,
            text_muted: 0xffa6adc8,
            accent: 0xff61afef,
            meter_track: 0xff181825,
            meter_ok: 0xffa6e3a1,
            meter_warn: 0xfff9e2af,
            meter_hot: 0xfff38ba8,
            clip: 0xfff38ba8,
            error: 0xfff38ba8,
        }
    }

    /// Light palette (`themes/light.slint`).
    #[must_use]
    pub const fn light() -> Self {
        Self {
            bg: 0xffeff1f5,
            surface: 0xffe6e9ef,
            surface_raised: 0xffdce0e8,
            border: 0xffbcc0cc,
            text: 0xff4c4f69,
            text_muted: 0xff6c6f85,
            accent: 0xff1e66f5,
            meter_track: 0xffccd0da,
            meter_ok: 0xff40a02b,
            meter_warn: 0xffdf8e1d,
            meter_hot: 0xffd20f39,
            clip: 0xffd20f39,
            error: 0xffd20f39,
        }
    }
}

/// Wire format of `palette.toml` (all keys optional; missing keys keep the
/// dark palette value). Every field is an `Option`, so [`Default`] is the empty
/// file.
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct PaletteFile {
    /// Window background (`#rrggbb` or `#aarrggbb`).
    bg: Option<String>,
    /// Card background.
    surface: Option<String>,
    /// Raised surface.
    surface_raised: Option<String>,
    /// Borders.
    border: Option<String>,
    /// Primary text.
    text: Option<String>,
    /// Secondary text.
    text_muted: Option<String>,
    /// Accent.
    accent: Option<String>,
    /// Meter track.
    meter_track: Option<String>,
    /// Meter zone below -3 dBFS.
    meter_ok: Option<String>,
    /// Meter zone -3..-1 dBFS.
    meter_warn: Option<String>,
    /// Meter zone above -1 dBFS.
    meter_hot: Option<String>,
    /// Clip indicator.
    clip: Option<String>,
    /// Error colour.
    error: Option<String>,
}

/// Parses a `#rrggbb` or `#aarrggbb` colour literal into `0xAARRGGBB`.
///
/// The leading `#` is optional; any other format returns `None` so the caller
/// keeps the default token instead of showing a wrong colour.
#[must_use]
pub fn parse_hex_color(text: &str) -> Option<u32> {
    let digits = text.trim().strip_prefix('#').unwrap_or(text.trim());
    match digits.len() {
        6 => u32::from_str_radix(digits, 16)
            .ok()
            .map(|rgb| 0xff00_0000 | rgb),
        8 => u32::from_str_radix(digits, 16).ok(),
        _ => None,
    }
}

/// Parses `palette.toml` text into a palette, starting from [`ThemePalette::dark`].
///
/// Invalid TOML or invalid colour literals log a warning and keep the dark
/// palette value for the affected token; a partially valid file applies its
/// valid keys.
///
/// # Errors
///
/// Returns the `toml` error when the text is not valid TOML for the palette
/// shape (wrong value types, syntax errors).
pub fn parse_palette(text: &str) -> Result<ThemePalette, toml::de::Error> {
    let file: PaletteFile = toml::from_str(text)?;
    let mut palette = ThemePalette::dark();
    let apply = |slot: &mut u32, value: &Option<String>, name: &str| {
        if let Some(text) = value {
            match parse_hex_color(text) {
                Some(color) => *slot = color,
                None => tracing::warn!(
                    token = name,
                    value = text,
                    "invalid palette colour; keeping default"
                ),
            }
        }
    };
    apply(&mut palette.bg, &file.bg, "bg");
    apply(&mut palette.surface, &file.surface, "surface");
    apply(
        &mut palette.surface_raised,
        &file.surface_raised,
        "surface_raised",
    );
    apply(&mut palette.border, &file.border, "border");
    apply(&mut palette.text, &file.text, "text");
    apply(&mut palette.text_muted, &file.text_muted, "text_muted");
    apply(&mut palette.accent, &file.accent, "accent");
    apply(&mut palette.meter_track, &file.meter_track, "meter_track");
    apply(&mut palette.meter_ok, &file.meter_ok, "meter_ok");
    apply(&mut palette.meter_warn, &file.meter_warn, "meter_warn");
    apply(&mut palette.meter_hot, &file.meter_hot, "meter_hot");
    apply(&mut palette.clip, &file.clip, "clip");
    apply(&mut palette.error, &file.error, "error");
    Ok(palette)
}

/// Loads `palette.toml` from `path`; any error falls back to [`ThemePalette::dark`].
#[must_use]
pub fn load_custom_palette(path: &Path) -> ThemePalette {
    match std::fs::read_to_string(path) {
        Ok(text) => match parse_palette(&text) {
            Ok(palette) => palette,
            Err(error) => {
                tracing::warn!(%error, path = %path.display(), "invalid palette.toml; using the dark palette");
                ThemePalette::dark()
            },
        },
        Err(error) => {
            tracing::warn!(%error, path = %path.display(), "palette.toml unreadable; using the dark palette");
            ThemePalette::dark()
        },
    }
}

/// Maps a Windows app-theme preference onto its built-in palette (§0.6).
///
/// `Light` selects the light palette; `Dark` and `Unknown` (the preference
/// could not be read) keep the dark palette, the documented default.
#[must_use]
pub fn palette_for_system_theme(preference: rm_audio::SystemTheme) -> ThemePalette {
    match preference {
        rm_audio::SystemTheme::Light => ThemePalette::light(),
        rm_audio::SystemTheme::Dark | rm_audio::SystemTheme::Unknown => ThemePalette::dark(),
    }
}

/// Resolves the profile theme into the palette the window should show.
///
/// Custom paths are resolved relative to `profile_dir` when they are not
/// absolute; `System` queries the Windows app-theme preference through
/// `rm_audio::system_theme_preference()` and falls back to `Dark` when it
/// cannot be read (see the module docs).
#[must_use]
pub fn resolve_palette(theme: &UiTheme, profile_dir: &Path) -> ThemePalette {
    match theme {
        UiTheme::Dark => ThemePalette::dark(),
        UiTheme::Light => ThemePalette::light(),
        UiTheme::System => {
            let preference = rm_audio::system_theme_preference();
            tracing::debug!(
                ?preference,
                "System theme resolved from the Windows app-theme preference"
            );
            palette_for_system_theme(preference)
        },
        UiTheme::Custom { palette_toml_path } => {
            let path = Path::new(palette_toml_path);
            let resolved = if path.is_absolute() {
                path.to_path_buf()
            } else {
                profile_dir.join(path)
            };
            load_custom_palette(&resolved)
        },
    }
}

/// Window geometry for one view mode (§0.6).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ViewModeLayout {
    /// Window width in logical pixels.
    pub width: i32,
    /// Window height in logical pixels.
    pub height: i32,
    /// `true` when the channel strip row is shown (`FullColumn`, `Compact`).
    pub show_channels: bool,
    /// `true` when the Master Bus panels are shown (all modes).
    pub show_masters: bool,
    /// `true` when the DSP/soundboard/chat/plugin bars are shown.
    pub show_toolbars: bool,
}

/// Resolves the profile view mode into the window layout (§0.6).
///
/// `Mini` shows only the master VU meters and bus volumes: the channel strip
/// row and the toolbars are hidden.
#[must_use]
pub fn view_mode_layout(mode: &UiViewMode) -> ViewModeLayout {
    match mode {
        UiViewMode::FullColumn => ViewModeLayout {
            width: 820,
            height: 420,
            show_channels: true,
            show_masters: true,
            show_toolbars: true,
        },
        UiViewMode::Compact => ViewModeLayout {
            width: 640,
            height: 320,
            show_channels: true,
            show_masters: true,
            show_toolbars: false,
        },
        UiViewMode::Mini => ViewModeLayout {
            width: 400,
            height: 160,
            show_channels: false,
            show_masters: true,
            show_toolbars: false,
        },
    }
}

/// Returns the next view mode in the cycle `FullColumn → Compact → Mini → FullColumn`.
// §6.2 exception: read by the unit tests and by the Slint handlers,
// which `cargo clippy` does not analyse.
#[allow(dead_code)]
#[must_use]
pub fn next_view_mode(mode: &UiViewMode) -> UiViewMode {
    match mode {
        UiViewMode::FullColumn => UiViewMode::Compact,
        UiViewMode::Compact => UiViewMode::Mini,
        UiViewMode::Mini => UiViewMode::FullColumn,
    }
}

#[cfg(test)]
// Test code relaxes the production lint policy for readability (§6.2 allows
// local `#[allow]` with a justification); tests use `expect` / `unwrap`
// (§4.1 permits them under `#[cfg(test)]`).
#[allow(
    clippy::expect_used,
    clippy::missing_docs_in_private_items,
    clippy::unwrap_used
)]
mod tests {
    use super::{
        load_custom_palette, next_view_mode, palette_for_system_theme, parse_hex_color,
        parse_palette, resolve_palette, view_mode_layout, ThemePalette,
    };
    use rm_config::types::{UiTheme, UiViewMode};
    use std::path::Path;

    #[test]
    fn built_in_palettes_match_the_slint_theme_files() {
        let dark = ThemePalette::dark();
        assert_eq!(dark.bg, 0xff1e1e2e);
        assert_eq!(dark.surface, 0xff2a2a3c);
        assert_eq!(dark.accent, 0xff61afef);
        assert_eq!(dark.error, 0xfff38ba8);
        let light = ThemePalette::light();
        assert_eq!(light.bg, 0xffeff1f5);
        assert_eq!(light.surface, 0xffe6e9ef);
        assert_eq!(light.accent, 0xff1e66f5);
        assert_ne!(dark.bg, light.bg);
        // Every token is opaque (alpha byte 0xFF).
        for token in [
            dark.bg,
            dark.surface,
            dark.surface_raised,
            dark.border,
            dark.text,
            dark.text_muted,
            dark.accent,
            dark.meter_track,
            dark.meter_ok,
            dark.meter_warn,
            dark.meter_hot,
            dark.clip,
            dark.error,
        ] {
            assert_eq!(token >> 24, 0xff);
        }
    }

    #[test]
    fn hex_colour_parsing_accepts_rgb_and_argb() {
        assert_eq!(parse_hex_color("#61afef"), Some(0xff61afef));
        assert_eq!(parse_hex_color("61afef"), Some(0xff61afef));
        assert_eq!(parse_hex_color("#80112233"), Some(0x80112233));
        assert_eq!(parse_hex_color(""), None);
        assert_eq!(parse_hex_color("#12345"), None);
        assert_eq!(parse_hex_color("#zzzzzz"), None);
    }

    #[test]
    fn custom_palette_overrides_only_the_listed_tokens() {
        let palette =
            parse_palette("bg = \"#010203\"\naccent = \"#aabbcc\"\nmeter_hot = \"#01020304\"\n")
                .expect("palette");
        assert_eq!(palette.bg, 0xff010203);
        assert_eq!(palette.accent, 0xffaabbcc);
        assert_eq!(palette.meter_hot, 0x01020304);
        // Unlisted tokens keep the dark defaults.
        assert_eq!(palette.surface, ThemePalette::dark().surface);
        assert_eq!(palette.error, ThemePalette::dark().error);
        // An invalid colour literal keeps the default for that token only.
        let partial =
            parse_palette("bg = \"not-a-colour\"\ntext = \"#ffffff\"\n").expect("palette");
        assert_eq!(partial.bg, ThemePalette::dark().bg);
        assert_eq!(partial.text, 0xffffffff);
        // Broken TOML is an error.
        assert!(parse_palette("bg = [").is_err());
    }

    #[test]
    fn theme_resolution_covers_all_four_variants() {
        let dir = Path::new("/tmp/rm-theme-unused");
        assert_eq!(resolve_palette(&UiTheme::Dark, dir), ThemePalette::dark());
        assert_eq!(resolve_palette(&UiTheme::Light, dir), ThemePalette::light());
        // `System` follows the Windows app-theme preference; on hosts that
        // cannot read it (non-Windows, key missing) that is the dark palette.
        assert_eq!(
            resolve_palette(&UiTheme::System, dir),
            palette_for_system_theme(rm_audio::system_theme_preference())
        );

        // Custom palette loaded from a file next to the profile.
        let root = std::env::temp_dir().join(format!(
            "rm-theme-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos())
        ));
        std::fs::create_dir_all(&root).expect("temp dir");
        std::fs::write(
            root.join("ocean.toml"),
            "bg = \"#001122\"\naccent = \"#00ffaa\"\n",
        )
        .expect("write palette");
        let custom = resolve_palette(
            &UiTheme::Custom {
                palette_toml_path: "ocean.toml".to_owned(),
            },
            &root,
        );
        assert_eq!(custom.bg, 0xff001122);
        assert_eq!(custom.accent, 0xff00ffaa);
        // A missing custom file falls back to dark instead of failing.
        let missing = resolve_palette(
            &UiTheme::Custom {
                palette_toml_path: "missing.toml".to_owned(),
            },
            &root,
        );
        assert_eq!(missing, ThemePalette::dark());
        assert_eq!(
            load_custom_palette(&root.join("missing.toml")),
            ThemePalette::dark()
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn system_theme_preference_selects_light_or_falls_back_to_dark() {
        assert_eq!(
            palette_for_system_theme(rm_audio::SystemTheme::Light),
            ThemePalette::light()
        );
        assert_eq!(
            palette_for_system_theme(rm_audio::SystemTheme::Dark),
            ThemePalette::dark()
        );
        assert_eq!(
            palette_for_system_theme(rm_audio::SystemTheme::Unknown),
            ThemePalette::dark()
        );
        // `resolve_palette(System)` agrees with whatever this host reports.
        let expected = palette_for_system_theme(rm_audio::system_theme_preference());
        assert_eq!(
            resolve_palette(&UiTheme::System, Path::new("/tmp/rm-theme-unused")),
            expected
        );
        if !cfg!(windows) {
            // Non-Windows hosts cannot read the registry: documented dark.
            assert_eq!(
                rm_audio::system_theme_preference(),
                rm_audio::SystemTheme::Unknown
            );
            assert_eq!(
                resolve_palette(&UiTheme::System, Path::new("/tmp/rm-theme-unused")),
                ThemePalette::dark()
            );
        }
    }

    #[test]
    fn view_modes_define_geometry_and_mini_hides_channels() {
        let full = view_mode_layout(&UiViewMode::FullColumn);
        assert_eq!((full.width, full.height), (820, 420));
        assert!(full.show_channels && full.show_masters && full.show_toolbars);

        let compact = view_mode_layout(&UiViewMode::Compact);
        assert_eq!((compact.width, compact.height), (640, 320));
        assert!(compact.show_channels && compact.show_masters && !compact.show_toolbars);

        let mini = view_mode_layout(&UiViewMode::Mini);
        assert_eq!((mini.width, mini.height), (400, 160));
        assert!(!mini.show_channels);
        assert!(mini.show_masters);
        assert!(!mini.show_toolbars);
        assert_ne!(full.width, mini.width);
    }

    #[test]
    fn view_mode_cycle_visits_every_mode_and_wraps() {
        let mut mode = UiViewMode::FullColumn;
        mode = next_view_mode(&mode);
        assert_eq!(mode, UiViewMode::Compact);
        mode = next_view_mode(&mode);
        assert_eq!(mode, UiViewMode::Mini);
        mode = next_view_mode(&mode);
        assert_eq!(mode, UiViewMode::FullColumn);
    }
}
