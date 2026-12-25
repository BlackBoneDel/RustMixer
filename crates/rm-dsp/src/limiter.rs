//! Brick-wall limiter.
//!
//! A zero-latency peak limiter: the gain reduction is computed from the
//! current frame's absolute peak, so an incoming sample can never exceed the
//! configured ceiling (`DspConfig::limiter_ceiling_db`, default `-0.1 dBFS`).
//! Release is exponential with a fixed 50 ms time constant so a brief transient
//! does not produce audible pumping.
//!
//! The limiter is driven by [`crate::types::DspConfig`]; `process_interleaved`
//! takes interleaved stereo `f32` frames, matching the internal format (§0.4).

#![allow(clippy::arithmetic_side_effects)]

use crate::error::DspError;
use crate::gain::{CHANNELS, MAX_SAMPLE_RATE_HZ, MIN_SAMPLE_RATE_HZ};
use crate::types::DspConfig;

/// Time constant of the gain-recovery envelope, in milliseconds.
pub const RELEASE_MS: f32 = 50.0;

/// Minimum accepted ceiling, in dBFS.
pub const MIN_CEILING_DB: f32 = -60.0;

/// Maximum accepted ceiling, in dBFS (never above 0 dBFS: a limiter cannot
/// raise the ceiling above full scale).
pub const MAX_CEILING_DB: f32 = 0.0;

/// Brick-wall peak limiter with a smooth release envelope.
#[derive(Debug, Clone)]
pub struct Limiter {
    /// Ceiling as a linear amplitude (`10^(ceiling_db / 20)`).
    ceiling: f32,
    /// Current linear gain reduction (`1.0` = no reduction).
    gain: f32,
    /// Per-frame release multiplier applied to `gain` toward `1.0`.
    release_coeff: f32,
    /// Whether the stage is bypassed (`false` = processing).
    enabled: bool,
}

impl Limiter {
    /// Creates a limiter with the default ceiling (`-0.1 dBFS`).
    ///
    /// # Errors
    ///
    /// Returns [`DspError::InvalidParameter`] when `sample_rate_hz` is outside
    /// `8000..=192000`.
    pub fn new(sample_rate_hz: u32) -> Result<Self, DspError> {
        let mut limiter = Self::from_config(&DspConfig::default(), sample_rate_hz)?;
        limiter.enabled = true;
        Ok(limiter)
    }

    /// Creates a limiter configured from `cfg`.
    ///
    /// # Errors
    ///
    /// Returns [`DspError::InvalidParameter`] for an invalid sample rate or a
    /// ceiling outside `-60.0..=0.0 dBFS`.
    pub fn from_config(cfg: &DspConfig, sample_rate_hz: u32) -> Result<Self, DspError> {
        if !(MIN_SAMPLE_RATE_HZ..=MAX_SAMPLE_RATE_HZ).contains(&sample_rate_hz) {
            return Err(DspError::InvalidParameter {
                field: "sample_rate_hz",
                value: f64::from(sample_rate_hz),
                constraint: "8000..=192000 Hz",
            });
        }
        let ceiling = Self::linear_from_db(cfg.limiter_ceiling_db)?;
        #[allow(clippy::cast_precision_loss)]
        let frames = (sample_rate_hz as f32) * RELEASE_MS / 1_000.0;
        let release_coeff = if frames > 0.0 {
            (-1.0 / frames).exp()
        } else {
            0.0
        };

        Ok(Self {
            ceiling,
            gain: 1.0,
            release_coeff,
            enabled: cfg.limiter_enabled,
        })
    }

    /// Converts a ceiling in dBFS to a linear amplitude.
    ///
    /// # Errors
    ///
    /// Returns [`DspError::InvalidParameter`] when `ceiling_db` is NaN, `+inf`
    /// or outside `-60.0..=0.0 dBFS`.
    pub fn linear_from_db(ceiling_db: f32) -> Result<f32, DspError> {
        if !ceiling_db.is_finite() || !(MIN_CEILING_DB..=MAX_CEILING_DB).contains(&ceiling_db) {
            return Err(DspError::InvalidParameter {
                field: "limiter_ceiling_db",
                value: f64::from(ceiling_db),
                constraint: "-60.0..=0.0 dBFS",
            });
        }
        Ok(10.0_f32.powf(ceiling_db / 20.0))
    }

    /// Enables or bypasses the stage without rebuilding it.
    pub fn set_enabled(&mut self, enabled: bool) {
        self.enabled = enabled;
        if !enabled {
            self.gain = 1.0;
        }
    }

    /// Returns `true` when the stage is processing audio.
    #[must_use]
    pub fn is_enabled(&self) -> bool {
        self.enabled
    }

    /// Current gain reduction as a linear multiplier (`1.0` = none).
    #[must_use]
    pub fn current_gain(&self) -> f32 {
        self.gain
    }

    /// Returns the configured ceiling as a linear amplitude.
    #[must_use]
    pub fn ceiling_linear(&self) -> f32 {
        self.ceiling
    }

    /// Applies the limiter in place to interleaved stereo frames.
    ///
    /// Every output sample satisfies `|sample| <= ceiling`; a trailing partial
    /// frame is left untouched.
    pub fn process_interleaved(&mut self, samples: &mut [f32]) {
        if !self.enabled {
            return;
        }
        for frame in samples.as_chunks_mut::<CHANNELS>().0 {
            let mut peak = 0.0_f32;
            for sample in &*frame {
                let abs = sample.abs();
                if abs > peak {
                    peak = abs;
                }
            }

            // Required instantaneous gain to keep `peak` under the ceiling.
            let required = if peak > self.ceiling && peak > 0.0 {
                self.ceiling / peak
            } else {
                1.0
            };

            if required < self.gain {
                // Instant attack: the ceiling becomes a hard guarantee.
                self.gain = required;
            } else {
                // Exponential release toward unity, still bounded by the
                // gain currently required by the ceiling.
                let decayed = self.gain + (1.0 - self.gain) * (1.0 - self.release_coeff);
                self.gain = decayed.min(required).min(1.0);
            }

            for sample in frame.iter_mut() {
                *sample *= self.gain;
            }
        }
    }
}

#[cfg(test)]
// Test code relaxes the production lint policy for readability (§6.2 allows
// local `#[allow]` with a justification); tests use `expect` / `unwrap`
// (§4.1 permits them under `#[cfg(test)]`) and index small buffers.
#[allow(
    clippy::arithmetic_side_effects,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::missing_docs_in_private_items,
    clippy::panic,
    clippy::unwrap_used
)]
mod tests {
    use super::{Limiter, MAX_CEILING_DB, MIN_CEILING_DB};
    use crate::error::DspError;
    use crate::types::DspConfig;

    const SR: u32 = 48_000;

    fn stereo(frames: usize, value: f32) -> Vec<f32> {
        vec![value; frames * 2]
    }

    #[test]
    fn ceiling_never_overshoots() {
        let mut limiter = Limiter::new(SR).expect("limiter");
        let mut buffer = stereo(64, 1.0);
        limiter.process_interleaved(&mut buffer);
        let ceiling = limiter.ceiling_linear();
        for sample in &buffer {
            assert!(
                sample.abs() <= ceiling + 1e-6,
                "sample {sample} above ceiling"
            );
        }
    }

    #[test]
    fn quiet_signal_passes_untouched() {
        let mut limiter = Limiter::new(SR).expect("limiter");
        let mut buffer = stereo(32, 0.1);
        limiter.process_interleaved(&mut buffer);
        assert!(buffer.iter().all(|s| (*s - 0.1).abs() < 1e-4));
        assert_eq!(limiter.current_gain(), 1.0);
    }

    #[test]
    fn release_recovers_toward_unity() {
        let mut limiter = Limiter::new(SR).expect("limiter");
        let mut hot = stereo(1, 1.0);
        limiter.process_interleaved(&mut hot);
        assert!(limiter.current_gain() < 1.0);

        let mut quiet = stereo(480 * 4, 0.01);
        limiter.process_interleaved(&mut quiet);
        assert!(
            limiter.current_gain() > 0.9,
            "gain did not release: {}",
            limiter.current_gain()
        );
    }

    #[test]
    fn a_single_loud_frame_is_clamped_by_instant_attack() {
        // One frame at full scale: the limiter must clamp it on the very same
        // frame, not release/attack over later frames.
        let mut limiter = Limiter::new(SR).expect("limiter");
        let mut prime = stereo(480, 0.0);
        limiter.process_interleaved(&mut prime);
        assert_eq!(limiter.current_gain(), 1.0);

        let mut buffer = stereo(1, 1.0);
        limiter.process_interleaved(&mut buffer);
        let ceiling = limiter.ceiling_linear();
        assert!(
            buffer[0].abs() <= ceiling + 1e-6,
            "first frame {} above {ceiling}",
            buffer[0]
        );
        assert!((limiter.current_gain() - ceiling).abs() < 1e-4);
    }

    #[test]
    fn disabled_limiter_is_a_no_op() {
        let cfg = DspConfig::default();
        let mut limiter = Limiter::from_config(&cfg, SR).expect("limiter");
        assert!(!limiter.is_enabled());
        let mut buffer = stereo(8, 2.0);
        limiter.process_interleaved(&mut buffer);
        assert!(buffer.iter().all(|s| (*s - 2.0).abs() < 1e-6));
    }

    #[test]
    fn invalid_ceiling_is_rejected() {
        assert!(matches!(
            Limiter::linear_from_db(1.0),
            Err(DspError::InvalidParameter { .. })
        ));
        assert!(matches!(
            Limiter::linear_from_db(f32::NAN),
            Err(DspError::InvalidParameter { .. })
        ));
        assert!(Limiter::linear_from_db(MAX_CEILING_DB).is_ok());
        assert!(Limiter::linear_from_db(MIN_CEILING_DB).is_ok());
    }
}
