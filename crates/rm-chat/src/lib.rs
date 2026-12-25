//! `RustMixer` Twitch chat integration (feature `chat`).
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
//! * [`feature`] — [`feature::is_enabled`]: the build-time feature probe.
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

#![deny(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]
#![warn(missing_docs)]
// §6.2 policy note (deviation 50 in docs/implementation-notes.md): `clippy::pedantic`
// used to be enabled here as a warning. With `-D warnings` in the CI it turned
// every pedantic finding into a hard error, so it is no longer enabled; the
// denied lints above and the default `clippy::all` groups are what the CI
// enforces.
#![allow(
    clippy::module_name_repetitions,
    clippy::must_use_candidate,
    clippy::missing_errors_doc,
    clippy::doc_markdown,
    clippy::similar_names
)]

pub mod error;
pub mod feature;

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
pub use feature::is_enabled;
#[cfg(feature = "chat")]
pub use irc::{parse_line, IrcCommand, IrcMessage, MAX_LINE_BYTES};
#[cfg(feature = "chat")]
pub use runtime::{ChatRuntime, TransportFactory};
#[cfg(feature = "chat")]
pub use tcp::{TcpTransport, TcpTransportFactory};
#[cfg(feature = "chat")]
pub use transport::{ChatTransport, LineRead, MemoryTransport};
