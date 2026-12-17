// crates/rm-dsp/src/error.rs
use thiserror::Error;

/// Errors produced by the DSP processors.
#[derive(Debug, Error)]
pub enum DspError {
    /// A DSP parameter is outside its valid range.
    #[error("Invalid DSP parameter: field '{field}' = {value} (must be {constraint})")]
    InvalidParameter {
        /// Name of the offending field.
        field: &'static str,
        /// Rejected value.
        value: f64,
        /// Human-readable description of the valid range.
        constraint: &'static str,
    },

    /// The resampler could not be initialized for the requested ratio.
    #[error("Resampler initialization failed: ratio {ratio:.6}, reason: {reason}")]
    ResamplerInit {
        /// Requested resampling ratio.
        ratio: f64,
        /// Description of why initialization failed.
        reason: String,
    },

    /// A buffer did not have the expected number of frames.
    #[error("Buffer size mismatch: expected {expected} frames, got {actual}")]
    BufferSizeMismatch {
        /// Number of frames required.
        expected: usize,
        /// Number of frames actually supplied.
        actual: usize,
    },
}
