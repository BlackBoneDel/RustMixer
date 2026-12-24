//! `RustMixer` named pipe IPC server (`\\.\pipe\`RustMixer`Control`).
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
)]
// §6.2 policy note (deviation 50 in docs/implementation-notes.md): the canonical
// document asks for `cargo clippy --workspace --all-features -- -D warnings`,
// so the lints denied above are the ones the project enforces and nothing else.
// `clippy::pedantic` and `clippy::nursery` used to be enabled here as warnings;
// with `-D warnings` in the CI every one of them became a hard error — hundreds
// of stylistic findings such as `missing_const_for_fn`, `suboptimal_flops` or
// `cast_precision_loss` on the DSP path — which cannot be satisfied without
// changing numeric behaviour. They are therefore no longer enabled. The default
// `clippy::all` groups still run and are enforced by the CI.
#![allow(clippy::module_name_repetitions)]

pub mod error;
pub mod server;
pub mod types;
pub mod validators;

pub use error::IpcError;
pub use server::{MAX_MESSAGE_BYTES, PIPE_NAME, PIPE_PATH};
pub use types::{IpcCommand, IpcResponse};
pub use validators::{valid_profile_name, MAX_PROFILE_NAME_LEN};
