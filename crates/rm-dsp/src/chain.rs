//! Full per-channel DSP chain.
//!
//! [`DspChain`] owns every stage described by [`DspConfig`] and runs them in
//! the canonical order: gain -> noise gate -> de-esser -> EQ -> compressor ->
//! limiter. Ducking is split around that chain because it depends on an
//! aggregated cross-channel trigger state:
//!
//! * [`DspChain::process_trigger`] measures the pre-DSP input to update the
//!   channel's [`DuckingTrigger`] (when `ducking_trigger` is set).
//! * [`DspChain::process_interleaved`] applies the chain and then the
//!   [`DuckingTarget`] attenuation (when `ducking_target` is set).
//!
//! As a convenience, [`DspChain::process_with_ducking`] lets one channel be
//! both trigger and target by feeding its own trigger state into its target.
//!
//! Every stage is bypassed unless the corresponding `*_enabled` /
//! `ducking_*` flag is set, so a default [`DspConfig`] is a pure pass-through.

#![allow(clippy::arithmetic_side_effects)]

use crate::compressor::Compressor;
use crate::deesser::DeEsser;
use crate::ducking::{DuckingTarget, DuckingTrigger};
use crate::eq::Eq;
use crate::error::DspError;
use crate::gain::Gain;
use crate::gate::Gate;
use crate::limiter::Limiter;
use crate::types::DspConfig;

/// Complete per-channel processing chain.
#[derive(Debug, Clone)]
pub struct DspChain {
    /// Gain stage (anti-click ramp).
    gain: Gain,
    /// Noise gate.
    gate: Gate,
    /// De-esser.
    deesser: DeEsser,
    /// 4-band biquad EQ.
    eq: Eq,
    /// Soft-knee compressor.
    compressor: Compressor,
    /// Brick-wall limiter.
    limiter: Limiter,
    /// Ducking trigger detector (present only when `ducking_trigger`).
    trigger: Option<DuckingTrigger>,
    /// Ducking target attenuation (present only when `ducking_target`).
    target: Option<DuckingTarget>,
    /// Sample rate the chain was built for, in Hz.
    sample_rate_hz: u32,
}

impl DspChain {
    /// Builds the full chain from `cfg`.
    ///
    /// # Errors
    ///
    /// Returns the first [`DspError::InvalidParameter`] produced by any stage
    /// or by ducking validation. Also returns an error if `ducking_hold_ms` is
    /// below `200 ms` when `ducking_target` is set.
    pub fn from_config(cfg: &DspConfig, sample_rate_hz: u32) -> Result<Self, DspError> {
        let gain = Gain::from_config(cfg, sample_rate_hz)?;
        let gate = Gate::from_config(cfg, sample_rate_hz)?;
        let deesser = DeEsser::from_config(cfg, sample_rate_hz)?;
        let eq = Eq::from_config(cfg, sample_rate_hz)?;
        let compressor = Compressor::from_config(cfg, sample_rate_hz)?;
        let limiter = Limiter::from_config(cfg, sample_rate_hz)?;

        let trigger = if cfg.ducking_trigger {
            Some(DuckingTrigger::from_config(cfg)?)
        } else {
            None
        };
        let target = if cfg.ducking_target {
            Some(DuckingTarget::from_config(cfg, sample_rate_hz)?)
        } else {
            None
        };

        Ok(Self {
            gain,
            gate,
            deesser,
            eq,
            compressor,
            limiter,
            trigger,
            target,
            sample_rate_hz,
        })
    }

    /// Returns the sample rate the chain was built for, in Hz.
    #[must_use]
    pub fn sample_rate_hz(&self) -> u32 {
        self.sample_rate_hz
    }

    /// Updates the gain stage (dB) with the anti-click ramp.
    ///
    /// # Errors
    ///
    /// Returns [`DspError::InvalidParameter`] when `gain_db` is NaN or above
    /// `+12 dB`.
    pub fn set_gain_db(&mut self, gain_db: f32) -> Result<(), DspError> {
        let linear = Gain::linear_from_db(gain_db)?;
        let _ = self.gain.set_target_linear(linear);
        Ok(())
    }

    /// Enables or bypasses one stage by name.
    ///
    /// Accepted names: `"gain"`, `"limiter"`, `"gate"`, `"compressor"`, `"eq"`,
    /// `"deesser"`. Anything else is ignored (the caller has the wrong name).
    pub fn set_stage_enabled(&mut self, stage: &str, enabled: bool) {
        match stage {
            "limiter" => self.limiter.set_enabled(enabled),
            "gate" => self.gate.set_enabled(enabled),
            "compressor" => self.compressor.set_enabled(enabled),
            "eq" => self.eq.set_enabled(enabled),
            "deesser" => self.deesser.set_enabled(enabled),
            // Only a bypass resets the gain to unity; enabling keeps the target.
            "gain" if !enabled => {
                let _ = self.gain.set_target_linear(1.0);
            },
            _ => {},
        }
    }

    /// Returns a reference to the gain stage.
    #[must_use]
    pub fn gain(&self) -> &Gain {
        &self.gain
    }

    /// Returns the EQ stage (for magnitude response display).
    #[must_use]
    pub fn eq(&self) -> &Eq {
        &self.eq
    }

    /// Returns the current ducking trigger state, if this channel triggers.
    #[must_use]
    pub fn is_triggering(&self) -> bool {
        self.trigger.as_ref().is_some_and(DuckingTrigger::is_active)
    }

    /// Returns `true` while this channel is ducked by a trigger.
    #[must_use]
    pub fn is_ducked(&self) -> bool {
        self.target.as_ref().is_some_and(DuckingTarget::is_ducked)
    }

    /// Updates the trigger detector from the pre-DSP buffer.
    ///
    /// Returns the channel's current trigger state (`false` when the channel
    /// is not configured as a trigger).
    pub fn process_trigger(&mut self, samples: &[f32]) -> bool {
        self.trigger
            .as_mut()
            .is_some_and(|trigger| trigger.process_interleaved(samples))
    }

    /// Runs the whole chain in place on an interleaved stereo buffer.
    ///
    /// `trigger_active` is the aggregated OR of every channel's trigger state.
    /// The buffer should already have been fed to [`DspChain::process_trigger`]
    /// if this channel triggers ducking (see [`DspChain::process_with_ducking`]).
    pub fn process_interleaved(&mut self, samples: &mut [f32], trigger_active: bool) {
        self.gain.process_interleaved(samples);
        self.gate.process_interleaved(samples);
        self.deesser.process_interleaved(samples);
        self.eq.process_interleaved(samples);
        self.compressor.process_interleaved(samples);
        self.limiter.process_interleaved(samples);
        if let Some(target) = &mut self.target {
            target.process_interleaved(samples, trigger_active);
        }
    }

    /// Convenience path for a channel that is both trigger and target: updates
    /// its own trigger from the buffer, then runs the chain with
    /// `other_trigger_active || own_trigger`.
    pub fn process_with_ducking(&mut self, samples: &mut [f32], other_trigger_active: bool) {
        let own = self.process_trigger(samples);
        self.process_interleaved(samples, other_trigger_active || own);
    }

    /// Resets every stage's internal state (call when the audio stream restarts).
    pub fn reset(&mut self) {
        self.gate = self.gate.clone();
        self.eq.reset();
        self.deesser.reset();
        if let Some(trigger) = &mut self.trigger {
            trigger.reset();
        }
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
    use super::DspChain;
    use crate::types::{DspConfig, EqBand, EqFilterType};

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

    #[test]
    fn default_config_is_a_bit_exact_pass_through() {
        let cfg = DspConfig::default();
        let mut chain = DspChain::from_config(&cfg, SR).expect("chain");
        let input = sine(1_000.0, 512, 0.5);
        let mut output = input.clone();
        chain.process_interleaved(&mut output, false);
        assert_eq!(input, output);
    }

    #[test]
    fn gain_stage_scales_the_signal() {
        let mut cfg = DspConfig::default();
        cfg.gain_db = 6.0206;
        let mut chain = DspChain::from_config(&cfg, SR).expect("chain");
        let mut buffer = sine(1_000.0, 256, 0.25);
        let original = buffer.clone();
        chain.process_interleaved(&mut buffer, false);
        for (before, after) in original.iter().zip(buffer.iter()) {
            assert!(
                (after - before * 2.0).abs() < 1e-3,
                "{after} vs {}",
                before * 2.0
            );
        }
    }

    #[test]
    fn limiter_guarantees_the_ceiling_after_boost() {
        let mut cfg = DspConfig::default();
        cfg.gain_db = 12.0;
        cfg.limiter_enabled = true;
        cfg.limiter_ceiling_db = -1.0;
        let mut chain = DspChain::from_config(&cfg, SR).expect("chain");
        let mut buffer = sine(440.0, 4_800, 0.9);
        chain.process_interleaved(&mut buffer, false);
        let ceiling = 10.0_f32.powf(-1.0 / 20.0);
        assert!(
            buffer.iter().all(|s| s.abs() <= ceiling + 1e-4),
            "peak exceeded ceiling"
        );
    }

    #[test]
    fn compressor_is_applied_before_the_limiter() {
        // 12 dB of gain on a 0.9 sine leaves the gain stage at ~3.6, far above
        // the -6 dBFS ceiling. The compressor (4:1, -18 dB threshold) only
        // brings it down to about -6 dB; whether the limiter runs after the
        // compressor decides the final peak. If the limiter ran first, the
        // compressor would then scale the already-limited signal and the
        // output would sit well below the ceiling.
        // 12 dB on a 0.9 sine -> 11.1 dBFS; 4:1 over -18 dB -> -10.8 dBFS
        // (0.29 linear). A -12 dBFS ceiling (0.251 linear) then trims the
        // output to the ceiling. With the limiter first the chain would
        // clamp 3.58 to 0.251 and the compressor would then take another
        // 4.5 dB off it, landing near 0.15 instead.
        let mut cfg = DspConfig::default();
        cfg.gain_db = 12.0;
        cfg.comp_enabled = true;
        cfg.limiter_enabled = true;
        cfg.limiter_ceiling_db = -12.0;
        let mut chain = DspChain::from_config(&cfg, SR).expect("chain");
        let mut buffer = sine(440.0, 4_800, 0.9);
        chain.process_interleaved(&mut buffer, false);
        let ceiling = 10.0_f32.powf(-12.0 / 20.0);
        let peak = buffer.iter().fold(0.0_f32, |acc, s| acc.max(s.abs()));
        assert!(
            peak <= ceiling + 1e-3,
            "peak {peak} above ceiling {ceiling}"
        );
        assert!(
            peak > ceiling * 0.9,
            "peak {peak} far below ceiling {ceiling}; the compressor ran after the limiter"
        );
    }

    #[test]
    fn all_stages_can_be_enabled_together_without_nan_or_inf() {
        let mut cfg = DspConfig::default();
        cfg.gain_db = 3.0;
        cfg.limiter_enabled = true;
        cfg.gate_enabled = true;
        cfg.gate_threshold_db = -80.0;
        cfg.comp_enabled = true;
        cfg.eq_enabled = true;
        cfg.eq_bands[2] = EqBand {
            filter_type: EqFilterType::Peak,
            freq_hz: 2_000.0,
            gain_db: 4.0,
            q: 1.0,
            enabled: true,
        };
        cfg.deesser_enabled = true;
        cfg.ducking_trigger = true;
        cfg.ducking_target = true;
        let mut chain = DspChain::from_config(&cfg, SR).expect("chain");
        let mut buffer = sine(1_000.0, 4_800, 0.8);
        chain.process_with_ducking(&mut buffer, false);
        assert!(buffer.iter().all(|s| s.is_finite()));
        assert!(chain.is_triggering());
        assert!(chain.is_ducked());
    }

    #[test]
    fn ducking_target_is_attenuated_by_a_trigger_channel() {
        let mut trigger_cfg = DspConfig::default();
        trigger_cfg.ducking_trigger = true;
        let mut trigger = DspChain::from_config(&trigger_cfg, SR).expect("trigger chain");

        let mut target_cfg = DspConfig::default();
        target_cfg.ducking_target = true;
        let mut target = DspChain::from_config(&target_cfg, SR).expect("target chain");

        // Loud voice-like signal on the trigger channel.
        let mut voice = sine(500.0, 9_600, 0.5);
        let active = trigger.process_trigger(&voice);
        assert!(active);
        trigger.process_interleaved(&mut voice, false);

        // Steady target tone gets ducked toward -12 dB.
        let mut music = sine(500.0, 9_600, 0.5);
        target.process_interleaved(&mut music, active);
        assert!(target.is_ducked());
        let last = music[music.len() - 1].abs();
        assert!(
            last < 0.5 * 10.0_f32.powf(-10.0 / 20.0),
            "tail still loud: {last}"
        );
    }

    #[test]
    fn set_stage_enabled_toggles_stages() {
        let cfg = DspConfig::default();
        let mut chain = DspChain::from_config(&cfg, SR).expect("chain");
        chain.set_stage_enabled("limiter", true);
        assert!(chain.limiter.is_enabled());
        chain.set_stage_enabled("gate", true);
        assert!(chain.gate.is_enabled());
        chain.set_stage_enabled("compressor", true);
        assert!(chain.compressor.is_enabled());
        chain.set_stage_enabled("eq", true);
        assert!(chain.eq.is_enabled());
        chain.set_stage_enabled("deesser", true);
        assert!(chain.deesser.is_enabled());
        chain.set_stage_enabled("unknown", true);
        chain.set_stage_enabled("limiter", false);
        assert!(!chain.limiter.is_enabled());
    }

    #[test]
    fn set_gain_db_rejects_invalid_values() {
        let cfg = DspConfig::default();
        let mut chain = DspChain::from_config(&cfg, SR).expect("chain");
        assert!(chain.set_gain_db(6.0).is_ok());
        assert!(chain.set_gain_db(20.0).is_err());
        assert!(chain.set_gain_db(f32::NAN).is_err());
    }

    #[test]
    fn invalid_chain_config_is_rejected() {
        let mut cfg = DspConfig::default();
        cfg.ducking_target = true;
        cfg.ducking_hold_ms = 50.0;
        assert!(DspChain::from_config(&cfg, SR).is_err());
        cfg.ducking_hold_ms = 200.0;
        assert!(DspChain::from_config(&cfg, SR).is_ok());
        assert!(DspChain::from_config(&cfg, 100).is_err());
    }

    #[test]
    fn chain_can_be_rebuilt_after_config_change() {
        let cfg = DspConfig::default();
        let mut chain = DspChain::from_config(&cfg, SR).expect("chain");
        let mut buffer = sine(1_000.0, 64, 0.5);
        chain.process_interleaved(&mut buffer, false);
        assert_eq!(chain.sample_rate_hz(), SR);

        let mut boosted = cfg;
        boosted.gain_db = 12.0;
        let mut chain = DspChain::from_config(&boosted, SR).expect("chain");
        let mut buffer = sine(1_000.0, 64, 0.25);
        chain.process_interleaved(&mut buffer, false);
        assert!(buffer.iter().any(|s| s.abs() > 0.8));
        chain.reset();
    }
}
