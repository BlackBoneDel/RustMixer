//! 4-band parametric EQ built from Robert Bristow-Johnson biquad sections.
//!
//! Each band in [`DspConfig::eq_bands`] becomes one second-order IIR section
//! running in transposed direct form II. Coefficients are recomputed once when
//! the stage is built (or when a band is updated), never on the audio path.
//!
//! The four default bands are `[LowCut, LowShelf, Peak, HighShelf]` (§3.2);
//! `EqFilterType::HighCut` is also supported for profiles that use a low-pass.
//! Filter types that do not use `gain_db` (`LowCut`, `HighCut`) ignore it, and
//! shelf types ignore `q`, exactly as documented on [`crate::types::EqBand`].

#![allow(clippy::arithmetic_side_effects)]

use crate::error::DspError;
use crate::gain::{CHANNELS, MAX_SAMPLE_RATE_HZ, MIN_SAMPLE_RATE_HZ};
use crate::types::{DspConfig, EqBand, EqFilterType};

/// Number of bands in the fixed 4-band EQ.
pub const BAND_COUNT: usize = 4;

/// Lowest accepted band frequency, in Hz.
pub const MIN_FREQ_HZ: f32 = 10.0;

/// Highest accepted band frequency, in Hz (`sample_rate / 2` is enforced per
/// band, this is the absolute ceiling for 96 kHz and below; at higher rates the
/// Nyquist limit still wins).
pub const MAX_FREQ_HZ: f32 = 20_000.0;

/// Accepted band gains, in dB.
pub const MIN_GAIN_DB: f32 = -24.0;
/// Highest accepted band gain, in dB.
pub const MAX_GAIN_DB: f32 = 24.0;

/// Accepted Q values for Peak / LowCut / HighCut bands.
pub const MIN_Q: f32 = 0.1;
/// Highest accepted Q value.
pub const MAX_Q: f32 = 20.0;

/// Normalised biquad coefficients (`a0` already divided out).
#[derive(Debug, Clone, Copy, PartialEq)]
struct BiquadCoeffs {
    /// Numerator coefficient for the current sample.
    b0: f32,
    /// Numerator coefficient for the previous sample.
    b1: f32,
    /// Numerator coefficient for the sample before that.
    b2: f32,
    /// Denominator coefficient for the previous output sample.
    a1: f32,
    /// Denominator coefficient for the output sample before that.
    a2: f32,
}

impl BiquadCoeffs {
    /// Identity (pass-through) coefficients.
    const fn identity() -> Self {
        Self {
            b0: 1.0,
            b1: 0.0,
            b2: 0.0,
            a1: 0.0,
            a2: 0.0,
        }
    }
}

/// One stereo biquad section with its own filter state (transposed DF-II).
#[derive(Debug, Clone, Copy)]
struct Biquad {
    /// Coefficients of this section.
    coeffs: BiquadCoeffs,
    /// State for the left channel: (z1, z2).
    left: [f32; 2],
    /// State for the right channel: (z1, z2).
    right: [f32; 2],
    /// Whether the section passes audio unchanged.
    bypass: bool,
}

impl Biquad {
    /// Builds a section from its coefficients; `bypass` passes audio unchanged.
    fn new(coeffs: BiquadCoeffs, bypass: bool) -> Self {
        Self {
            coeffs,
            left: [0.0; 2],
            right: [0.0; 2],
            bypass,
        }
    }

    /// Processes one frame `(left, right)` in place.
    fn process(&mut self, left: &mut f32, right: &mut f32) {
        if self.bypass {
            return;
        }
        let c = self.coeffs;
        *left = Self::tick(c, &mut self.left, *left);
        *right = Self::tick(c, &mut self.right, *right);
    }

    /// One transposed direct-form-II step.
    fn tick(c: BiquadCoeffs, state: &mut [f32; 2], input: f32) -> f32 {
        let output = c.b0 * input + state[0];
        state[0] = c.b1 * input - c.a1 * output + state[1];
        state[1] = c.b2 * input - c.a2 * output;
        output
    }

    /// Resets the delay memory (used when the EQ is reconfigured).
    fn reset(&mut self) {
        self.left = [0.0; 2];
        self.right = [0.0; 2];
    }
}

/// 4-band biquad equaliser.
#[derive(Debug, Clone)]
pub struct Eq {
    /// One filter section per band, in processing order.
    bands: [Biquad; BAND_COUNT],
    /// Whether the whole stage is bypassed.
    enabled: bool,
}

impl Eq {
    /// Creates a flat (but enabled) 4-band EQ at `sample_rate_hz`.
    ///
    /// # Errors
    ///
    /// Returns [`DspError::InvalidParameter`] when the sample rate is out of
    /// range.
    pub fn new(sample_rate_hz: u32) -> Result<Self, DspError> {
        let mut eq = Self::from_config(&DspConfig::default(), sample_rate_hz)?;
        eq.enabled = true;
        Ok(eq)
    }

    /// Creates an EQ configured from `cfg`.
    ///
    /// # Errors
    ///
    /// Returns [`DspError::InvalidParameter`] for an invalid sample rate or any
    /// band whose frequency, gain or Q is outside the accepted range.
    pub fn from_config(cfg: &DspConfig, sample_rate_hz: u32) -> Result<Self, DspError> {
        if !(MIN_SAMPLE_RATE_HZ..=MAX_SAMPLE_RATE_HZ).contains(&sample_rate_hz) {
            return Err(DspError::InvalidParameter {
                field: "sample_rate_hz",
                value: f64::from(sample_rate_hz),
                constraint: "8000..=192000 Hz",
            });
        }

        let mut bands = [Biquad::new(BiquadCoeffs::identity(), true); BAND_COUNT];
        for (slot, band) in bands.iter_mut().zip(cfg.eq_bands.iter()) {
            let coeffs = Self::design(band, sample_rate_hz)?;
            *slot = Biquad::new(coeffs, !band.enabled);
        }

        Ok(Self {
            bands,
            enabled: cfg.eq_enabled,
        })
    }

    /// Enables or bypasses the whole EQ stage without rebuilding it.
    pub fn set_enabled(&mut self, enabled: bool) {
        self.enabled = enabled;
    }

    /// Returns `true` when the stage is processing audio.
    #[must_use]
    pub fn is_enabled(&self) -> bool {
        self.enabled
    }

    /// Replaces one band and re-derives its coefficients.
    ///
    /// # Errors
    ///
    /// Returns [`DspError::InvalidParameter`] when `band_index >= 4` or the new
    /// band is invalid.
    pub fn set_band(
        &mut self,
        band_index: usize,
        band: &EqBand,
        sample_rate_hz: u32,
    ) -> Result<(), DspError> {
        if band_index >= BAND_COUNT {
            return Err(DspError::InvalidParameter {
                field: "band_index",
                #[allow(clippy::cast_precision_loss)]
                value: band_index as f64,
                constraint: "0..=3",
            });
        }
        let coeffs = Self::design(band, sample_rate_hz)?;
        let bypass = !band.enabled;
        if let Some(slot) = self.bands.get_mut(band_index) {
            *slot = Biquad::new(coeffs, bypass);
        }
        Ok(())
    }

    /// Returns the magnitude response of the enabled bands at `freq_hz`, in dB.
    ///
    /// Useful for the UI response curve and for tests. Disabled bands and a
    /// disabled stage contribute `0 dB`.
    #[must_use]
    pub fn magnitude_db(&self, freq_hz: f32, sample_rate_hz: u32) -> f32 {
        if !self.enabled || !freq_hz.is_finite() || freq_hz <= 0.0 || sample_rate_hz == 0 {
            return 0.0;
        }
        let omega = 2.0 * std::f32::consts::PI * freq_hz / sample_rate_hz as f32;
        let mut total_db = 0.0_f32;
        for band in &self.bands {
            if band.bypass {
                continue;
            }
            let c = band.coeffs;
            // Evaluate H(z) at z = e^{jw} using the real/imag parts of the
            // numerator and denominator polynomials.
            let cos1 = omega.cos();
            let sin1 = omega.sin();
            let cos2 = (2.0 * omega).cos();
            let sin2 = (2.0 * omega).sin();

            let num_re = c.b0 + c.b1 * cos1 + c.b2 * cos2;
            let num_im = -(c.b1 * sin1 + c.b2 * sin2);
            let den_re = 1.0 + c.a1 * cos1 + c.a2 * cos2;
            let den_im = -(c.a1 * sin1 + c.a2 * sin2);

            let num_mag2 = num_re * num_re + num_im * num_im;
            let den_mag2 = den_re * den_re + den_im * den_im;
            if den_mag2 > 0.0 && num_mag2 > 0.0 {
                total_db += 10.0 * (num_mag2 / den_mag2).log10();
            }
        }
        total_db
    }

    /// Applies the EQ in place to interleaved stereo frames.
    pub fn process_interleaved(&mut self, samples: &mut [f32]) {
        if !self.enabled {
            return;
        }
        for frame in samples.as_chunks_mut::<CHANNELS>().0 {
            let mut left = frame[0];
            let mut right = frame[1];
            for band in &mut self.bands {
                band.process(&mut left, &mut right);
            }
            frame[0] = left;
            frame[1] = right;
        }
    }

    /// Resets every section's delay memory.
    pub fn reset(&mut self) {
        for band in &mut self.bands {
            band.reset();
        }
    }

    /// Designs the biquad coefficients for one band (RBJ Audio EQ Cookbook).
    fn design(band: &EqBand, sample_rate_hz: u32) -> Result<BiquadCoeffs, DspError> {
        let nyquist = sample_rate_hz as f32 / 2.0;
        if !band.freq_hz.is_finite()
            || !(MIN_FREQ_HZ..=MAX_FREQ_HZ).contains(&band.freq_hz)
            || band.freq_hz >= nyquist
        {
            return Err(DspError::InvalidParameter {
                field: "eq_band.freq_hz",
                value: f64::from(band.freq_hz),
                constraint: "10.0..=20000.0 Hz and < sample_rate / 2",
            });
        }
        if !band.gain_db.is_finite() || !(MIN_GAIN_DB..=MAX_GAIN_DB).contains(&band.gain_db) {
            return Err(DspError::InvalidParameter {
                field: "eq_band.gain_db",
                value: f64::from(band.gain_db),
                constraint: "-24.0..=24.0 dB",
            });
        }
        if !band.q.is_finite() || !(MIN_Q..=MAX_Q).contains(&band.q) {
            return Err(DspError::InvalidParameter {
                field: "eq_band.q",
                value: f64::from(band.q),
                constraint: "0.1..=20.0",
            });
        }

        let w0 = 2.0 * std::f32::consts::PI * band.freq_hz / sample_rate_hz as f32;
        let cos_w0 = w0.cos();
        let sin_w0 = w0.sin();
        // Shelf filters use the slope parameter S in place of Q.
        let alpha_q = sin_w0 / (2.0 * band.q);
        let alpha_shelf = sin_w0 / 2.0 * ((2.0_f32).sqrt());
        let a = 10.0_f32.powf(band.gain_db / 40.0);
        let two_sqrt_a_alpha_shelf = 2.0 * a.sqrt() * alpha_shelf;

        let (b0, b1, b2, a0, a1, a2) = match band.filter_type {
            EqFilterType::LowCut => {
                // High-pass biquad (2nd order Butterworth-style with Q).
                let b1 = -(1.0 + cos_w0);
                let b0 = (1.0 + cos_w0) / 2.0;
                let b2 = b0;
                let a0 = 1.0 + alpha_q;
                let a1 = -2.0 * cos_w0;
                let a2 = 1.0 - alpha_q;
                (b0, b1, b2, a0, a1, a2)
            },
            EqFilterType::HighCut => {
                let b0 = (1.0 - cos_w0) / 2.0;
                let b1 = -(1.0 - cos_w0);
                let b2 = b0;
                let a0 = 1.0 + alpha_q;
                let a1 = -2.0 * cos_w0;
                let a2 = 1.0 - alpha_q;
                (b0, b1, b2, a0, a1, a2)
            },
            EqFilterType::LowShelf => {
                let b0 = a * ((a + 1.0) - (a - 1.0) * cos_w0 + two_sqrt_a_alpha_shelf);
                let b1 = 2.0 * a * ((a - 1.0) - (a + 1.0) * cos_w0);
                let b2 = a * ((a + 1.0) - (a - 1.0) * cos_w0 - two_sqrt_a_alpha_shelf);
                let a0 = (a + 1.0) + (a - 1.0) * cos_w0 + two_sqrt_a_alpha_shelf;
                let a1 = -2.0 * ((a - 1.0) + (a + 1.0) * cos_w0);
                let a2 = (a + 1.0) + (a - 1.0) * cos_w0 - two_sqrt_a_alpha_shelf;
                (b0, b1, b2, a0, a1, a2)
            },
            EqFilterType::HighShelf => {
                let b0 = a * ((a + 1.0) + (a - 1.0) * cos_w0 + two_sqrt_a_alpha_shelf);
                let b1 = -2.0 * a * ((a - 1.0) + (a + 1.0) * cos_w0);
                let b2 = a * ((a + 1.0) + (a - 1.0) * cos_w0 - two_sqrt_a_alpha_shelf);
                let a0 = (a + 1.0) - (a - 1.0) * cos_w0 + two_sqrt_a_alpha_shelf;
                let a1 = 2.0 * ((a - 1.0) - (a + 1.0) * cos_w0);
                let a2 = (a + 1.0) - (a - 1.0) * cos_w0 - two_sqrt_a_alpha_shelf;
                (b0, b1, b2, a0, a1, a2)
            },
            EqFilterType::Peak => {
                let b0 = 1.0 + alpha_q * a;
                let b1 = -2.0 * cos_w0;
                let b2 = 1.0 - alpha_q * a;
                let a0 = 1.0 + alpha_q / a;
                let a1 = -2.0 * cos_w0;
                let a2 = 1.0 - alpha_q / a;
                (b0, b1, b2, a0, a1, a2)
            },
        };

        if a0.abs() < f32::EPSILON {
            return Err(DspError::InvalidParameter {
                field: "eq_band",
                value: f64::from(band.freq_hz),
                constraint: "non-degenerate biquad",
            });
        }
        Ok(BiquadCoeffs {
            b0: b0 / a0,
            b1: b1 / a0,
            b2: b2 / a0,
            a1: a1 / a0,
            a2: a2 / a0,
        })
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
    use super::{Eq, BAND_COUNT, MAX_FREQ_HZ, MAX_GAIN_DB, MIN_FREQ_HZ, MIN_GAIN_DB};
    use crate::error::DspError;
    use crate::types::{DspConfig, EqBand, EqFilterType};

    const SR: u32 = 48_000;

    fn enabled_peak(cfg: &mut DspConfig, freq_hz: f32, gain_db: f32, q: f32) {
        cfg.eq_bands[2] = EqBand {
            filter_type: EqFilterType::Peak,
            freq_hz,
            gain_db,
            q,
            enabled: true,
        };
    }

    fn rms(buffer: &[f32]) -> f32 {
        let energy: f32 = buffer.iter().map(|s| s * s).sum();
        (energy / buffer.len() as f32).sqrt()
    }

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

    #[test]
    fn default_eq_is_flat_and_disabled() {
        let cfg = DspConfig::default();
        let mut eq = Eq::from_config(&cfg, SR).expect("eq");
        assert!(!eq.is_enabled());
        assert_eq!(eq.magnitude_db(1_000.0, SR), 0.0);

        let input = sine(1_000.0, 256, 0.5);
        let mut output = input.clone();
        eq.process_interleaved(&mut output);
        assert_eq!(input, output);
    }

    #[test]
    fn peek_band_boosts_its_centre_frequency() {
        let mut cfg = DspConfig::default();
        cfg.eq_enabled = true;
        enabled_peak(&mut cfg, 1_000.0, 6.0, 2.0);
        let eq = Eq::from_config(&cfg, SR).expect("eq");

        let at_centre = eq.magnitude_db(1_000.0, SR);
        assert!((at_centre - 6.0).abs() < 0.1, "centre gain {at_centre}");

        let far_below = eq.magnitude_db(100.0, SR);
        assert!(far_below.abs() < 0.5, "far below {far_below}");
    }

    #[test]
    fn cut_band_boosts_its_centre_frequency() {
        let mut cfg = DspConfig::default();
        cfg.eq_enabled = true;
        enabled_peak(&mut cfg, 1_000.0, -6.0, 2.0);
        let eq = Eq::from_config(&cfg, SR).expect("eq");
        let at_centre = eq.magnitude_db(1_000.0, SR);
        assert!((at_centre + 6.0).abs() < 0.1, "centre gain {at_centre}");
    }

    #[test]
    fn low_cut_attenuates_low_frequencies_in_time_domain() {
        let mut cfg = DspConfig::default();
        cfg.eq_enabled = true;
        cfg.eq_bands[0] = EqBand {
            filter_type: EqFilterType::LowCut,
            freq_hz: 2_000.0,
            gain_db: 0.0,
            q: 0.707,
            enabled: true,
        };
        let mut eq = Eq::from_config(&cfg, SR).expect("eq");

        let low_input = sine(100.0, 9_600, 0.5);
        let mut low_output = low_input.clone();
        eq.process_interleaved(&mut low_output);
        // Skip the transient and compare RMS over the settled tail.
        let tail = &low_output[4_800 * 2..];
        let low_rms = rms(tail);
        assert!(low_rms < 0.05, "low-cut left {low_rms} of a 100 Hz sine");

        eq.reset();
        let high_input = sine(10_000.0, 9_600, 0.5);
        let mut high_output = high_input.clone();
        eq.process_interleaved(&mut high_output);
        let high_rms = rms(&high_output[4_800 * 2..]);
        assert!(high_rms > 0.30, "low-cut damaged 10 kHz: {high_rms}");
    }

    #[test]
    fn shelves_shape_the_bottom_and_the_top() {
        let mut cfg = DspConfig::default();
        cfg.eq_enabled = true;
        cfg.eq_bands[1] = EqBand {
            filter_type: EqFilterType::LowShelf,
            freq_hz: 200.0,
            gain_db: 6.0,
            q: 0.707,
            enabled: true,
        };
        cfg.eq_bands[3] = EqBand {
            filter_type: EqFilterType::HighShelf,
            freq_hz: 8_000.0,
            gain_db: -6.0,
            q: 0.707,
            enabled: true,
        };
        let eq = Eq::from_config(&cfg, SR).expect("eq");

        let low_boost = eq.magnitude_db(20.0, SR);
        assert!((low_boost - 6.0).abs() < 0.5, "low shelf {low_boost}");
        let high_cut = eq.magnitude_db(20_000.0, SR);
        assert!((high_cut + 6.0).abs() < 0.5, "high shelf {high_cut}");
    }

    #[test]
    fn high_cut_attenuates_highs() {
        let mut cfg = DspConfig::default();
        cfg.eq_enabled = true;
        cfg.eq_bands[3] = EqBand {
            filter_type: EqFilterType::HighCut,
            freq_hz: 2_000.0,
            gain_db: 0.0,
            q: 0.707,
            enabled: true,
        };
        let eq = Eq::from_config(&cfg, SR).expect("eq");
        assert!(eq.magnitude_db(12_000.0, SR) < -15.0);
    }

    #[test]
    fn disabled_bands_contribute_nothing() {
        let mut cfg = DspConfig::default();
        cfg.eq_enabled = true;
        cfg.eq_bands[2] = EqBand {
            filter_type: EqFilterType::Peak,
            freq_hz: 1_000.0,
            gain_db: 12.0,
            q: 1.0,
            enabled: false,
        };
        let eq = Eq::from_config(&cfg, SR).expect("eq");
        assert!(eq.magnitude_db(1_000.0, SR).abs() < 1e-6);
    }

    #[test]
    fn set_band_updates_the_response() {
        let cfg = DspConfig::default();
        let mut eq = Eq::from_config(&cfg, SR).expect("eq");
        eq.set_enabled(true);
        let band = EqBand {
            filter_type: EqFilterType::Peak,
            freq_hz: 1_000.0,
            gain_db: 9.0,
            q: 1.5,
            enabled: true,
        };
        eq.set_band(2, &band, SR).expect("set band");
        assert!((eq.magnitude_db(1_000.0, SR) - 9.0).abs() < 0.1);
        assert!(matches!(
            eq.set_band(BAND_COUNT, &band, SR),
            Err(DspError::InvalidParameter { .. })
        ));
    }

    #[test]
    fn invalid_bands_are_rejected() {
        let mut cfg = DspConfig::default();
        cfg.eq_bands[2].freq_hz = MIN_FREQ_HZ - 1.0;
        assert!(matches!(
            Eq::from_config(&cfg, SR),
            Err(DspError::InvalidParameter { .. })
        ));
        cfg = DspConfig::default();
        cfg.eq_bands[2].freq_hz = SR as f32 / 2.0;
        assert!(Eq::from_config(&cfg, SR).is_err());
        cfg = DspConfig::default();
        cfg.eq_bands[2].freq_hz = MAX_FREQ_HZ;
        cfg.eq_bands[2].gain_db = MAX_GAIN_DB + 1.0;
        assert!(Eq::from_config(&cfg, SR).is_err());
        cfg.eq_bands[2].gain_db = MIN_GAIN_DB;
        assert!(Eq::from_config(&cfg, SR).is_ok());
        assert!(Eq::from_config(&cfg, 100).is_err());
    }
}
