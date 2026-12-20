//! Error type for the Twitch chat integration (feature `chat`).

/// Errors produced by the chat configuration, parser, transport and runtime.
///
/// Every error is local to the chat feature: nothing in this enum can reach
/// the audio engine (§4.5, §8.2), and the UI only shows the message on the
/// chat status line.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ChatError {
    /// The [`crate::ChatConfig`] failed validation.
    #[error("invalid chat configuration: {0}")]
    InvalidConfig(String),

    /// A transport-level I/O failure (`connect`, `read`, `write`).
    #[error("chat I/O error: {0}")]
    Io(String),

    /// A line exceeded [`crate::MAX_LINE_BYTES`].
    #[error("chat line too long: {0} bytes (maximum {1})")]
    LineTooLong(usize, usize),

    /// The IRC handshake did not complete (missing welcome numeric or an
    /// explicit `ERROR` reply from the server).
    #[error("chat handshake failed: {0}")]
    Handshake(String),

    /// The chat surface was requested in a build without the `chat` feature.
    #[error("chat is disabled in this build (feature `chat` off)")]
    FeatureDisabled,
}
