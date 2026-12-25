//! Gain stage: a linear multiplier with an anti-click ramp.
//!
//! The canonical specification (§3.2) configures gain in dB
//! (`DspConfig::gain_db`, valid range `-inf..=+12.0 dB`) while the audio path
//! applies a linear multiplier in `f32`. This module converts dB to linear
//! once, when the target changes, and ramps the applied multiplier over
//! [`DEFAULT_RAMP_MS`] so that a fader move or a profile change never produces
//! zipper noise or a click.

#![allow(clippy::arithmetic_side_effects)]

use crate::error::DspError;
use crate::types::DspConfig;

/// Default duration of the anti-click gain ramp, in milliseconds.
pub const DEFAULT_RAMP_MS: u32 = 10;

/// Maximum additional gain accepted by [`Gain`], in dB (`DspConfig::gain_db`).
pub const MAX_GAIN_DB: f32 = 12.0;

/// Minimum sample rate accepted at construction, in Hz.
pub const MIN_SAMPLE_RATE_HZ: u32 = 8_000;

/// Maximum sample rate accepted at construction, in Hz.
pub const MAX_SAMPLE_RATE_HZ: u32 = 192_000;

/// Number of interleaved channels in the internal audio format (§0.4).
pub const CHANNELS: usize = 2;

/// Linear multiplier that smoothly ramps toward its target to avoid clicks.
///
/// The ramp is linear in the linear-gain domain and lasts `DEFAULT_RAMP_MS`
/// frames. Calling [`Gain::set_target_db`] while a ramp is in flight simply
/// restarts the ramp from the current value, so the applied gain is always
/// continuous.
#[derive(Debug, Clone, Copy)]
pub struct Gain {
    /// Linear gain currently applied to incoming frames.
    current: f32,
    /// Linear gain the ramp is heading to.
    target: f32,
    /// Linear increment applied per frame while `frames_left > 0`.
    step: f32,
    /// Frames remaining in the current ramp (0 = ramp finished).
    frames_left: u32,
    /// Total ramp length in frames; derived from the sample rate.
    ramp_frames: u32,
}

impl Gain {
    /// Creates a unity-gain stage (linear gain `1.0`, i.e. `0 dB`).
    ///
    /// # Errors
    ///
    /// Returns [`DspError::InvalidParameter`] when `sample_rate_hz` is outside
    /// [`MIN_SAMPLE_RATE_HZ`]`..=`[`MAX_SAMPLE_RATE_HZ`].
    pub fn new(sample_rate_hz: u32) -> Result<Self, DspError> {
        if !(MIN_SAMPLE_RATE_HZ..=MAX_SAMPLE_RATE_HZ).contains(&sample_rate_hz) {
            return Err(DspError::InvalidParameter {
                field: "sample_rate_hz",
                value: f64::from(sample_rate_hz),
                constraint: "8000..=192000 Hz",
            });
        }

        // Ramp length in frames, computed in integer arithmetic to keep the
        // conversion exact: sample_rate_hz * DEFAULT_RAMP_MS / 1000.
        let frames = u64::from(sample_rate_hz) * u64::from(DEFAULT_RAMP_MS) / 1_000;
        let ramp_frames = u32::try_from(frames).unwrap_or(u32::MAX).max(1);

        Ok(Self {
            current: 1.0,
            target: 1.0,
            step: 0.0,
            frames_left: 0,
            ramp_frames,
        })
    }

    /// Creates a stage already settled at the gain configured in `cfg`.
    ///
    /// The first buffer is processed at the configured gain with no ramp,
    /// which is what a freshly detected channel needs.
    ///
    /// # Errors
    ///
    /// Returns [`DspError::InvalidParameter`] when `sample_rate_hz` is invalid
    /// or when `cfg.gain_db` is NaN or greater than [`MAX_GAIN_DB`].
    pub fn from_config(cfg: &DspConfig, sample_rate_hz: u32) -> Result<Self, DspError> {
        let target = Self::linear_from_db(cfg.gain_db)?;
        let mut gain = Self::new(sample_rate_hz)?;
        gain.current = target;
        gain.target = target;
        gain.step = 0.0;
        gain.frames_left = 0;
        Ok(gain)
    }

    /// Converts a gain in dB to a linear multiplier.
    ///
    /// `0.0 dB` maps to `1.0`, `+6.0206 dB` maps to `2.0`, and `-inf dB`
    /// maps to silence (`0.0`).
    ///
    /// # Errors
    ///
    /// Returns [`DspError::InvalidParameter`] when `gain_db` is NaN, `+inf`,
    /// or greater than [`MAX_GAIN_DB`].
    pub fn linear_from_db(gain_db: f32) -> Result<f32, DspError> {
        if gain_db.is_nan() || gain_db > MAX_GAIN_DB {
            return Err(DspError::InvalidParameter {
                field: "gain_db",
                value: f64::from(gain_db),
                constraint: "-inf..=+12.0 dB (not NaN)",
            });
        }
        // `-inf` is a legal value ("-inf..=+12.0 dB") and powf maps it to 0.0.
        Ok(10.0_f32.powf(gain_db / 20.0))
    }

    /// Sets a new target gain in dB and starts a ramp toward it.
    ///
    /// # Errors
    ///
    /// Returns [`DspError::InvalidParameter`] when `gain_db` is NaN, `+inf`,
    /// or greater than [`MAX_GAIN_DB`]. The stage is left untouched in that
    /// case.
    pub fn set_target_db(&mut self, gain_db: f32) -> Result<(), DspError> {
        let target = Self::linear_from_db(gain_db)?;
        self.retarget(target);
        Ok(())
    }

    /// Sets a new target gain in linear scale and starts a ramp toward it.
    ///
    /// Mirrors [`Gain::set_target_db`] for callers (the audio engine's master
    /// fader) that already hold a linear `0.0..=1.0` value. Values are clamped
    /// to the linear equivalent of [`MAX_GAIN_DB`]; NaN or negative values are
    /// rejected with [`DspError::InvalidParameter`] and leave the stage
    /// untouched.
    ///
    /// # Errors
    ///
    /// Returns [`DspError::InvalidParameter`] when `linear` is NaN, negative,
    /// or above `10^(MAX_GAIN_DB/20)`.
    pub fn set_target_linear(&mut self, linear: f32) -> Result<(), DspError> {
        if !linear.is_finite() || linear < 0.0 {
            return Err(DspError::InvalidParameter {
                field: "gain_linear",
                value: f64::from(linear),
                constraint: "finite and >= 0.0",
            });
        }
        let max_linear = 10.0_f32.powf(MAX_GAIN_DB / 20.0);
        let clamped = linear.min(max_linear);
        self.retarget(clamped);
        Ok(())
    }

    /// Returns the linear gain currently applied to incoming frames.
    #[must_use]
    pub fn current_linear(&self) -> f32 {
        self.current
    }

    /// Returns the linear gain the ramp is heading to.
    #[must_use]
    pub fn target_linear(&self) -> f32 {
        self.target
    }

    /// Returns `true` while a ramp is still in flight.
    #[must_use]
    pub fn is_ramping(&self) -> bool {
        self.frames_left > 0
    }

    /// Jumps to the current target immediately, cancelling any ramp.
    ///
    /// Useful when the audio stream is restarted and continuity no longer
    /// matters (avoids a 10 ms fade from a stale value).
    pub fn snap_to_target(&mut self) {
        self.current = self.target;
        self.step = 0.0;
        self.frames_left = 0;
    }

    /// Applies the gain, in place, to a stereo interleaved `f32` buffer.
    ///
    /// The buffer is processed in frames of [`CHANNELS`] samples; both samples
    /// of a frame receive the same gain so the stereo image is preserved.
    /// A trailing partial frame (only possible with malformed input) is left
    /// untouched.
    pub fn process_interleaved(&mut self, samples: &mut [f32]) {
        for frame in samples.as_chunks_mut::<CHANNELS>().0 {
            let gain = self.next_gain();
            for sample in frame {
                *sample *= gain;
            }
        }
    }

    /// Applies the gain, in place, to a mono buffer (one sample per frame).
    pub fn process_mono(&mut self, samples: &mut [f32]) {
        for sample in samples {
            let gain = self.next_gain();
            *sample *= gain;
        }
    }

    /// Computes the step for a new target and restarts the ramp.
    fn retarget(&mut self, target: f32) {
        // Targets are always produced by `linear_from_db`, so they are finite
        // and non-negative; the upper clamp is a defensive bound.
        let target = if target >= 0.0 { target } else { 0.0 };
        let delta = target - self.current;
        self.target = target;

        if delta.abs() < f32::EPSILON {
            self.step = 0.0;
            self.frames_left = 0;
            self.current = target;
            return;
        }

        // `ramp_frames` is at most 192000 * 10 / 1000 = 1920 (see `Gain::new`)
        // and every integer up to 2^24 is exactly representable in f32, so the
        // cast below cannot lose precision.
        #[allow(clippy::cast_precision_loss)]
        let ramp_frames = self.ramp_frames as f32;
        self.step = delta / ramp_frames;
        self.frames_left = self.ramp_frames;
    }

    /// Advances the ramp by one frame and returns the gain to apply.
    fn next_gain(&mut self) -> f32 {
        if self.frames_left > 0 {
            let remaining = self.frames_left.saturating_sub(1);
            if remaining == 0 {
                // Snap exactly to the target on the last ramp frame: summing
                // `ramp_frames` steps in f32 can otherwise end a rounding error
                // short of the target.
                self.current = self.target;
                self.step = 0.0;
                self.frames_left = 0;
            } else {
                let next = self.current + self.step;
                let passed_target = (self.step > 0.0 && next >= self.target)
                    || (self.step < 0.0 && next <= self.target);
                if passed_target {
                    self.current = self.target;
                    self.step = 0.0;
                    self.frames_left = 0;
                } else {
                    self.current = next;
                    self.frames_left = remaining;
                }
            }
        }
        self.current
    }
}

#[cfg(test)]
// Test code relaxes the production lint policy for readability (§6.2 allows
// local `#[allow]` with a justification): tests index freely, use `unwrap` /
// `expect` (§4.1 explicitly permits them under `#[cfg(test)]`), and compare
// floats with an explicit tolerance.
#[allow(
    clippy::arithmetic_side_effects,
    clippy::cast_lossless,
    clippy::cast_possible_truncation,
    clippy::cast_precision_loss,
    clippy::cast_sign_loss,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::missing_docs_in_private_items,
    clippy::panic,
    clippy::unwrap_used
)]
mod tests {
    use super::{
        Gain, CHANNELS, DEFAULT_RAMP_MS, MAX_GAIN_DB, MAX_SAMPLE_RATE_HZ, MIN_SAMPLE_RATE_HZ,
    };
    use crate::error::DspError;
    use crate::types::DspConfig;

    /// Sample rate used by every test (the internal format, §0.4).
    const SR: u32 = 48_000;

    /// Tolerance for linear-gain comparisons.
    const EPS: f32 = 1.0e-5;

    /// Frames in a 10 ms ramp at [`SR`].
    const RAMP_FRAMES: usize = 480;

    /// Builds a stereo interleaved buffer of `frames` copies of `(left, right)`.
    fn stereo_buffer(frames: usize, left: f32, right: f32) -> Vec<f32> {
        let mut buffer = Vec::with_capacity(frames * CHANNELS);
        for _ in 0..frames {
            buffer.push(left);
            buffer.push(right);
        }
        buffer
    }

    #[test]
    fn unity_by_default_leaves_signal_untouched() {
        let mut gain = Gain::new(SR).expect("valid sample rate");
        let mut buffer = stereo_buffer(64, 0.5, -0.25);
        gain.process_interleaved(&mut buffer);
        assert!((buffer[0] - 0.5).abs() < EPS);
        assert!((buffer[1] + 0.25).abs() < EPS);
        assert!(buffer.iter().all(|s| s.abs() <= 0.5 + EPS));
        assert!(!gain.is_ramping());
        assert_eq!(gain.current_linear(), 1.0);
    }

    #[test]
    fn db_to_linear_reference_points() {
        let half = Gain::linear_from_db(-6.020_6).expect("valid dB");
        let double = Gain::linear_from_db(6.020_6).expect("valid dB");
        let unity = Gain::linear_from_db(0.0).expect("valid dB");
        let bottom = Gain::linear_from_db(f32::NEG_INFINITY).expect("minus infinity is legal");
        assert!((unity - 1.0).abs() < EPS);
        assert!((double - 2.0).abs() < EPS);
        assert!((half - 0.5).abs() < EPS);
        assert!(bottom.abs() < EPS);
    }

    #[test]
    fn invalid_dsp_values_are_rejected() {
        assert!(matches!(
            Gain::linear_from_db(f32::NAN),
            Err(DspError::InvalidParameter {
                field: "gain_db",
                ..
            })
        ));
        assert!(matches!(
            Gain::linear_from_db(MAX_GAIN_DB + 0.5),
            Err(DspError::InvalidParameter {
                field: "gain_db",
                ..
            })
        ));
        assert!(matches!(
            Gain::linear_from_db(f32::INFINITY),
            Err(DspError::InvalidParameter {
                field: "gain_db",
                ..
            })
        ));
    }

    #[test]
    fn invalid_sample_rates_are_rejected() {
        assert!(matches!(
            Gain::new(0),
            Err(DspError::InvalidParameter {
                field: "sample_rate_hz",
                ..
            })
        ));
        assert!(matches!(
            Gain::new(MIN_SAMPLE_RATE_HZ - 1),
            Err(DspError::InvalidParameter {
                field: "sample_rate_hz",
                ..
            })
        ));
        assert!(matches!(
            Gain::new(MAX_SAMPLE_RATE_HZ + 1),
            Err(DspError::InvalidParameter {
                field: "sample_rate_hz",
                ..
            })
        ));
    }

    #[test]
    fn from_config_applies_gain_immediately() {
        let cfg = DspConfig {
            gain_db: 6.0,
            ..DspConfig::default()
        };
        let expected = 10.0_f32.powf(6.0 / 20.0);
        let mut gain = Gain::from_config(&cfg, SR).expect("valid config");
        assert!(!gain.is_ramping());
        assert!((gain.current_linear() - expected).abs() < EPS);
        let mut buffer = stereo_buffer(16, 0.25, -0.25);
        gain.process_interleaved(&mut buffer);
        assert!((buffer[0] - 0.25 * expected).abs() < EPS);
        assert!((buffer[1] + 0.25 * expected).abs() < EPS);
    }

    #[test]
    fn from_config_accepts_the_spec_ceiling_of_12_db() {
        let cfg = DspConfig {
            gain_db: MAX_GAIN_DB,
            ..DspConfig::default()
        };
        let gain = Gain::from_config(&cfg, SR).expect("12 dB is the documented maximum");
        let expected = 10.0_f32.powf(MAX_GAIN_DB / 20.0);
        assert!((gain.current_linear() - expected).abs() < EPS);
    }

    #[test]
    fn from_config_rejects_out_of_range_gain() {
        let cfg = DspConfig {
            gain_db: 24.0,
            ..DspConfig::default()
        };
        assert!(matches!(
            Gain::from_config(&cfg, SR),
            Err(DspError::InvalidParameter {
                field: "gain_db",
                ..
            })
        ));
    }

    #[test]
    fn set_target_db_rejects_invalid_and_keeps_state() {
        let mut gain = Gain::new(SR).expect("valid sample rate");
        let result = gain.set_target_db(MAX_GAIN_DB + 1.0);
        assert!(matches!(
            result,
            Err(DspError::InvalidParameter {
                field: "gain_db",
                ..
            })
        ));
        assert_eq!(gain.target_linear(), 1.0);
        assert!(!gain.is_ramping());
    }

    #[test]
    fn linear_target_sets_and_rejects_bad_values() {
        let mut gain = Gain::new(48_000).expect("valid sample rate");
        gain.set_target_linear(0.5).expect("valid linear target");
        assert!((gain.target_linear() - 0.5).abs() < 1e-6);
        assert!(gain.set_target_linear(-0.1).is_err());
        assert!(gain.set_target_linear(f32::NAN).is_err());
        assert!(gain.set_target_linear(1e9).is_ok());
        assert!(gain.target_linear() <= 10.0_f32.powf(MAX_GAIN_DB / 20.0) + 1e-3);
    }

    #[test]
    fn ramp_reaches_target_after_default_ramp_duration() {
        let mut gain = Gain::new(SR).expect("valid sample rate");
        gain.set_target_db(6.020_6).expect("valid dB");
        assert!(gain.is_ramping());

        // The first frame must already have moved, but only by one ramp step.
        let expected_step = (2.0 - 1.0) / RAMP_FRAMES as f32;
        let mut buffer = stereo_buffer(RAMP_FRAMES, 1.0, 1.0);
        gain.process_interleaved(&mut buffer);

        let first_step = buffer[0] - 1.0;
        assert!(first_step > 0.0);
        assert!(
            (first_step - expected_step).abs() < 1.0e-4,
            "first step {first_step} should match {expected_step}"
        );
        // No click: every step is smaller than ~8.4 mdB.
        for pair in buffer.windows(2).skip(CHANNELS).step_by(CHANNELS) {
            assert!((pair[1] - pair[0]).abs() <= expected_step + 1.0e-4);
        }
        assert!(!gain.is_ramping());
        assert!((gain.current_linear() - 2.0).abs() < EPS);
        let last = buffer.last().copied().unwrap_or(0.0);
        assert!((last - 2.0).abs() < EPS);
    }

    #[test]
    fn ramp_never_overshoots_target() {
        let mut gain = Gain::new(SR).expect("valid sample rate");
        gain.set_target_db(-12.0).expect("valid dB");
        let mut buffer = stereo_buffer(RAMP_FRAMES * 2, 1.0, 1.0);
        gain.process_interleaved(&mut buffer);
        let floor = 10.0_f32.powf(-12.0 / 20.0);
        for sample in &buffer {
            assert!(*sample >= floor - EPS);
        }
    }

    #[test]
    fn retarget_mid_ramp_is_continuous() {
        let mut gain = Gain::new(SR).expect("valid sample rate");
        gain.set_target_db(6.020_6).expect("valid dB");
        let mut first = stereo_buffer(100, 1.0, 1.0);
        gain.process_interleaved(&mut first);
        let mid_value = gain.current_linear();
        assert!(mid_value > 1.0 && mid_value < 2.0);

        // Revert to unity mid-ramp: the very next frame must not jump.
        gain.set_target_db(0.0).expect("valid dB");
        let mut second = stereo_buffer(RAMP_FRAMES, 1.0, 1.0);
        gain.process_interleaved(&mut second);
        let jump = (second[0] - mid_value).abs();
        assert!(jump < 0.01, "unexpected discontinuity of {jump}");
        assert!((gain.current_linear() - 1.0).abs() < EPS);
        assert!(!gain.is_ramping());
    }

    #[test]
    fn snapping_cancels_the_ramp() {
        let mut gain = Gain::new(SR).expect("valid sample rate");
        gain.set_target_db(6.020_6).expect("valid dB");
        gain.snap_to_target();
        assert!(!gain.is_ramping());
        assert!((gain.current_linear() - 2.0).abs() < EPS);
    }

    #[test]
    fn mono_processing_uses_one_step_per_sample() {
        let mut gain = Gain::new(SR).expect("valid sample rate");
        gain.set_target_db(6.020_6).expect("valid dB");
        let mut buffer = vec![1.0_f32; RAMP_FRAMES];
        gain.process_mono(&mut buffer);
        assert!(!gain.is_ramping());
        let last = buffer[RAMP_FRAMES - 1];
        assert!((last - 2.0).abs() < EPS);
    }

    #[test]
    fn trailing_partial_frame_is_left_untouched() {
        let mut gain = Gain::from_config(&DspConfig::default(), SR).expect("valid config");
        let mut buffer = vec![0.25_f32; 3];
        gain.process_interleaved(&mut buffer);
        assert!((buffer[0] - 0.25).abs() < EPS);
        assert!((buffer[1] - 0.25).abs() < EPS);
        assert_eq!(buffer[2], 0.25);
    }

    #[test]
    fn ramp_length_scales_with_sample_rate() {
        let low = Gain::new(44_100).expect("valid sample rate");
        let high = Gain::new(192_000).expect("valid sample rate");
        assert_eq!(low.ramp_frames, (44_100 * DEFAULT_RAMP_MS) / 1_000);
        assert_eq!(high.ramp_frames, (192_000 * DEFAULT_RAMP_MS) / 1_000);
    }
}
