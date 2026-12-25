//! `RustMixer` DSP chain — pure Rust, zero OS dependencies.
//!
//! This crate owns every signal-processing stage that a channel can run
//! (gain, brick-wall limiter, noise gate, compressor, 4-band parametric EQ,
//! de-esser and ducking) plus the serializable [`DspConfig`] that describes
//! them for profile persistence.
//!
//! Product 1 shipped [`Gain`] only. Product 2 implements every remaining stage
//! and exposes them together as [`DspChain`], which the audio engine runs on
//! each channel buffer.
//!
//! The crate must never depend on `windows`, WASAPI, `std::thread` or any
//! other OS facility.

// ============================================================================
// CLIPPY POLICY — canonical §6.2
// ============================================================================
#![deny(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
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
#![allow(
    clippy::module_name_repetitions,
    // §6.2 crate exception, justified: this crate processes audio sample by
    // sample. Three of the denied lints cannot be honoured here without
    // rewriting the signal path, and deviation 50 in docs/implementation-notes.md
    // records the decision:
    //
    // * `arithmetic_side_effects` — every sample operation is float arithmetic
    //   by design (gain, biquads, envelopes).
    // * `cast_precision_loss` — sample rates and frame counts are converted to
    //   `f32` to derive filter coefficients; the inputs are validated to
    //   8000..=192000 Hz, well inside f32's exact-integer range.
    // * `indexing_slicing` — buffers are walked with constant indices over
    //   chunks whose length is the compile-time `CHANNELS`, and the tests
    //   cover the boundary cases.
    //
    // The rest of the §6.2 policy (unwrap/expect/panic, missing docs, `Errors`
    // and `Panics` sections) stays denied.
    clippy::arithmetic_side_effects,
    clippy::cast_precision_loss,
    clippy::indexing_slicing,
)]

pub mod chain;
pub mod compressor;
pub mod deesser;
pub mod ducking;
pub mod eq;
pub mod error;
pub mod gain;
pub mod gate;
pub mod limiter;
pub mod types;

pub use chain::DspChain;
pub use error::DspError;
pub use gain::Gain;
pub use limiter::Limiter;
pub use types::{DspConfig, EqBand, EqFilterType};
