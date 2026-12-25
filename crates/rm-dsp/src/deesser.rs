//! De-esser: frequency-selective dynamics on the sibilance band.
//!
//! A single band-pass biquad isolates the region around `deesser_freq_hz`
//! (default `7 kHz`) and measures its peak. When that band exceeds
//! `deesser_threshold_db` (default `-12 dBFS`) the *broadband* signal is
//! attenuated by the overshoot (up to [`MAX_REDUCTION_DB`]), using the same
//! attack/release smoothing style as the compressor. Because the detector runs
//! on the band-passed signal, unvoiced consonants are tamed while vowels and
//! low-frequency content are left alone.
//!
//! Both the detector band-pass and the gain reduction are stereo-linked: the
//! same reduction is applied to left and right so the stereo image does not
//! shift.

#![allow(clippy::arithmetic_side_effects)]

use crate::error::DspError;
use crate::gain::{CHANNELS, MAX_SAMPLE_RATE_HZ, MIN_SAMPLE_RATE_HZ};
use crate::types::DspConfig;

/// Lowest accepted detector centre frequency, in Hz.
pub const MIN_FREQ_HZ: f32 = 2_000.0;

/// Highest accepted detector centre frequency, in Hz.
pub const MAX_FREQ_HZ: f32 = 16_000.0;

/// Accepted detector threshold range, in dBFS.
pub const MIN_THRESHOLD_DB: f32 = -48.0;
/// Highest accepted detector threshold, in dBFS.
pub const MAX_THRESHOLD_DB: f32 = 0.0;

/// Q of the detector band-pass (roughly one octave wide).
pub const DETECTOR_Q: f32 = 1.4;

/// Maximum attenuation the de-esser can apply, in dB.
pub const MAX_REDUCTION_DB: f32 = 12.0;

/// Attack time constant, in milliseconds.
pub const ATTACK_MS: f32 = 1.0;

/// Release time constant, in milliseconds.
pub const RELEASE_MS: f32 = 60.0;

/// De-esser stage.
#[derive(Debug, Clone)]
pub struct DeEsser {
    /// Detector centre frequency in Hz.
    freq_hz: f32,
    /// Detector threshold in dBFS.
    threshold_db: f32,
    /// Sample rate in Hz (for coefficient updates).
    sample_rate_hz: u32,
    /// Band-pass biquad coefficient `b0` for the detector.
    b0: f32,
    /// Band-pass biquad coefficient `b1` for the detector.
    b1: f32,
    /// Band-pass biquad coefficient `b2` for the detector.
    b2: f32,
    /// Band-pass biquad coefficient `a1` for the detector.
    a1: f32,
    /// Band-pass biquad coefficient `a2` for the detector.
    a2: f32,
    /// Detector filter state (mono sum of the stereo frame).
    state: [f32; 2],
    /// Attack smoothing coefficient.
    attack_coeff: f32,
    /// Release smoothing coefficient.
    release_coeff: f32,
    /// Current gain reduction in dB (`<= 0.0`).
    gain_db: f32,
    /// Whether the stage is bypassed.
    enabled: bool,
}

impl DeEsser {
    /// Creates a de-esser with the defaults from [`DspConfig::default`].
    ///
    /// # Errors
    ///
    /// Returns [`DspError::InvalidParameter`] for an invalid sample rate or
    /// default frequency.
    pub fn new(sample_rate_hz: u32) -> Result<Self, DspError> {
        let mut deesser = Self::from_config(&DspConfig::default(), sample_rate_hz)?;
        deesser.enabled = true;
        Ok(deesser)
    }

    /// Creates a de-esser configured from `cfg`.
    ///
    /// # Errors
    ///
    /// Returns [`DspError::InvalidParameter`] for an invalid sample rate,
    /// centre frequency or threshold.
    pub fn from_config(cfg: &DspConfig, sample_rate_hz: u32) -> Result<Self, DspError> {
        if !(MIN_SAMPLE_RATE_HZ..=MAX_SAMPLE_RATE_HZ).contains(&sample_rate_hz) {
            return Err(DspError::InvalidParameter {
                field: "sample_rate_hz",
                value: f64::from(sample_rate_hz),
                constraint: "8000..=192000 Hz",
            });
        }
        let freq_hz = cfg.deesser_freq_hz;
        let nyquist = sample_rate_hz as f32 / 2.0;
        if !freq_hz.is_finite()
            || !(MIN_FREQ_HZ..=MAX_FREQ_HZ).contains(&freq_hz)
            || freq_hz >= nyquist
        {
            return Err(DspError::InvalidParameter {
                field: "deesser_freq_hz",
                value: f64::from(freq_hz),
                constraint: "2000.0 Hz ..< sample_rate / 2",
            });
        }
        let threshold_db = cfg.deesser_threshold_db;
        if !threshold_db.is_finite()
            || !(MIN_THRESHOLD_DB..=MAX_THRESHOLD_DB).contains(&threshold_db)
        {
            return Err(DspError::InvalidParameter {
                field: "deesser_threshold_db",
                value: f64::from(threshold_db),
                constraint: "-48.0..=0.0 dBFS",
            });
        }

        let (b0, b1, b2, a1, a2) = Self::bandpass_coeffs(freq_hz, sample_rate_hz);
        let attack_coeff = Self::time_coeff(ATTACK_MS, sample_rate_hz);
        let release_coeff = Self::time_coeff(RELEASE_MS, sample_rate_hz);

        Ok(Self {
            freq_hz,
            threshold_db,
            sample_rate_hz,
            b0,
            b1,
            b2,
            a1,
            a2,
            state: [0.0; 2],
            attack_coeff,
            release_coeff,
            gain_db: 0.0,
            enabled: cfg.deesser_enabled,
        })
    }

    /// Enables or bypasses the stage without rebuilding it.
    pub fn set_enabled(&mut self, enabled: bool) {
        self.enabled = enabled;
        if !enabled {
            self.gain_db = 0.0;
        }
    }

    /// Returns `true` when the stage is processing audio.
    #[must_use]
    pub fn is_enabled(&self) -> bool {
        self.enabled
    }

    /// Current gain reduction in dB (`<= 0.0`).
    #[must_use]
    pub fn current_gain_db(&self) -> f32 {
        self.gain_db
    }

    /// Returns the detector centre frequency in Hz.
    #[must_use]
    pub fn freq_hz(&self) -> f32 {
        self.freq_hz
    }

    /// Resets the detector filter state.
    pub fn reset(&mut self) {
        self.state = [0.0; 2];
        self.gain_db = 0.0;
    }

    /// Applies the de-esser in place to interleaved stereo frames.
    pub fn process_interleaved(&mut self, samples: &mut [f32]) {
        if !self.enabled {
            return;
        }
        for frame in samples.as_chunks_mut::<CHANNELS>().0 {
            // `as_chunks_mut::<CHANNELS>()` yields arrays of exactly `CHANNELS`
            // samples, so the pattern is irrefutable and binds both channels
            // without indexing (§6.2 denies `clippy::indexing_slicing`). Any
            // trailing partial chunk stays in the remainder and is ignored.
            let [left, right] = frame;
            let mono = (*left + *right) * 0.5;
            // Transposed direct form II band-pass for the detector. The state is
            // destructured for the same reason as the frame.
            let [state0, state1] = &mut self.state;
            let band = self.b0 * mono + *state0;
            *state0 = self.b1 * mono - self.a1 * band + *state1;
            *state1 = self.b2 * mono - self.a2 * band;

            let level_db = if band.abs() > 1.0e-9 {
                20.0 * band.abs().log10()
            } else {
                -120.0
            };
            let overshoot = (level_db - self.threshold_db).max(0.0);
            let target_db = -overshoot.min(MAX_REDUCTION_DB);

            let coeff = if target_db < self.gain_db {
                self.attack_coeff
            } else {
                self.release_coeff
            };
            self.gain_db += (target_db - self.gain_db) * (1.0 - coeff);
            if self.gain_db > 0.0 {
                self.gain_db = 0.0;
            }

            let linear = 10.0_f32.powf(self.gain_db / 20.0);
            for sample in frame.iter_mut() {
                *sample *= linear;
            }
        }
    }

    /// Computes RBJ constant-0 dB-peak-gain band-pass coefficients.
    fn bandpass_coeffs(freq_hz: f32, sample_rate_hz: u32) -> (f32, f32, f32, f32, f32) {
        let w0 = 2.0 * std::f32::consts::PI * freq_hz / sample_rate_hz as f32;
        let cos_w0 = w0.cos();
        let sin_w0 = w0.sin();
        let alpha = sin_w0 / (2.0 * DETECTOR_Q);
        let a0 = 1.0 + alpha;
        (
            alpha / a0,
            0.0,
            -alpha / a0,
            -2.0 * cos_w0 / a0,
            (1.0 - alpha) / a0,
        )
    }

    /// Exponential smoothing coefficient for a time constant in milliseconds.
    fn time_coeff(ms: f32, sample_rate_hz: u32) -> f32 {
        #[allow(clippy::cast_precision_loss)]
        let frames = (sample_rate_hz as f32) * ms / 1_000.0;
        (-1.0 / frames.max(1.0)).exp()
    }

    /// Returns the detector centre frequency used by `cfg`.
    #[must_use]
    pub fn configured_freq(cfg: &DspConfig) -> f32 {
        cfg.deesser_freq_hz
    }

    /// Returns the sample rate the stage was built for, in Hz.
    #[must_use]
    pub fn sample_rate_hz(&self) -> u32 {
        self.sample_rate_hz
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
    use super::{DeEsser, MAX_FREQ_HZ, MAX_THRESHOLD_DB, MIN_FREQ_HZ, MIN_THRESHOLD_DB};
    use crate::error::DspError;
    use crate::types::DspConfig;

    const SR: u32 = 48_000;

    fn sine(freq_hz: f32, frames: usize, amplitude: f32) -> Vec<f32> {
        let mut out = Vec::with_capacity(frames * 2);
        for n in 0..frames {
            let phase = 2.0 * std::f32::consts::PI * freq_hz * n as f32 / SR as f32;
            let value = amplitude * phase.sin();
            out.push(value);
            out.push(value);
        }
        out
    }

    fn rms_tail(buffer: &[f32], frames_skip: usize) -> f32 {
        let tail = &buffer[frames_skip * 2..];
        let energy: f32 = tail.iter().map(|s| s * s).sum();
        (energy / tail.len() as f32).sqrt()
    }

    #[test]
    fn sibilant_band_is_attenuated() {
        let mut cfg = DspConfig::default();
        cfg.deesser_enabled = true;
        let mut deesser = DeEsser::from_config(&cfg, SR).expect("de-esser");

        let input = sine(7_000.0, 4_800, 0.8);
        let mut output = input.clone();
        deesser.process_interleaved(&mut output);

        assert!(
            deesser.current_gain_db() < -3.0,
            "gain {}",
            deesser.current_gain_db()
        );
        let before = rms_tail(&input, 2_400);
        let after = rms_tail(&output, 2_400);
        assert!(after < before * 0.85, "before {before} after {after}");
    }

    #[test]
    fn heavy_sibilance_approaches_the_full_reduction() {
        // A full-scale 7 kHz tone far above the -12 dB threshold: the detector
        // saturates and the stage must approach MAX_REDUCTION_DB (12 dB), not
        // merely a token attenuation half that deep.
        let mut cfg = DspConfig::default();
        cfg.deesser_enabled = true;
        let mut deesser = DeEsser::from_config(&cfg, SR).expect("de-esser");
        let mut input = sine(7_000.0, 9_600, 1.0);
        deesser.process_interleaved(&mut input);
        let gain = deesser.current_gain_db();
        assert!(
            gain < -(super::MAX_REDUCTION_DB * 0.8),
            "sibilant reduction only {gain} dB of max -{}",
            super::MAX_REDUCTION_DB
        );
    }

    #[test]
    fn low_frequencies_pass_untouched() {
        let mut cfg = DspConfig::default();
        cfg.deesser_enabled = true;
        let mut deesser = DeEsser::from_config(&cfg, SR).expect("de-esser");

        let input = sine(300.0, 4_800, 0.8);
        let mut output = input.clone();
        deesser.process_interleaved(&mut output);

        let before = rms_tail(&input, 2_400);
        let after = rms_tail(&output, 2_400);
        let ratio_db = 20.0 * (after / before).log10();
        assert!(ratio_db > -0.5, "low band attenuated by {ratio_db} dB");
    }

    #[test]
    fn disabled_deesser_is_a_no_op() {
        let cfg = DspConfig::default();
        let mut deesser = DeEsser::from_config(&cfg, SR).expect("de-esser");
        assert!(!deesser.is_enabled());
        let mut buffer = sine(7_000.0, 256, 0.9);
        let original = buffer.clone();
        deesser.process_interleaved(&mut buffer);
        assert_eq!(original, buffer);
    }

    #[test]
    fn invalid_config_is_rejected() {
        let mut cfg = DspConfig::default();
        cfg.deesser_freq_hz = MIN_FREQ_HZ - 1.0;
        assert!(matches!(
            DeEsser::from_config(&cfg, SR),
            Err(DspError::InvalidParameter { .. })
        ));
        cfg = DspConfig::default();
        cfg.deesser_freq_hz = MAX_FREQ_HZ + 1.0;
        assert!(DeEsser::from_config(&cfg, SR).is_err());
        cfg = DspConfig::default();
        cfg.deesser_freq_hz = MAX_FREQ_HZ;
        cfg.deesser_threshold_db = MAX_THRESHOLD_DB;
        assert!(DeEsser::from_config(&cfg, SR).is_ok());
        cfg.deesser_threshold_db = MIN_THRESHOLD_DB;
        assert!(DeEsser::from_config(&cfg, SR).is_ok());
        cfg.deesser_threshold_db = 1.0;
        assert!(DeEsser::from_config(&cfg, SR).is_err());
        cfg = DspConfig::default();
        assert!(DeEsser::from_config(&cfg, 100).is_err());
    }
}
