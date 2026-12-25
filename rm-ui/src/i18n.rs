//! UI translations loaded from `rm-ui/ui/i18n/{en,es}.toml` (§0.6, §6.4, §11.4).
//!
//! The TOML files ship inside the binary (`include_str!`), so the UI has no
//! runtime file dependency: the same catalogs work from the repository and
//! from an installed build. Section/key pairs mirror the identifiers in the
//! `.slint` files (`bus.monitor`, `channel.pending`, ...).
//!
//! Lookup rules:
//!
//! * the requested language catalog is consulted first;
//! * a missing key falls back to the English reference catalog;
//! * a key missing from both returns `None` and the caller keeps its built-in
//!   default, so a truncated translation file can never blank a label.

use std::collections::BTreeMap;
use std::sync::OnceLock;

/// English reference catalog (the default language, §11.4).
pub const EN_TOML: &str = include_str!("../ui/i18n/en.toml");

/// Spanish catalog.
pub const ES_TOML: &str = include_str!("../ui/i18n/es.toml");

/// One parsed catalog: `"section.key"` → translated string.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Catalog {
    /// Flattened `section.key` → value map.
    entries: BTreeMap<String, String>,
}

/// The two catalogs loaded once for the process lifetime.
#[derive(Debug)]
struct Catalogs {
    /// English reference catalog.
    en: Catalog,
    /// Spanish catalog.
    es: Catalog,
}

/// Parses one TOML catalog text into [`Catalog`].
///
/// Expected shape: top-level tables of string values
/// (`[bus] monitor = "Monitor Bus"`). Non-string values are skipped with a
/// warning rather than failing the whole file.
#[must_use]
pub fn parse_catalog(text: &str) -> Catalog {
    let mut entries = BTreeMap::new();
    let Ok(root) = text.parse::<toml::Table>() else {
        tracing::warn!("translation catalog is not valid TOML; ignoring it");
        return Catalog { entries };
    };
    for (section, table) in root {
        let Some(table) = table.as_table() else {
            continue;
        };
        for (key, value) in table {
            let Some(text) = value.as_str() else {
                tracing::warn!(section, key, "translation value is not a string; skipped");
                continue;
            };
            entries.insert(format!("{section}.{key}"), text.to_owned());
        }
    }
    Catalog { entries }
}

/// Returns the parsed en/es catalogs, parsing them once on first use.
fn catalogs() -> &'static Catalogs {
    static CATALOGS: OnceLock<Catalogs> = OnceLock::new();
    CATALOGS.get_or_init(|| Catalogs {
        en: parse_catalog(EN_TOML),
        es: parse_catalog(ES_TOML),
    })
}

/// Returns the catalog for a supported BCP-47 tag (`"en"` / `"es"`).
#[must_use]
pub fn catalog_for(language: &str) -> &'static Catalog {
    let catalogs = catalogs();
    match language {
        "es" => &catalogs.es,
        _ => &catalogs.en,
    }
}

/// Translates `key` (`"section.key"`) for `language`.
///
/// Falls back to the English catalog, then to `None`.
#[must_use]
pub fn translate(language: &str, key: &str) -> Option<String> {
    let catalogs = catalogs();
    catalog_for(language).lookup(key, &catalogs.en)
}

/// Translates `key` for `language`, or returns `fallback` when neither the
/// requested nor the English catalog defines it.
#[must_use]
pub fn translate_or(language: &str, key: &str, fallback: &str) -> String {
    translate(language, key).unwrap_or_else(|| fallback.to_owned())
}

// §6.2 exception: several of these methods are called by the unit
// tests and by the Slint handlers only, which `cargo clippy` does not
// analyse (no `--all-targets`).
#[allow(dead_code)]
impl Catalog {
    /// Returns the value of `key` (`"section.key"`), if the catalog defines it.
    #[must_use]
    pub fn get(&self, key: &str) -> Option<&str> {
        self.entries.get(key).map(String::as_str)
    }

    /// Looks `key` up in this catalog and falls back to `reference` when the
    /// primary catalog does not define it.
    #[must_use]
    pub fn lookup(&self, key: &str, reference: &Catalog) -> Option<String> {
        self.get(key)
            .or_else(|| reference.get(key))
            .map(str::to_owned)
    }

    /// Returns the number of entries in the catalog.
    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Returns `true` when the catalog has no entries.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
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
    use super::{catalog_for, parse_catalog, translate, translate_or, Catalog, EN_TOML, ES_TOML};

    #[test]
    fn both_catalogs_define_the_same_keys() {
        let en = parse_catalog(EN_TOML);
        let es = parse_catalog(ES_TOML);
        assert!(!en.is_empty());
        assert_eq!(en.len(), es.len(), "en and es must define the same keys");
        for key in [
            "app.name",
            "app.status-ready",
            "bus.monitor",
            "bus.stream",
            "bus.monitor-placeholder",
            "bus.stream-placeholder",
            "bus.stream-unavailable",
            "channel.muted",
            "channel.mute",
            "channel.pending",
            "channel.loop-warning",
            "channel.unknown",
        ] {
            assert!(en.get(key).is_some(), "en is missing {key}");
            assert!(es.get(key).is_some(), "es is missing {key}");
        }
    }

    #[test]
    fn english_and_spanish_values_differ_where_translated() {
        assert_eq!(
            translate("en", "bus.monitor").as_deref(),
            Some("Monitor Bus")
        );
        assert_eq!(
            translate("es", "bus.monitor").as_deref(),
            Some("Bus Monitor")
        );
        assert_eq!(
            translate("en", "channel.pending").as_deref(),
            Some("pending")
        );
        assert_eq!(
            translate("es", "channel.pending").as_deref(),
            Some("pendiente")
        );
        assert_eq!(
            translate("es", "channel.loop-warning").as_deref(),
            Some("! BUCLE")
        );
        // The product name is not translated.
        assert_eq!(translate("es", "app.name").as_deref(), Some("RustMixer"));
    }

    #[test]
    fn a_key_missing_from_the_requested_catalog_falls_back_to_english() {
        let en = parse_catalog("[bus]\nmonitor = \"Monitor Bus\"\n");
        let es = parse_catalog("[bus]\nmonitor = \"Bus Monitor\"\n");
        // The primary catalog wins when it defines the key.
        assert_eq!(
            es.lookup("bus.monitor", &en).as_deref(),
            Some("Bus Monitor")
        );
        assert_eq!(
            en.lookup("bus.monitor", &es).as_deref(),
            Some("Monitor Bus")
        );
        // A key missing from the primary catalog falls back to the reference.
        let partial = parse_catalog("[bus]\nstream = \"Bus Stream\"\n");
        assert_eq!(
            partial.lookup("bus.monitor", &en).as_deref(),
            Some("Monitor Bus")
        );
        assert_eq!(partial.lookup("bus.missing", &en), None);
        // `translate` routes through `lookup` with English as the reference:
        // an unknown language still resolves every shipped key from English.
        assert_eq!(
            translate("fr-FR", "bus.monitor").as_deref(),
            Some("Monitor Bus")
        );
        assert_eq!(translate("es", "bus.only-in-en"), None);
        assert_eq!(translate("en", "bus.only-in-en"), None);
    }

    #[test]
    fn unknown_languages_and_keys_fall_back() {
        assert_eq!(
            translate("fr-FR", "bus.monitor").as_deref(),
            Some("Monitor Bus")
        );
        assert_eq!(translate("es", "bus.does-not-exist"), None);
        assert_eq!(
            translate_or("es", "bus.does-not-exist", "fallback"),
            "fallback"
        );
        assert_eq!(translate_or("es", "bus.stream", "fallback"), "Bus Stream");
        assert!(catalog_for("es").len() == catalog_for("en").len());
    }

    #[test]
    fn a_partial_catalog_falls_back_to_english_per_key() {
        let partial = parse_catalog("[bus]\nmonitor = \"Monitor personalizado\"\n");
        assert_eq!(partial.get("bus.monitor"), Some("Monitor personalizado"));
        assert_eq!(partial.get("bus.stream"), None);
        // Malformed TOML yields an empty catalog instead of a panic.
        let broken: Catalog = parse_catalog("[[[ not toml");
        assert!(broken.is_empty());
        // Non-string values are skipped, strings survive.
        let mixed = parse_catalog("[bus]\nmonitor = 5\nstream = \"Bus S\"\n");
        assert_eq!(mixed.len(), 1);
        assert_eq!(mixed.get("bus.stream"), Some("Bus S"));
    }
}
