//! Soft-knee dynamic range compressor.
//!
//! Gain computation happens in the dB domain against the frame peak. A soft
//! knee of `comp_knee_db` (default `3 dB`) blends the ratio smoothly around
//! `comp_threshold_db` (default `-18 dB`). The gain reduction is smoothed with
//! the configured attack/release and a hold timer keeps the compressor from
//! "breathing" on short transients.
//!
//! The detector is the same link-1 stereo peak used by the limiter so both
//! stages agree on what "level" means.

#![allow(clippy::arithmetic_side_effects)]

use crate::error::DspError;
use crate::gain::{CHANNELS, MAX_SAMPLE_RATE_HZ, MIN_SAMPLE_RATE_HZ};
use crate::types::DspConfig;

/// Lowest accepted threshold, in dBFS.
pub const MIN_THRESHOLD_DB: f32 = -96.0;
/// Highest accepted threshold, in dBFS.
pub const MAX_THRESHOLD_DB: f32 = 0.0;

/// Accepted compression ratios: `1.0` = no compression.
pub const MIN_RATIO: f32 = 1.0;
/// Highest accepted compression ratio.
pub const MAX_RATIO: f32 = 100.0;

/// Accepted knee widths, in dB (`0` = hard knee).
pub const MIN_KNEE_DB: f32 = 0.0;
/// Widest accepted knee, in dB.
pub const MAX_KNEE_DB: f32 = 24.0;

/// Accepted attack/hold/release durations, in milliseconds.
pub const MIN_TIME_MS: f32 = 0.0;
/// Longest accepted duration, in milliseconds.
pub const MAX_TIME_MS: f32 = 5_000.0;

/// Soft-knee stereo-linked compressor.
#[derive(Debug, Clone)]
pub struct Compressor {
    /// Threshold in dBFS.
    threshold_db: f32,
    /// Compression ratio (>= 1.0).
    ratio: f32,
    /// Knee width in dB.
    knee_db: f32,
    /// Attack time constant as an exponential coefficient.
    attack_coeff: f32,
    /// Release time constant as an exponential coefficient.
    release_coeff: f32,
    /// Hold duration in frames.
    hold_frames: u32,
    /// Frames remaining in the hold period.
    hold_left: u32,
    /// Current gain reduction in dB (<= 0.0).
    gain_db: f32,
    /// Whether the stage is bypassed.
    enabled: bool,
}

impl Compressor {
    /// Creates a compressor with the defaults from [`DspConfig::default`].
    ///
    /// # Errors
    ///
    /// Returns [`DspError::InvalidParameter`] for an invalid sample rate or
    /// default time constant.
    pub fn new(sample_rate_hz: u32) -> Result<Self, DspError> {
        let mut comp = Self::from_config(&DspConfig::default(), sample_rate_hz)?;
        comp.enabled = true;
        Ok(comp)
    }

    /// Creates a compressor configured from `cfg`.
    ///
    /// # Errors
    ///
    /// Returns [`DspError::InvalidParameter`] when the sample rate, threshold,
    /// ratio, knee or any time constant is out of range.
    pub fn from_config(cfg: &DspConfig, sample_rate_hz: u32) -> Result<Self, DspError> {
        if !(MIN_SAMPLE_RATE_HZ..=MAX_SAMPLE_RATE_HZ).contains(&sample_rate_hz) {
            return Err(DspError::InvalidParameter {
                field: "sample_rate_hz",
                value: f64::from(sample_rate_hz),
                constraint: "8000..=192000 Hz",
            });
        }
        let threshold_db = cfg.comp_threshold_db;
        if !threshold_db.is_finite()
            || !(MIN_THRESHOLD_DB..=MAX_THRESHOLD_DB).contains(&threshold_db)
        {
            return Err(DspError::InvalidParameter {
                field: "comp_threshold_db",
                value: f64::from(threshold_db),
                constraint: "-96.0..=0.0 dBFS",
            });
        }
        let ratio = cfg.comp_ratio;
        if !ratio.is_finite() || !(MIN_RATIO..=MAX_RATIO).contains(&ratio) {
            return Err(DspError::InvalidParameter {
                field: "comp_ratio",
                value: f64::from(ratio),
                constraint: "1.0..=100.0",
            });
        }
        let knee_db = cfg.comp_knee_db;
        if !knee_db.is_finite() || !(MIN_KNEE_DB..=MAX_KNEE_DB).contains(&knee_db) {
            return Err(DspError::InvalidParameter {
                field: "comp_knee_db",
                value: f64::from(knee_db),
                constraint: "0.0..=24.0 dB",
            });
        }
        let attack_coeff = Self::time_coeff(cfg.comp_attack_ms, sample_rate_hz, "comp_attack_ms")?;
        let release_coeff =
            Self::time_coeff(cfg.comp_release_ms, sample_rate_hz, "comp_release_ms")?;
        let hold_frames = Self::hold_frames(cfg.comp_hold_ms, sample_rate_hz)?;

        Ok(Self {
            threshold_db,
            ratio,
            knee_db,
            attack_coeff,
            release_coeff,
            hold_frames,
            hold_left: 0,
            gain_db: 0.0,
            enabled: cfg.comp_enabled,
        })
    }

    /// Enables or bypasses the stage without rebuilding it.
    pub fn set_enabled(&mut self, enabled: bool) {
        self.enabled = enabled;
        if !enabled {
            self.gain_db = 0.0;
            self.hold_left = 0;
        }
    }

    /// Returns `true` when the stage is processing audio.
    #[must_use]
    pub fn is_enabled(&self) -> bool {
        self.enabled
    }

    /// Current gain reduction in dB (always `<= 0.0`).
    #[must_use]
    pub fn current_gain_db(&self) -> f32 {
        self.gain_db
    }

    /// Computes the steady-state gain reduction, in dB, for a detector level.
    ///
    /// This is the static transfer curve: `0 dB` below threshold, `level -
    /// threshold` over `ratio - 1` above it, and a quadratic blend across the
    /// knee. The result is always `<= 0.0`.
    #[must_use]
    pub fn static_gain_db(&self, level_db: f32) -> f32 {
        let over = level_db - self.threshold_db;
        let half_knee = self.knee_db / 2.0;
        let slope = 1.0 - 1.0 / self.ratio;

        if self.knee_db > 0.0 && over > -half_knee && over < half_knee {
            // Soft knee: quadratic interpolation between the two slopes.
            let x = over + half_knee;
            -(slope * x * x / (2.0 * self.knee_db))
        } else if over >= half_knee {
            -(over * slope)
        } else {
            0.0
        }
    }

    /// Applies the compressor in place to interleaved stereo frames.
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

            let target_db = if peak > 1.0e-9 {
                self.static_gain_db(20.0 * peak.log10())
            } else {
                0.0
            };

            if target_db < self.gain_db {
                // More reduction requested: attack (immediate when attack = 0).
                self.gain_db += (target_db - self.gain_db) * (1.0 - self.attack_coeff);
                self.hold_left = self.hold_frames;
            } else if self.hold_left > 0 {
                self.hold_left -= 1;
            } else {
                // Recover toward the target via the release constant.
                self.gain_db += (target_db - self.gain_db) * (1.0 - self.release_coeff);
            }

            // Never compress less than the current curve demands (keeps the
            // static curve a bound so a transient can not slip through).
            if self.gain_db > target_db {
                self.gain_db = target_db;
            }

            let linear = 10.0_f32.powf(self.gain_db / 20.0);
            for sample in frame.iter_mut() {
                *sample *= linear;
            }
        }
    }

    /// Computes the per-frame exponential smoothing coefficient for `ms`.
    fn time_coeff(ms: f32, sample_rate_hz: u32, field: &'static str) -> Result<f32, DspError> {
        if !ms.is_finite() || !(MIN_TIME_MS..=MAX_TIME_MS).contains(&ms) {
            return Err(DspError::InvalidParameter {
                field,
                value: f64::from(ms),
                constraint: "0.0..=5000.0 ms",
            });
        }
        if ms == 0.0 {
            return Ok(0.0);
        }
        #[allow(clippy::cast_precision_loss)]
        let frames = (sample_rate_hz as f32) * ms / 1_000.0;
        Ok((-1.0 / frames.max(1.0)).exp())
    }

    /// Converts the hold duration to whole frames.
    fn hold_frames(ms: f32, sample_rate_hz: u32) -> Result<u32, DspError> {
        if !ms.is_finite() || !(MIN_TIME_MS..=MAX_TIME_MS).contains(&ms) {
            return Err(DspError::InvalidParameter {
                field: "comp_hold_ms",
                value: f64::from(ms),
                constraint: "0.0..=5000.0 ms",
            });
        }
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let frames = ((sample_rate_hz as f32) * ms / 1_000.0).round() as u32;
        Ok(frames)
    }
}

#[cfg(test)]
// Test code relaxes the production lint policy for readability (§6.2 allows
// local `#[allow]` with a justification); tests use `expect` / `unwrap`
// (§4.1 permits them under `#[cfg(test)]`).
#[allow(
    clippy::arithmetic_side_effects,
    clippy::expect_used,
    clippy::missing_docs_in_private_items,
    clippy::panic,
    clippy::unwrap_used
)]
mod tests {
    use super::{
        Compressor, MAX_KNEE_DB, MAX_RATIO, MAX_THRESHOLD_DB, MIN_KNEE_DB, MIN_RATIO,
        MIN_THRESHOLD_DB,
    };
    use crate::error::DspError;
    use crate::types::DspConfig;

    const SR: u32 = 48_000;

    fn steady_state(cfg: &DspConfig, level: f32, frames: usize) -> f32 {
        let mut comp = Compressor::from_config(cfg, SR).expect("comp");
        let mut buffer = vec![level; frames * 2];
        comp.process_interleaved(&mut buffer);
        comp.current_gain_db()
    }

    #[test]
    fn below_threshold_is_transparent() {
        let mut cfg = DspConfig::default();
        cfg.comp_enabled = true;
        let gain = steady_state(&cfg, 0.01, 4_800);
        assert!(gain.abs() < 1e-3, "unexpected reduction {gain}");
    }

    #[test]
    fn ratio_limits_the_output() {
        let mut cfg = DspConfig::default();
        cfg.comp_enabled = true;
        cfg.comp_knee_db = 0.0;
        // 0 dBFS input, -18 dB threshold, 4:1 ratio => 18 dB - 18/4 = -13.5 dB.
        let gain = steady_state(&cfg, 1.0, 4_800);
        assert!((gain + 13.5).abs() < 0.2, "gain {gain}");
    }

    #[test]
    fn soft_knee_blends_around_threshold() {
        let mut cfg = DspConfig::default();
        cfg.comp_enabled = true;
        cfg.comp_knee_db = 6.0;
        let comp = Compressor::from_config(&cfg, SR).expect("comp");
        // Exactly at the threshold the soft knee already reduces by 1/2 of
        // the knee slope contribution: slope=0.75, x=3 => -(0.75*9/12)= -0.5625.
        let at_threshold = comp.static_gain_db(cfg.comp_threshold_db);
        assert!(at_threshold < -0.4 && at_threshold > -0.7, "{at_threshold}");
        // Far above the knee it follows the hard ratio.
        let above = comp.static_gain_db(cfg.comp_threshold_db + 12.0);
        assert!((above + 9.0).abs() < 0.1, "{above}");
    }

    #[test]
    fn release_recovers_after_loud_burst() {
        let mut cfg = DspConfig::default();
        cfg.comp_enabled = true;
        let mut comp = Compressor::from_config(&cfg, SR).expect("comp");
        let mut burst = vec![1.0_f32; 2 * 4_800];
        comp.process_interleaved(&mut burst);
        let reduced = comp.current_gain_db();
        assert!(reduced < -10.0, "burst not compressed: {reduced}");

        let mut quiet = vec![0.001_f32; 2 * 48_000];
        comp.process_interleaved(&mut quiet);
        assert!(comp.current_gain_db() > reduced + 5.0);
    }

    #[test]
    fn disabled_stage_is_a_no_op() {
        let cfg = DspConfig::default();
        let mut comp = Compressor::from_config(&cfg, SR).expect("comp");
        assert!(!comp.is_enabled());
        let mut buffer = vec![1.0_f32; 8];
        comp.process_interleaved(&mut buffer);
        assert!(buffer.iter().all(|s| (*s - 1.0).abs() < 1e-6));
    }

    #[test]
    fn invalid_config_is_rejected() {
        let mut cfg = DspConfig::default();
        cfg.comp_ratio = 0.5;
        assert!(matches!(
            Compressor::from_config(&cfg, SR),
            Err(DspError::InvalidParameter { .. })
        ));
        cfg = DspConfig::default();
        cfg.comp_knee_db = MAX_KNEE_DB + 1.0;
        assert!(Compressor::from_config(&cfg, SR).is_err());

        cfg = DspConfig::default();
        cfg.comp_threshold_db = MIN_THRESHOLD_DB;
        assert!(Compressor::from_config(&cfg, SR).is_ok());
        cfg.comp_threshold_db = MAX_THRESHOLD_DB;
        assert!(Compressor::from_config(&cfg, SR).is_ok());
        cfg.comp_ratio = MIN_RATIO;
        cfg.comp_knee_db = MIN_KNEE_DB;
        assert!(Compressor::from_config(&cfg, SR).is_ok());
        cfg.comp_ratio = MAX_RATIO;
        assert!(Compressor::from_config(&cfg, SR).is_ok());
        assert_eq!(MAX_RATIO, 100.0);
        cfg.comp_ratio = 101.0;
        assert!(matches!(
            Compressor::from_config(&cfg, SR),
            Err(DspError::InvalidParameter { .. })
        ));
        assert!(Compressor::from_config(&cfg, 10).is_err());
    }
}
