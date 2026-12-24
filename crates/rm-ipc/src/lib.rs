//! RustMixer named pipe IPC server (`\\.\pipe\RustMixerControl`).
//!
//! The IPC thread is thread #6 of the §0.5 model. It carries JSON-encoded
//! [`IpcCommand`] / [`IpcResponse`] messages for external automation and the
//! future Stream Deck integration (Product 3), and it is strictly optional:
//! a failure to create the pipe degrades the application without aborting it.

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

pub mod error;
pub mod server;
pub mod types;
pub mod validators;

pub use error::IpcError;
pub use server::{MAX_MESSAGE_BYTES, PIPE_NAME, PIPE_PATH};
pub use types::{IpcCommand, IpcResponse};
pub use validators::{valid_profile_name, MAX_PROFILE_NAME_LEN};
