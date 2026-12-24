//! Build-time feature probe for the Twitch chat integration.
//!
//! Lives in its own module so `lib.rs` stays re-exports only (§6.5).

/// Returns `true` when this build includes the `chat` feature.
///
/// The UI uses this to decide whether the Chat panel is interactive; in a
/// default build the panel is visible but disabled, and nothing in `rm-chat`
/// is compiled except this constant and the feature-off error path.
#[must_use]
pub const fn is_enabled() -> bool {
    cfg!(feature = "chat")
}

#[cfg(test)]
// Test code relaxes the production lint policy for readability (§6.2 allows
// local `#[allow]` with a justification).
#[allow(
    clippy::expect_used,
    clippy::missing_docs_in_private_items,
    clippy::unwrap_used
)]
mod tests {
    use super::is_enabled;
    use crate::error::ChatError;

    #[test]
    fn feature_flag_matches_the_manifest() {
        // The offline harness compiles this crate without features (flag off)
        // and with `--features chat` (flag on).
        assert_eq!(is_enabled(), cfg!(feature = "chat"));
    }

    #[test]
    fn the_feature_off_error_names_the_feature() {
        let error = ChatError::FeatureDisabled;
        assert!(error.to_string().contains("chat"), "{error}");
        assert_eq!(error, ChatError::FeatureDisabled.clone());
    }

    #[cfg(feature = "chat")]
    #[test]
    fn default_config_is_anonymous_and_read_only() {
        let config = crate::config::ChatConfig::default();
        assert!(config.is_anonymous());
        assert!(!config.send_enabled);
    }
}
