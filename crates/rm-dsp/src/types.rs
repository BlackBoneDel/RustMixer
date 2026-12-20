// crates/rm-dsp/src/types.rs
//
// DSP configuration types. These are serializable for profile persistence.
// rm-dsp has ZERO OS dependencies — no windows crate, no WASAPI, no std::thread.

// ==============================================================================
// DSP CONFIGURATION PER CHANNEL
// Product 1: only Gain is active. Product 2: full chain.
// ==============================================================================

/// Complete DSP chain configuration for one channel.
/// Serializable for profile storage. All fields are f32 or bool (Copy-able).
#[derive(Debug, Clone, Copy, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct DspConfig {
    // --- Gain (Product 1) ---
    /// Additional gain in dB. 0.0 = unity gain. Range: -inf..=+12.0 dB.
    pub gain_db: f32,

    // --- Brick Wall Limiter (Product 2) ---
    /// Whether the brick wall limiter is active.
    pub limiter_enabled: bool,
    /// Limiter ceiling in dBFS. Default: -0.1
    pub limiter_ceiling_db: f32,

    // --- Noise Gate (Product 2) ---
    /// Whether the noise gate is active.
    pub gate_enabled: bool,
    /// Gate open threshold in dBFS. Default: -60.0
    pub gate_threshold_db: f32,
    /// Gate attack time in ms. Default: 5.0
    pub gate_attack_ms: f32,
    /// Gate hold time in ms. Default: 50.0
    pub gate_hold_ms: f32,
    /// Gate release time in ms. Default: 100.0
    pub gate_release_ms: f32,

    // --- Compressor (Product 2) ---
    /// Whether the compressor is active.
    pub comp_enabled: bool,
    /// Compressor threshold in dBFS. Default: -18.0
    pub comp_threshold_db: f32,
    /// Compression ratio (N:1). Default: 4.0
    pub comp_ratio: f32,
    /// Compressor attack time in ms. Default: 10.0
    pub comp_attack_ms: f32,
    /// Compressor hold time in ms. Default: 100.0
    pub comp_hold_ms: f32,
    /// Compressor release time in ms. Default: 200.0
    pub comp_release_ms: f32,
    /// Soft knee width in dB. Default: 3.0
    pub comp_knee_db: f32,

    // --- 4-band parametric EQ, biquad IIR (Product 2) ---
    /// Whether the EQ stage is active.
    pub eq_enabled: bool,
    /// Four EQ bands: [LowCut, LowShelf, Peak, HighShelf] by default.
    pub eq_bands: [EqBand; 4],

    // --- De-esser (Product 2) ---
    /// Whether the de-esser is active.
    pub deesser_enabled: bool,
    /// Center frequency of the de-esser in Hz. Default: 7000.0
    pub deesser_freq_hz: f32,
    /// De-esser activation threshold in dBFS. Default: -12.0
    pub deesser_threshold_db: f32,

    // --- Audio Ducking — this channel as TRIGGER ---
    /// If true, this channel's audio triggers ducking on target channels.
    pub ducking_trigger: bool,

    // --- Audio Ducking — this channel as TARGET ---
    /// If true, this channel is attenuated when a trigger channel is active.
    pub ducking_target: bool,
    /// RMS trigger threshold in dBFS. Default: -30.0
    pub ducking_threshold_db: f32,
    /// Ducking attack ramp in ms. Default: 100.0
    pub ducking_attack_ms: f32,
    /// Hold time before ducking activates in ms (must be >= 200 ms). Default: 200.0
    pub ducking_hold_ms: f32,
    /// Ducking release ramp in ms. Default: 500.0
    pub ducking_release_ms: f32,
    /// Attenuation amount in dB (negative). Default: -12.0 (see §11.5)
    pub ducking_reduction_db: f32,
    /// Hysteresis in dB (entry threshold - exit threshold). Default: 3.0
    pub ducking_hysteresis_db: f32,
}

impl Default for DspConfig {
    fn default() -> Self {
        Self {
            gain_db: 0.0,
            limiter_enabled: false,
            limiter_ceiling_db: -0.1,
            gate_enabled: false,
            gate_threshold_db: -60.0,
            gate_attack_ms: 5.0,
            gate_hold_ms: 50.0,
            gate_release_ms: 100.0,
            comp_enabled: false,
            comp_threshold_db: -18.0,
            comp_ratio: 4.0,
            comp_attack_ms: 10.0,
            comp_hold_ms: 100.0,
            comp_release_ms: 200.0,
            comp_knee_db: 3.0,
            eq_enabled: false,
            eq_bands: [
                EqBand {
                    filter_type: EqFilterType::LowCut,
                    freq_hz: 80.0,
                    gain_db: 0.0,
                    q: 0.707,
                    enabled: false,
                },
                EqBand {
                    filter_type: EqFilterType::LowShelf,
                    freq_hz: 200.0,
                    gain_db: 0.0,
                    q: 0.707,
                    enabled: false,
                },
                EqBand {
                    filter_type: EqFilterType::Peak,
                    freq_hz: 1000.0,
                    gain_db: 0.0,
                    q: 1.0,
                    enabled: false,
                },
                EqBand {
                    filter_type: EqFilterType::HighShelf,
                    freq_hz: 8000.0,
                    gain_db: 0.0,
                    q: 0.707,
                    enabled: false,
                },
            ],
            deesser_enabled: false,
            deesser_freq_hz: 7000.0,
            deesser_threshold_db: -12.0,
            ducking_trigger: false,
            ducking_target: false,
            ducking_threshold_db: -30.0,
            ducking_attack_ms: 100.0,
            ducking_hold_ms: 200.0,
            ducking_release_ms: 500.0,
            ducking_reduction_db: -12.0, // Corrected from OCR errata "12.0" (see §11.5)
            ducking_hysteresis_db: 3.0,
        }
    }
}

/// One parametric EQ band.
#[derive(Debug, Clone, Copy, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct EqBand {
    /// Filter shape of this band.
    pub filter_type: EqFilterType,
    /// Center/corner frequency in Hz.
    pub freq_hz: f32,
    /// Band gain in dB (only for Peak and Shelf types). Unused for LowCut/HighCut.
    pub gain_db: f32,
    /// Q factor (only for Peak and LowCut/HighCut). Unused for Shelf types.
    pub q: f32,
    /// Whether this band is active.
    pub enabled: bool,
}

/// EQ filter shape.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum EqFilterType {
    /// High-pass filter (rolls off below freq_hz).
    LowCut,
    /// Low-shelf boost/cut.
    LowShelf,
    /// Parametric bell boost/cut.
    Peak,
    /// High-shelf boost/cut.
    HighShelf,
    /// Low-pass filter (rolls off above freq_hz).
    HighCut,
}
