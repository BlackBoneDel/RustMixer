//! Bridge between the UI and `rm-config` persistence (§0.8, §10 Steps 3 and 9).
//!
//! The baseline loads and saves the active profile directly through
//! [`crate::app::AppState`]; this module gathers the profile-level helpers the
//! UI needs (locale selection, theme selection, hotkey parsing) so that the
//! Slint layer never touches `rm-config` internals.

use rm_config::types::{AppProfile, RustMixerPaths, UiTheme, UiViewMode};
use rm_config::{list_profiles, load_or_default, ConfigError};

/// Language used when the profile holds an unsupported or malformed tag.
pub const DEFAULT_LANGUAGE: &str = "en";

/// BCP-47 tags the UI ships translations for (`rm-ui/ui/i18n/*.toml`).
pub const SUPPORTED_LANGUAGES: [&str; 2] = ["en", "es"];

/// Returns the language the UI should use for `profile`.
///
/// The default is `"en"` (§11.4 resolution). Unsupported tags fall back to
/// `"en"` instead of failing, so a profile edited by hand can never prevent the
/// window from opening.
#[must_use]
pub fn effective_language(profile: &AppProfile) -> &'static str {
    let tag = profile.ui_language.as_str();
    SUPPORTED_LANGUAGES
        .iter()
        .copied()
        .find(|supported| *supported == tag)
        .unwrap_or(DEFAULT_LANGUAGE)
}

/// Returns the theme selected in `profile`.
// §6.2 exception: read by the unit tests and by the Slint handlers,
// which `cargo clippy` does not analyse.
#[allow(dead_code)]
#[must_use]
pub fn effective_theme(profile: &AppProfile) -> &UiTheme {
    &profile.ui_theme
}

/// Returns the view mode selected in `profile`.
// §6.2 exception: read by the unit tests and by the Slint handlers,
// which `cargo clippy` does not analyse.
#[allow(dead_code)]
#[must_use]
pub fn effective_view_mode(profile: &AppProfile) -> &UiViewMode {
    &profile.ui_view_mode
}

/// Lists the profile names available under `paths`, tolerating a missing
/// `profiles` directory.
#[must_use]
pub fn available_profiles(paths: &RustMixerPaths) -> Vec<String> {
    match list_profiles(paths) {
        Ok(names) => names,
        Err(error) => {
            tracing::warn!(%error, "failed to list profiles");
            Vec::new()
        },
    }
}

/// Loads `name` from `paths`, falling back to a default profile in memory.
///
/// # Errors
///
/// Returns [`ConfigError`] when the profile exists but cannot be parsed.
// §6.2 exception: read by the unit tests and by the Slint handlers,
// which `cargo clippy` does not analyse.
#[allow(dead_code)]
pub fn load_profile_or_default(
    paths: &RustMixerPaths,
    name: &str,
) -> Result<AppProfile, ConfigError> {
    load_or_default(paths, name)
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
    use super::{available_profiles, effective_language, effective_theme, effective_view_mode};
    use rm_config::types::{AppProfile, RustMixerPaths, UiTheme, UiViewMode};

    #[test]
    fn default_language_is_english() {
        let profile = AppProfile::default();
        assert_eq!(profile.ui_language, "en");
        assert_eq!(effective_language(&profile), "en");
    }

    #[test]
    fn spanish_is_supported_and_unknown_tags_fall_back_to_english() {
        let spanish = AppProfile {
            ui_language: "es".to_owned(),
            ..AppProfile::default()
        };
        assert_eq!(effective_language(&spanish), "es");

        let unknown = AppProfile {
            ui_language: "fr-FR".to_owned(),
            ..AppProfile::default()
        };
        assert_eq!(effective_language(&unknown), "en");
    }

    #[test]
    fn theme_and_view_mode_are_read_from_the_profile() {
        let profile = AppProfile {
            ui_theme: UiTheme::Light,
            ui_view_mode: UiViewMode::Mini,
            ..AppProfile::default()
        };
        assert_eq!(*effective_theme(&profile), UiTheme::Light);
        assert_eq!(*effective_view_mode(&profile), UiViewMode::Mini);
    }

    #[test]
    fn listing_profiles_tolerates_a_missing_directory() {
        let root = std::env::temp_dir().join(format!(
            "rm-ui-config-bridge-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos())
        ));
        let paths = RustMixerPaths::under(&root);
        assert!(available_profiles(&paths).is_empty());
        let _ = std::fs::remove_dir_all(&root);
    }
}
