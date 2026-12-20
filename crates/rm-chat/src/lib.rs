//! RustMixer Twitch chat integration (feature `chat`).
//!
//! This crate is the *only* place in the workspace that touches the network
//! (§0.5 thread #7, §8.1): it is compiled only when the `chat` feature is on,
//! and it never depends on `rm-audio` or `rm-config`. The UI owns the toggle and
//! passes a [`config::ChatConfig`]; the audio engine knows nothing about chat.
//!
//! # Layout
//!
//! * [`config`] — [`config::ChatConfig`] and its validation (host, port, nick,
//!   OAuth token, channels, read-only vs. send mode).
//! * [`irc`] — pure Twitch IRCv3 line parser ([`irc::parse_line`]).
//! * [`transport`] — the [`transport::ChatTransport`] line abstraction and the
//!   in-memory [`transport::MemoryTransport`] used by the tests.
//! * [`client`] — [`client::ChatClient`]: handshake, PING/PONG, `PRIVMSG`
//!   decoding, bounded event queue (`CHAT_EVENT_CHANNEL_CAPACITY`).
//! * [`runtime`] — [`runtime::ChatRuntime`]: thread #7 of §0.5, a dedicated
//!   Tokio runtime on its own `rm-chat` thread. It is isolated from the audio
//!   engine and can be stopped at any time.
//!
//! # Read-only vs. sending
//!
//! Twitch's 2023+ policy requires a `PASS oauth:...` line for read-only access
//! unless the connection is anonymous (`justinfanNNNN`). Sending messages
//! always needs a token and `send_enabled`; [`client::ChatClient::say`]
//! refuses anonymous sessions. The default configuration is anonymous and
//! read-only.

#![deny(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::indexing_slicing)]
#![warn(missing_docs, clippy::pedantic)]
#![allow(
    clippy::module_name_repetitions,
    clippy::must_use_candidate,
    clippy::missing_errors_doc,
    clippy::doc_markdown,
    clippy::similar_names
)]

pub mod error;

// Everything that can open or parse a chat session is behind `chat`: a default
// build compiles only the feature flag, the error type and `is_enabled()`, so
// no networking code and no `tokio` reaches the default binary (§8.1).
#[cfg(feature = "chat")]
pub mod client;
#[cfg(feature = "chat")]
pub mod config;
#[cfg(feature = "chat")]
pub mod irc;
#[cfg(feature = "chat")]
pub mod runtime;
#[cfg(feature = "chat")]
pub mod tcp;
#[cfg(feature = "chat")]
pub mod transport;

#[cfg(feature = "chat")]
pub use client::{
    ChatClient, ChatEvent, ChatMessage, CHAT_EVENT_CHANNEL_CAPACITY, MAX_OUTGOING_CHARS,
};
#[cfg(feature = "chat")]
pub use config::ChatConfig;
pub use error::ChatError;
#[cfg(feature = "chat")]
pub use irc::{parse_line, IrcCommand, IrcMessage, MAX_LINE_BYTES};
#[cfg(feature = "chat")]
pub use runtime::{ChatRuntime, TransportFactory};
#[cfg(feature = "chat")]
pub use tcp::{TcpTransport, TcpTransportFactory};
#[cfg(feature = "chat")]
pub use transport::{ChatTransport, LineRead, MemoryTransport};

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
    use super::{is_enabled, ChatError};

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
        let config = super::ChatConfig::default();
        assert!(config.is_anonymous());
        assert!(!config.send_enabled);
    }
}
