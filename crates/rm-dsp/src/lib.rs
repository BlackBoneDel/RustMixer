//! RustMixer DSP chain — pure Rust, zero OS dependencies.
//!
//! This crate owns every signal-processing stage that a channel can run
//! (gain, brick-wall limiter, noise gate, compressor, 4-band parametric EQ,
//! de-esser and ducking) plus the serializable [`DspConfig`] that describes
//! them for profile persistence.
//!
//! Product 1 ships [`Gain`] only. The remaining stages are placeholders in
//! Product 1 and are implemented in Product 2 (see `docs/implementation-notes.md`).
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
#![allow(
    // §6.2 crate exception: the DSP chain is built on f32 arithmetic. The
    // canonical document names `clippy::float_arithmetic`, which is not a real
    // Clippy lint; `arithmetic_side_effects` is denied above and is only
    // relaxed locally where float arithmetic is intentional.
    clippy::module_name_repetitions,
)]

pub mod compressor;
pub mod deesser;
pub mod ducking;
pub mod eq;
pub mod error;
pub mod gain;
pub mod gate;
pub mod limiter;
pub mod types;

pub use error::DspError;
pub use gain::Gain;
pub use types::{DspConfig, EqBand, EqFilterType};
