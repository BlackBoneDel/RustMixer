//! Noise gate with attack / hold / release envelope.
//!
//! The gate opens when the frame peak rises above `threshold_db` and closes
//! again once the peak has stayed below the threshold for `hold_ms`. Opening
//! and closing are both smoothed (`attack_ms` / `release_ms`) so the gate does
//! not click on ambient noise.
//!
//! Defaults come from `DspConfig` (§3.2): threshold `-60 dB`, attack `5 ms`,
//! hold `50 ms`, release `100 ms`. The stage is bypassed unless
//! `DspConfig::gate_enabled` is set.

#![allow(clippy::arithmetic_side_effects)]

use crate::error::DspError;
use crate::gain::{CHANNELS, MAX_SAMPLE_RATE_HZ, MIN_SAMPLE_RATE_HZ};
use crate::types::DspConfig;

/// Lowest accepted threshold, in dBFS.
pub const MIN_THRESHOLD_DB: f32 = -96.0;

/// Highest accepted threshold, in dBFS.
pub const MAX_THRESHOLD_DB: f32 = 0.0;

/// Range accepted for attack, hold and release times, in milliseconds.
pub const MIN_TIME_MS: f32 = 0.0;
/// Range accepted for attack, hold and release times, in milliseconds.
pub const MAX_TIME_MS: f32 = 5_000.0;

/// Noise gate with smoothed open/close and a hold timer.
#[derive(Debug, Clone)]
pub struct Gate {
    /// Threshold as a linear amplitude.
    threshold: f32,
    /// Per-frame gain increment while opening (gain units per frame).
    attack_step: f32,
    /// Per-frame gain decrement while closing (gain units per frame).
    release_step: f32,
    /// Hold duration in frames once the signal drops below the threshold.
    hold_frames: u32,
    /// Frames still to be held open.
    hold_left: u32,
    /// Current gate gain in `0.0..=1.0`.
    gain: f32,
    /// Whether the gate is currently commanded open.
    open: bool,
    /// Whether the stage is bypassed.
    enabled: bool,
}

impl Gate {
    /// Creates a gate with the defaults from [`DspConfig::default`].
    ///
    /// # Errors
    ///
    /// Returns [`DspError::InvalidParameter`] when the sample rate is out of
    /// range or the configured times are invalid.
    pub fn new(sample_rate_hz: u32) -> Result<Self, DspError> {
        let mut gate = Self::from_config(&DspConfig::default(), sample_rate_hz)?;
        gate.enabled = true;
        Ok(gate)
    }

    /// Creates a gate configured from `cfg`.
    ///
    /// # Errors
    ///
    /// Returns [`DspError::InvalidParameter`] for an invalid sample rate,
    /// threshold or time constant.
    pub fn from_config(cfg: &DspConfig, sample_rate_hz: u32) -> Result<Self, DspError> {
        if !(MIN_SAMPLE_RATE_HZ..=MAX_SAMPLE_RATE_HZ).contains(&sample_rate_hz) {
            return Err(DspError::InvalidParameter {
                field: "sample_rate_hz",
                value: f64::from(sample_rate_hz),
                constraint: "8000..=192000 Hz",
            });
        }
        let threshold = Self::linear_from_db(cfg.gate_threshold_db)?;
        let attack_step = Self::step_for(cfg.gate_attack_ms, sample_rate_hz, "gate_attack_ms")?;
        let hold_frames = Self::frames_for(cfg.gate_hold_ms, sample_rate_hz, "gate_hold_ms")?;
        let release_step = Self::step_for(cfg.gate_release_ms, sample_rate_hz, "gate_release_ms")?;

        Ok(Self {
            threshold,
            attack_step,
            release_step,
            hold_frames,
            hold_left: 0,
            gain: 0.0,
            open: false,
            enabled: cfg.gate_enabled,
        })
    }

    /// Converts a threshold in dBFS to a linear amplitude.
    ///
    /// # Errors
    ///
    /// Returns [`DspError::InvalidParameter`] when `threshold_db` is NaN,
    /// `+inf` or outside `-96.0..=0.0 dBFS`.
    pub fn linear_from_db(threshold_db: f32) -> Result<f32, DspError> {
        if !threshold_db.is_finite()
            || !(MIN_THRESHOLD_DB..=MAX_THRESHOLD_DB).contains(&threshold_db)
        {
            return Err(DspError::InvalidParameter {
                field: "gate_threshold_db",
                value: f64::from(threshold_db),
                constraint: "-96.0..=0.0 dBFS",
            });
        }
        Ok(10.0_f32.powf(threshold_db / 20.0))
    }

    /// Enables or bypasses the stage without rebuilding it.
    pub fn set_enabled(&mut self, enabled: bool) {
        self.enabled = enabled;
        if !enabled {
            self.gain = 1.0;
            self.open = true;
            self.hold_left = 0;
        }
    }

    /// Returns `true` when the stage is processing audio.
    #[must_use]
    pub fn is_enabled(&self) -> bool {
        self.enabled
    }

    /// Returns `true` while the gate is commanded open (including hold).
    #[must_use]
    pub fn is_open(&self) -> bool {
        self.open || self.gain > 0.0
    }

    /// Current gate gain in `0.0..=1.0` (`1.0` = fully open).
    #[must_use]
    pub fn current_gain(&self) -> f32 {
        self.gain
    }

    /// Applies the gate in place to interleaved stereo frames.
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

            if peak >= self.threshold {
                self.open = true;
                self.hold_left = self.hold_frames;
            } else if self.hold_left > 0 {
                self.hold_left -= 1;
            } else {
                self.open = false;
            }

            if self.open {
                self.gain = (self.gain + self.attack_step).min(1.0);
            } else {
                self.gain = (self.gain - self.release_step).max(0.0);
            }

            for sample in frame.iter_mut() {
                *sample *= self.gain;
            }
        }
    }

    /// Converts a duration in milliseconds to a per-frame linear gain step.
    fn step_for(ms: f32, sample_rate_hz: u32, field: &'static str) -> Result<f32, DspError> {
        if !ms.is_finite() || !(MIN_TIME_MS..=MAX_TIME_MS).contains(&ms) {
            return Err(DspError::InvalidParameter {
                field,
                value: f64::from(ms),
                constraint: "0.0..=5000.0 ms",
            });
        }
        if ms == 0.0 {
            // An instantaneous attack/release is a hard step.
            return Ok(1.0);
        }
        #[allow(clippy::cast_precision_loss)]
        let frames = (sample_rate_hz as f32) * ms / 1_000.0;
        Ok((1.0 / frames).min(1.0))
    }

    /// Converts a hold duration in milliseconds to whole frames.
    fn frames_for(ms: f32, sample_rate_hz: u32, field: &'static str) -> Result<u32, DspError> {
        if !ms.is_finite() || !(MIN_TIME_MS..=MAX_TIME_MS).contains(&ms) {
            return Err(DspError::InvalidParameter {
                field,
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
    use super::{Gate, MAX_THRESHOLD_DB, MIN_THRESHOLD_DB};
    use crate::error::DspError;
    use crate::types::DspConfig;

    const SR: u32 = 48_000;

    #[test]
    fn loud_signal_opens_the_gate() {
        let mut gate = Gate::new(SR).expect("gate");
        let mut buffer = vec![0.5_f32; 2 * 1_000];
        gate.process_interleaved(&mut buffer);
        // After the 5 ms attack (240 frames) the gate is fully open, and the
        // settled tail passes through untouched.
        assert!((gate.current_gain() - 1.0).abs() < 1e-6);
        assert!(buffer[2 * 999].is_finite());
        assert!((buffer[2 * 999] - 0.5).abs() < 1e-3);
        assert!((buffer[2 * 500] - 0.5).abs() < 1e-3);
    }

    #[test]
    fn a_signal_just_over_threshold_opens_the_gate() {
        // Threshold -40 dBFS is 0.01 linear; 0.011 is only 0.83 dB above it.
        let mut cfg = DspConfig::default();
        cfg.gate_enabled = true;
        cfg.gate_threshold_db = -40.0;
        let mut gate = Gate::from_config(&cfg, SR).expect("gate");
        let mut buffer = vec![0.011_f32; 2 * 480];
        gate.process_interleaved(&mut buffer);
        assert!(
            gate.current_gain() > 0.9,
            "signal just above threshold did not open the gate: {}",
            gate.current_gain()
        );

        // The same -40 dBFS threshold keeps the gate shut for 0.009 (-40.9 dBFS).
        let mut closed = Gate::from_config(&cfg, SR).expect("gate");
        let mut low = vec![0.009_f32; 2 * 480];
        closed.process_interleaved(&mut low);
        assert_eq!(closed.current_gain(), 0.0);
        assert!(low.iter().all(|s| *s == 0.0));
    }

    #[test]
    fn silence_closes_the_gate_after_hold() {
        let mut gate = Gate::new(SR).expect("gate");
        // Open the gate first with a loud burst, then feed a quiet signal for
        // longer than hold (50 ms) + release (100 ms) = 7200 frames.
        let mut loud = vec![0.5_f32; 2 * 480];
        gate.process_interleaved(&mut loud);
        assert!((gate.current_gain() - 1.0).abs() < 1e-6);

        let mut quiet = vec![1.0e-5_f32; 2 * 12_000];
        gate.process_interleaved(&mut quiet);
        assert!(
            gate.current_gain() < 1e-3,
            "gate still open: {}",
            gate.current_gain()
        );
        assert!(quiet[2 * 11_999].abs() < 1.0e-7);
    }

    #[test]
    fn disabled_gate_is_a_no_op() {
        let cfg = DspConfig::default();
        let mut gate = Gate::from_config(&cfg, SR).expect("gate");
        assert!(!gate.is_enabled());
        let mut buffer = vec![0.01_f32; 16];
        gate.process_interleaved(&mut buffer);
        assert!(buffer.iter().all(|s| (*s - 0.01).abs() < 1e-6));
    }

    #[test]
    fn invalid_config_is_rejected() {
        assert!(matches!(
            Gate::linear_from_db(1.0),
            Err(DspError::InvalidParameter { .. })
        ));
        assert!(Gate::linear_from_db(MIN_THRESHOLD_DB).is_ok());
        assert!(Gate::linear_from_db(MAX_THRESHOLD_DB).is_ok());

        let mut cfg = DspConfig::default();
        cfg.gate_attack_ms = -1.0;
        assert!(Gate::from_config(&cfg, SR).is_err());
        assert!(Gate::from_config(&cfg, 100).is_err());
    }
}
