//! Per-channel DSP editor model (Product 3, §4.4 of the implementation notes).
//!
//! The editor is a pure state machine over an owned [`DspConfig`]: it clones
//! the channel's persisted configuration, applies edits coming from the Slint
//! panel (stage toggles, parameter changes, EQ band edits), clamps every value
//! to the range published by the owning `rm-dsp` stage, and reports whether
//! the draft differs from the configuration it was opened with.
//!
//! Commit validation lives in [`DspEditor::validated`]: the draft is only
//! accepted when a [`rm_dsp::DspChain`] can be built from it at the canonical
//! sample rate, so a rejected draft can never reach the audio thread.

// clippy::indexing_slicing is denied crate-wide. The EQ band array in this
// module is indexed only through `get`/`get_mut`; the fixed-size loop over
// `eq_bands` uses iterators instead.

use rm_dsp::types::{DspConfig, EqBand};
use rm_dsp::DspError;
use rm_dsp::{compressor, deesser, ducking, eq, gain, gate, limiter};

/// Lowest gain the editor accepts, in dB. `rm-dsp` treats `-inf` as silence,
/// which a slider cannot represent, so the editor stops at -60 dB.
pub const EDITOR_MIN_GAIN_DB: f32 = -60.0;

/// Highest gain the editor accepts, in dB (matches `rm_dsp::gain::MAX_GAIN_DB`).
pub const EDITOR_MAX_GAIN_DB: f32 = gain::MAX_GAIN_DB;

/// Stage names accepted by [`DspEditor::set_stage_enabled`].
// §6.2 exception: read by the unit tests and by the Slint handlers,
// which `cargo clippy` does not analyse.
#[allow(dead_code)]
pub const STAGE_NAMES: [&str; 6] = ["gain", "gate", "deesser", "eq", "compressor", "limiter"];

/// Parameter names accepted by [`DspEditor::set_param`].
// §6.2 exception: read by the unit tests and by the Slint handlers,
// which `cargo clippy` does not analyse.
#[allow(dead_code)]
pub const PARAM_NAMES: [&str; 22] = [
    "gain_db",
    "limiter_ceiling_db",
    "gate_threshold_db",
    "gate_attack_ms",
    "gate_hold_ms",
    "gate_release_ms",
    "comp_threshold_db",
    "comp_ratio",
    "comp_attack_ms",
    "comp_hold_ms",
    "comp_release_ms",
    "comp_knee_db",
    "deesser_freq_hz",
    "deesser_threshold_db",
    "ducking_threshold_db",
    "ducking_attack_ms",
    "ducking_hold_ms",
    "ducking_release_ms",
    "ducking_reduction_db",
    "ducking_hysteresis_db",
    "ducking_trigger",
    "ducking_target",
];

/// EQ band field names accepted by [`DspEditor::set_eq_band`].
pub const EQ_FIELD_NAMES: [&str; 4] = ["freq_hz", "gain_db", "q", "enabled"];

/// Errors produced while editing or committing a DSP draft.
#[derive(Debug, Clone, PartialEq)]
pub enum EditError {
    /// The stage, parameter or EQ field name is not part of the editor model.
    UnknownField(String),
    /// The EQ band index is outside `0..4`.
    BandOutOfRange(usize),
    /// The value is not finite (NaN / infinity).
    NotFinite,
    /// The resulting configuration was rejected by `rm-dsp`.
    Rejected(String),
}

impl std::fmt::Display for EditError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::UnknownField(field) => write!(f, "unknown DSP field '{field}'"),
            Self::BandOutOfRange(index) => write!(f, "EQ band {index} is out of range"),
            Self::NotFinite => f.write_str("DSP value must be finite"),
            Self::Rejected(reason) => write!(f, "DSP configuration rejected: {reason}"),
        }
    }
}

impl std::error::Error for EditError {}

impl From<DspError> for EditError {
    fn from(error: DspError) -> Self {
        Self::Rejected(error.to_string())
    }
}

/// Draft of one channel's [`DspConfig`] while the editor panel is open.
#[derive(Debug, Clone, PartialEq)]
pub struct DspEditor {
    /// Index of the channel being edited in `AppState::channels`.
    channel_index: usize,
    /// Configuration the editor was opened with (dirty comparison baseline).
    baseline: DspConfig,
    /// Working copy edited by the panel controls.
    draft: DspConfig,
    /// Last non-zero gain the user configured, restored when the `"gain"`
    /// stage is toggled back on (toggling off stores `0.0` in the draft).
    last_gain_db: f32,
}

/// Gain used when the `"gain"` stage is enabled on a channel that never had
/// one configured, in dB.
pub const DEFAULT_ENABLED_GAIN_DB: f32 = 6.0;

// §6.2 exception: several of these methods are called by the unit
// tests and by the Slint handlers only, which `cargo clippy` does not
// analyse (no `--all-targets`).
#[allow(dead_code)]
impl DspEditor {
    /// Opens a draft for the channel at `channel_index` starting from `config`.
    #[must_use]
    pub fn new(channel_index: usize, config: DspConfig) -> Self {
        let last_gain_db = if config.gain_db.abs() > f32::EPSILON {
            config.gain_db
        } else {
            DEFAULT_ENABLED_GAIN_DB
        };
        Self {
            channel_index,
            baseline: config,
            draft: config,
            last_gain_db,
        }
    }

    /// Index of the channel being edited.
    #[must_use]
    pub const fn channel_index(&self) -> usize {
        self.channel_index
    }

    /// Current draft configuration.
    #[must_use]
    pub const fn draft(&self) -> &DspConfig {
        &self.draft
    }

    /// Configuration the editor was opened with.
    #[must_use]
    pub const fn baseline(&self) -> &DspConfig {
        &self.baseline
    }

    /// Returns `true` when the draft differs from the baseline.
    #[must_use]
    pub fn is_dirty(&self) -> bool {
        self.draft != self.baseline
    }

    /// Discards every edit by restoring the baseline.
    pub fn reset(&mut self) {
        self.draft = self.baseline;
    }

    /// Marks the current draft as the new baseline (after a successful commit).
    pub fn mark_committed(&mut self) {
        self.baseline = self.draft;
    }

    /// Enables or bypasses a stage (`gain`, `gate`, `deesser`, `eq`,
    /// `compressor`, `limiter`).
    ///
    /// The gain stage is always active in `rm-dsp` (a 0 dB gain is a
    /// pass-through), so toggling `"gain"` selects between unity and the
    /// currently configured `gain_db`.
    ///
    /// # Errors
    ///
    /// Returns [`EditError::UnknownField`] for any other stage name.
    pub fn set_stage_enabled(&mut self, stage: &str, enabled: bool) -> Result<(), EditError> {
        match stage {
            "gain" => self.draft.gain_db = if enabled { self.last_gain_db } else { 0.0 },
            "gate" => self.draft.gate_enabled = enabled,
            "deesser" => self.draft.deesser_enabled = enabled,
            "eq" => self.draft.eq_enabled = enabled,
            "compressor" => self.draft.comp_enabled = enabled,
            "limiter" => self.draft.limiter_enabled = enabled,
            other => return Err(EditError::UnknownField(other.to_owned())),
        }
        Ok(())
    }

    /// Returns `true` when a stage is currently enabled in the draft.
    #[must_use]
    pub fn stage_enabled(&self, stage: &str) -> bool {
        match stage {
            "gain" => self.draft.gain_db.abs() > f32::EPSILON,
            "gate" => self.draft.gate_enabled,
            "deesser" => self.draft.deesser_enabled,
            "eq" => self.draft.eq_enabled,
            "compressor" => self.draft.comp_enabled,
            "limiter" => self.draft.limiter_enabled,
            _ => false,
        }
    }

    /// Sets one numeric parameter of the draft, clamped to its stage range.
    ///
    /// # Errors
    ///
    /// Returns [`EditError::UnknownField`] for an unknown parameter name and
    /// [`EditError::NotFinite`] when `value` is NaN or infinite.
    pub fn set_param(&mut self, param: &str, value: f32) -> Result<(), EditError> {
        if !value.is_finite() {
            return Err(EditError::NotFinite);
        }
        let clamped = match param {
            "gain_db" => value.clamp(EDITOR_MIN_GAIN_DB, EDITOR_MAX_GAIN_DB),
            "limiter_ceiling_db" => value.clamp(limiter::MIN_CEILING_DB, limiter::MAX_CEILING_DB),
            "gate_threshold_db" => value.clamp(gate::MIN_THRESHOLD_DB, gate::MAX_THRESHOLD_DB),
            "gate_attack_ms" | "gate_hold_ms" | "gate_release_ms" => {
                value.clamp(gate::MIN_TIME_MS, gate::MAX_TIME_MS)
            },
            "comp_threshold_db" => {
                value.clamp(compressor::MIN_THRESHOLD_DB, compressor::MAX_THRESHOLD_DB)
            },
            "comp_ratio" => value.clamp(compressor::MIN_RATIO, compressor::MAX_RATIO),
            "comp_attack_ms" | "comp_hold_ms" | "comp_release_ms" => {
                value.clamp(compressor::MIN_TIME_MS, compressor::MAX_TIME_MS)
            },
            "comp_knee_db" => value.clamp(compressor::MIN_KNEE_DB, compressor::MAX_KNEE_DB),
            "deesser_freq_hz" => value.clamp(deesser::MIN_FREQ_HZ, deesser::MAX_FREQ_HZ),
            "deesser_threshold_db" => {
                value.clamp(deesser::MIN_THRESHOLD_DB, deesser::MAX_THRESHOLD_DB)
            },
            "ducking_threshold_db" => {
                value.clamp(ducking::MIN_THRESHOLD_DB, ducking::MAX_THRESHOLD_DB)
            },
            "ducking_attack_ms" | "ducking_release_ms" => value.clamp(0.0, ducking::MAX_TIME_MS),
            "ducking_hold_ms" => value.clamp(ducking::MIN_HOLD_MS, ducking::MAX_TIME_MS),
            "ducking_reduction_db" => {
                value.clamp(ducking::MIN_REDUCTION_DB, ducking::MAX_REDUCTION_DB)
            },
            "ducking_hysteresis_db" => {
                value.clamp(ducking::MIN_HYSTERESIS_DB, ducking::MAX_HYSTERESIS_DB)
            },
            "ducking_trigger" => {
                self.draft.ducking_trigger = value >= 0.5;
                return Ok(());
            },
            "ducking_target" => {
                self.draft.ducking_target = value >= 0.5;
                return Ok(());
            },
            other => return Err(EditError::UnknownField(other.to_owned())),
        };
        if param == "gain_db" && clamped.abs() > f32::EPSILON {
            self.last_gain_db = clamped;
        }
        self.write_param(param, clamped);
        Ok(())
    }

    /// Stores an already clamped parameter into the draft.
    fn write_param(&mut self, param: &str, value: f32) {
        match param {
            "gain_db" => self.draft.gain_db = value,
            "limiter_ceiling_db" => self.draft.limiter_ceiling_db = value,
            "gate_threshold_db" => self.draft.gate_threshold_db = value,
            "gate_attack_ms" => self.draft.gate_attack_ms = value,
            "gate_hold_ms" => self.draft.gate_hold_ms = value,
            "gate_release_ms" => self.draft.gate_release_ms = value,
            "comp_threshold_db" => self.draft.comp_threshold_db = value,
            "comp_ratio" => self.draft.comp_ratio = value,
            "comp_attack_ms" => self.draft.comp_attack_ms = value,
            "comp_hold_ms" => self.draft.comp_hold_ms = value,
            "comp_release_ms" => self.draft.comp_release_ms = value,
            "comp_knee_db" => self.draft.comp_knee_db = value,
            "deesser_freq_hz" => self.draft.deesser_freq_hz = value,
            "deesser_threshold_db" => self.draft.deesser_threshold_db = value,
            "ducking_threshold_db" => self.draft.ducking_threshold_db = value,
            "ducking_attack_ms" => self.draft.ducking_attack_ms = value,
            "ducking_hold_ms" => self.draft.ducking_hold_ms = value,
            "ducking_release_ms" => self.draft.ducking_release_ms = value,
            "ducking_reduction_db" => self.draft.ducking_reduction_db = value,
            "ducking_hysteresis_db" => self.draft.ducking_hysteresis_db = value,
            _ => {},
        }
    }

    /// Reads a numeric parameter of the draft (`0.0` for an unknown name).
    #[must_use]
    pub fn param(&self, param: &str) -> f32 {
        match param {
            "gain_db" => self.draft.gain_db,
            "limiter_ceiling_db" => self.draft.limiter_ceiling_db,
            "gate_threshold_db" => self.draft.gate_threshold_db,
            "gate_attack_ms" => self.draft.gate_attack_ms,
            "gate_hold_ms" => self.draft.gate_hold_ms,
            "gate_release_ms" => self.draft.gate_release_ms,
            "comp_threshold_db" => self.draft.comp_threshold_db,
            "comp_ratio" => self.draft.comp_ratio,
            "comp_attack_ms" => self.draft.comp_attack_ms,
            "comp_hold_ms" => self.draft.comp_hold_ms,
            "comp_release_ms" => self.draft.comp_release_ms,
            "comp_knee_db" => self.draft.comp_knee_db,
            "deesser_freq_hz" => self.draft.deesser_freq_hz,
            "deesser_threshold_db" => self.draft.deesser_threshold_db,
            "ducking_threshold_db" => self.draft.ducking_threshold_db,
            "ducking_attack_ms" => self.draft.ducking_attack_ms,
            "ducking_hold_ms" => self.draft.ducking_hold_ms,
            "ducking_release_ms" => self.draft.ducking_release_ms,
            "ducking_reduction_db" => self.draft.ducking_reduction_db,
            "ducking_hysteresis_db" => self.draft.ducking_hysteresis_db,
            "ducking_trigger" => f32::from(u8::from(self.draft.ducking_trigger)),
            "ducking_target" => f32::from(u8::from(self.draft.ducking_target)),
            _ => 0.0,
        }
    }

    /// Edits one field of EQ band `band` (`0..4`): `freq_hz`, `gain_db`, `q`
    /// or `enabled` (as `0.0` / `1.0`). Values are clamped to the EQ range.
    ///
    /// # Errors
    ///
    /// Returns [`EditError::BandOutOfRange`] when `band >= 4`,
    /// [`EditError::UnknownField`] for an unknown field name and
    /// [`EditError::NotFinite`] when `value` is NaN or infinite.
    pub fn set_eq_band(&mut self, band: usize, field: &str, value: f32) -> Result<(), EditError> {
        if !EQ_FIELD_NAMES.contains(&field) {
            return Err(EditError::UnknownField(field.to_owned()));
        }
        if !value.is_finite() {
            return Err(EditError::NotFinite);
        }
        let Some(slot) = self.draft.eq_bands.get_mut(band) else {
            return Err(EditError::BandOutOfRange(band));
        };
        match field {
            "freq_hz" => slot.freq_hz = value.clamp(eq::MIN_FREQ_HZ, eq::MAX_FREQ_HZ),
            "gain_db" => slot.gain_db = value.clamp(eq::MIN_GAIN_DB, eq::MAX_GAIN_DB),
            "q" => slot.q = value.clamp(eq::MIN_Q, eq::MAX_Q),
            "enabled" => slot.enabled = value >= 0.5,
            _ => return Err(EditError::UnknownField(field.to_owned())),
        }
        Ok(())
    }

    /// Returns the EQ band at `band`, if present.
    #[must_use]
    pub fn eq_band(&self, band: usize) -> Option<&EqBand> {
        self.draft.eq_bands.get(band)
    }

    /// Returns the draft only when `rm-dsp` accepts it at `sample_rate_hz`.
    ///
    /// # Errors
    ///
    /// Returns [`EditError::Rejected`] carrying the [`DspError`] message when
    /// a stage refuses the draft.
    pub fn validated(&self, sample_rate_hz: u32) -> Result<&DspConfig, EditError> {
        rm_dsp::DspChain::from_config(&self.draft, sample_rate_hz)?;
        Ok(&self.draft)
    }

    /// Consumes the editor and returns the validated configuration.
    ///
    /// # Errors
    ///
    /// Returns [`EditError::Rejected`] when `rm-dsp` rejects the draft.
    pub fn into_validated_config(self, sample_rate_hz: u32) -> Result<DspConfig, EditError> {
        self.validated(sample_rate_hz).copied()
    }
}

#[cfg(test)]
// Test code relaxes the production lint policy for readability (§6.2 allows
// local `#[allow]` with a justification); tests use `expect` / `unwrap`
// (§4.1 permits them under `#[cfg(test)]`).
#[allow(
    clippy::arithmetic_side_effects,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::missing_docs_in_private_items,
    clippy::panic,
    clippy::unwrap_used
)]
mod tests {
    use super::{
        DspEditor, EditError, EDITOR_MAX_GAIN_DB, EDITOR_MIN_GAIN_DB, EQ_FIELD_NAMES, PARAM_NAMES,
        STAGE_NAMES,
    };
    use rm_dsp::types::DspConfig;

    const SR: u32 = 48_000;

    fn editor() -> DspEditor {
        DspEditor::new(2, DspConfig::default())
    }

    #[test]
    fn a_fresh_editor_is_clean_and_valid() {
        let editor = editor();
        assert_eq!(editor.channel_index(), 2);
        assert!(!editor.is_dirty());
        assert!(*editor.draft() == DspConfig::default());
        assert!(editor.validated(SR).is_ok());
    }

    #[test]
    fn stage_toggles_flip_the_matching_flags_only() {
        let mut editor = editor();
        assert_eq!(STAGE_NAMES.len(), 6);
        for stage in ["gate", "deesser", "eq", "compressor", "limiter"] {
            assert!(editor.set_stage_enabled(stage, true).is_ok());
            assert!(editor.stage_enabled(stage), "{stage} should be on");
            assert!(editor.is_dirty());
        }
        let draft = editor.draft();
        assert!(draft.gate_enabled);
        assert!(draft.deesser_enabled);
        assert!(draft.eq_enabled);
        assert!(draft.comp_enabled);
        assert!(draft.limiter_enabled);
        // Ducking flags are untouched by the stage toggles.
        assert!(!draft.ducking_trigger);
        assert!(!draft.ducking_target);

        assert!(editor.set_stage_enabled("limiter", false).is_ok());
        assert!(!editor.stage_enabled("limiter"));
        assert!(matches!(
            editor.set_stage_enabled("reverb", true),
            Err(EditError::UnknownField(_))
        ));
        assert!(!editor.stage_enabled("reverb"));
    }

    #[test]
    fn gain_stage_toggle_is_lossless_between_off_and_on() {
        let mut editor = editor();
        assert!(editor.set_param("gain_db", 4.5).is_ok());
        assert!(editor.stage_enabled("gain"));

        assert!(editor.set_stage_enabled("gain", false).is_ok());
        assert_eq!(editor.draft().gain_db, 0.0);
        assert!(!editor.stage_enabled("gain"));

        assert!(editor.set_stage_enabled("gain", true).is_ok());
        assert!((editor.draft().gain_db - 4.5).abs() < 1e-6);
        assert!(editor.stage_enabled("gain"));

        // Re-enabling with no configured gain restores a non-zero default.
        let mut fresh = self::editor();
        assert!(fresh.set_stage_enabled("gain", true).is_ok());
        assert!(fresh.draft().gain_db > 0.0);
        assert!(fresh.draft().gain_db <= EDITOR_MAX_GAIN_DB);
    }

    #[test]
    fn every_named_parameter_clamps_to_its_stage_range() {
        let mut editor = editor();
        assert_eq!(PARAM_NAMES.len(), 22);
        for name in PARAM_NAMES {
            // Extreme values are clamped, never rejected.
            assert!(editor.set_param(name, f32::MAX).is_ok(), "{name} max");
            let high = editor.param(name);
            assert!(high.is_finite(), "{name} high");
            assert!(editor.set_param(name, f32::MIN).is_ok(), "{name} min");
            let low = editor.param(name);
            assert!(low <= high, "{name} ordered: {low} <= {high}");
        }

        assert!(editor.set_param("gain_db", 99.0).is_ok());
        assert_eq!(editor.draft().gain_db, EDITOR_MAX_GAIN_DB);
        assert!(editor.set_param("gain_db", -500.0).is_ok());
        assert_eq!(editor.draft().gain_db, EDITOR_MIN_GAIN_DB);

        assert!(editor.set_param("comp_ratio", 0.1).is_ok());
        assert_eq!(editor.draft().comp_ratio, 1.0);
        assert!(editor.set_param("comp_ratio", 500.0).is_ok());
        assert_eq!(editor.draft().comp_ratio, 100.0);

        assert!(editor.set_param("ducking_hold_ms", 10.0).is_ok());
        assert_eq!(editor.draft().ducking_hold_ms, 200.0);
        assert!(editor.set_param("ducking_reduction_db", 6.0).is_ok());
        assert_eq!(editor.draft().ducking_reduction_db, 0.0);
        assert!(editor.set_param("ducking_reduction_db", -99.0).is_ok());
        assert_eq!(editor.draft().ducking_reduction_db, -60.0);

        assert!(matches!(
            editor.set_param("compressor", 1.0),
            Err(EditError::UnknownField(_))
        ));
        assert!(matches!(
            editor.set_param("gain_db", f32::NAN),
            Err(EditError::NotFinite)
        ));
        assert!(matches!(
            editor.set_param("gain_db", f32::INFINITY),
            Err(EditError::NotFinite)
        ));
    }

    #[test]
    fn ducking_flags_are_boolean_parameters() {
        let mut editor = editor();
        assert!(editor.set_param("ducking_trigger", 1.0).is_ok());
        assert!(editor.draft().ducking_trigger);
        assert_eq!(editor.param("ducking_trigger"), 1.0);
        assert!(editor.set_param("ducking_trigger", 0.0).is_ok());
        assert!(!editor.draft().ducking_trigger);
        assert!(editor.set_param("ducking_target", 0.5).is_ok());
        assert!(editor.draft().ducking_target);
        assert_eq!(editor.param("ducking_target"), 1.0);
    }

    #[test]
    fn eq_band_edits_clamp_and_reject_bad_input() {
        let mut editor = editor();
        assert_eq!(EQ_FIELD_NAMES.len(), 4);
        assert!(editor.set_eq_band(0, "freq_hz", 5.0).is_ok());
        assert_eq!(editor.eq_band(0).expect("band 0").freq_hz, 10.0);
        assert!(editor.set_eq_band(0, "freq_hz", 99_000.0).is_ok());
        assert_eq!(editor.eq_band(0).expect("band 0").freq_hz, 20_000.0);
        assert!(editor.set_eq_band(2, "gain_db", -80.0).is_ok());
        assert_eq!(editor.eq_band(2).expect("band 2").gain_db, -24.0);
        assert!(editor.set_eq_band(2, "gain_db", 80.0).is_ok());
        assert_eq!(editor.eq_band(2).expect("band 2").gain_db, 24.0);
        assert!(editor.set_eq_band(3, "q", 0.0).is_ok());
        assert_eq!(editor.eq_band(3).expect("band 3").q, 0.1);
        assert!(editor.set_eq_band(3, "q", 1000.0).is_ok());
        assert_eq!(editor.eq_band(3).expect("band 3").q, 20.0);
        assert!(editor.set_eq_band(1, "enabled", 1.0).is_ok());
        assert!(editor.eq_band(1).expect("band 1").enabled);

        assert!(matches!(
            editor.set_eq_band(4, "freq_hz", 100.0),
            Err(EditError::BandOutOfRange(4))
        ));
        assert!(editor.eq_band(4).is_none());
        assert!(matches!(
            editor.set_eq_band(0, "slope", 1.0),
            Err(EditError::UnknownField(_))
        ));
        assert!(matches!(
            editor.set_eq_band(0, "q", f32::NAN),
            Err(EditError::NotFinite)
        ));
    }

    #[test]
    fn dirty_tracking_reset_and_commit_baseline() {
        let mut editor = editor();
        assert!(!editor.is_dirty());
        assert!(editor.set_param("comp_threshold_db", -24.0).is_ok());
        assert!(editor.is_dirty());

        editor.reset();
        assert!(!editor.is_dirty());
        assert_eq!(editor.draft().comp_threshold_db, -18.0);

        assert!(editor.set_param("comp_threshold_db", -24.0).is_ok());
        let committed = editor.draft().to_owned();
        editor.mark_committed();
        assert!(!editor.is_dirty());
        assert_eq!(
            editor.baseline().comp_threshold_db,
            committed.comp_threshold_db
        );
        assert_eq!(editor.baseline().comp_threshold_db, -24.0);
    }

    #[test]
    fn validated_rejects_a_draft_rm_dsp_refuses() {
        let mut editor = editor();
        // The editor clamps `ducking_hold_ms` to >= 200 ms, but a draft
        // constructed through the raw config API can still be invalid.
        let mut broken = DspConfig::default();
        broken.ducking_hold_ms = 50.0;
        broken.ducking_target = true;
        let broken_editor = DspEditor::new(0, broken);
        assert!(matches!(
            broken_editor.validated(SR),
            Err(EditError::Rejected(_))
        ));

        assert!(editor.set_param("ducking_hold_ms", 150.0).is_ok());
        assert_eq!(editor.draft().ducking_hold_ms, 200.0);
        assert!(editor.validated(SR).is_ok());
        let config = editor.into_validated_config(SR).expect("valid config");
        assert_eq!(config.ducking_hold_ms, 200.0);

        let error = EditError::from(rm_dsp::DspError::InvalidParameter {
            field: "gain_db",
            value: 99.0,
            constraint: "-inf..=+12.0 dB",
        });
        assert!(format!("{error}").contains("gain_db"));
    }
}
