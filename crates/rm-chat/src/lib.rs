//! RustMixer Twitch chat integration — feature-gated, never affects audio.
//!
//! Placeholder for the first commit. Everything in this crate is compiled only
//! with the `chat` feature, which is never part of the workspace default
//! (§8.1: 100% offline unless the user opts in). The crate must not depend on
//! `rm-audio` or `rm-config`.

// ============================================================================
// CLIPPY POLICY — canonical §6.2
// ============================================================================
#![deny(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    clippy::cast_precision_loss,
    clippy::arithmetic_side_effects,
    clippy::missing_docs_in_private_items,
    clippy::must_use_candidate,
    clippy::missing_errors_doc,
    clippy::missing_panics_doc,
)]
#![warn(
    clippy::todo,
    clippy::dbg_macro,
    clippy::print_stdout,
    clippy::print_stderr,
    clippy::pedantic,
    clippy::nursery,
)]
#![allow(clippy::module_name_repetitions)]

/// Returns `true` when the crate was built with the `chat` feature.
///
/// The Twitch integration itself arrives in a later product; keeping the
/// predicate here lets the UI branch on the feature without importing anything
/// else from this crate.
#[must_use]
pub const fn is_enabled() -> bool {
    cfg!(feature = "chat")
}

#[cfg(test)]
// Test code relaxes the production lint policy for readability (§6.2 allows
// local `#[allow]` with a justification).
#[allow(
    clippy::missing_docs_in_private_items,
    clippy::unwrap_used,
    clippy::expect_used
)]
mod tests {
    use super::is_enabled;

    #[test]
    fn feature_flag_matches_the_cfg() {
        assert_eq!(is_enabled(), cfg!(feature = "chat"));
    }

    #[test]
    fn default_build_keeps_chat_off() {
        // Tests run without `--all-features` in the default `cargo test` pass;
        // this assertion documents that the default build stays offline.
        #[cfg(not(feature = "chat"))]
        assert!(!is_enabled());
    }
}
