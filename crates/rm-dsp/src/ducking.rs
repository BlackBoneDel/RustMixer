//! Audio ducking: attenuate a target channel while a trigger channel is loud.
//!
//! Ducking has two independent halves:
//!
//! * [`DuckingTrigger`] runs on each channel whose `ducking_trigger` flag is
//!   set. It measures the channel's RMS level in dBFS and reports "active"
//!   when the level crosses `ducking_threshold_db` (default `-30 dBFS`) with
//!   `ducking_hysteresis_db` (default `3 dB`) of hysteresis.
//! * [`DuckingTarget`] runs on each channel whose `ducking_target` flag is
//!   set. It ramps a broadband gain reduction between `0 dB` and
//!   `ducking_reduction_db` (default `-12 dB`) with the configured attack,
//!   hold and release times.
//!
//! The audio engine's master mixer is expected to OR the active flags of all
//! trigger channels into one `trigger_active` bool and pass it to every target
//! channel's [`DuckingTarget`]. A channel can be both trigger and target.
//!
//! `ducking_hold_ms` must be at least [`MIN_HOLD_MS`] (200 ms) per the
//! canonical type documentation (§3.2); [`DuckingTarget::from_config`] rejects
//! shorter values.

#![allow(clippy::arithmetic_side_effects)]

use crate::error::DspError;
use crate::gain::{CHANNELS, MAX_SAMPLE_RATE_HZ, MIN_SAMPLE_RATE_HZ};
use crate::types::DspConfig;

/// Minimum hold time accepted for ducking, in milliseconds (§3.2 requires
/// `>= 200 ms`).
pub const MIN_HOLD_MS: f32 = 200.0;

/// Maximum accepted ducking time constant, in milliseconds.
pub const MAX_TIME_MS: f32 = 10_000.0;

/// Accepted threshold range, in dBFS.
pub const MIN_THRESHOLD_DB: f32 = -96.0;
/// Highest accepted threshold, in dBFS.
pub const MAX_THRESHOLD_DB: f32 = 0.0;

/// Accepted hysteresis range, in dB.
pub const MIN_HYSTERESIS_DB: f32 = 0.0;
/// Highest accepted hysteresis, in dB.
pub const MAX_HYSTERESIS_DB: f32 = 24.0;

/// Accepted attenuation range, in dB (always negative or zero).
pub const MIN_REDUCTION_DB: f32 = -60.0;
/// Largest accepted attenuation, in dB.
pub const MAX_REDUCTION_DB: f32 = 0.0;

/// Detects whether a trigger channel is currently loud enough to duck others.
#[derive(Debug, Clone)]
pub struct DuckingTrigger {
    /// Entry threshold in dBFS.
    threshold_db: f32,
    /// Exit threshold in dBFS (`threshold_db - hysteresis_db`).
    exit_threshold_db: f32,
    /// Current smoothed level in dBFS.
    level_db: f32,
    /// Whether the trigger is active (with hysteresis applied).
    active: bool,
}

impl DuckingTrigger {
    /// Creates a trigger from `cfg`.
    ///
    /// # Errors
    ///
    /// Returns [`DspError::InvalidParameter`] for an invalid threshold or
    /// hysteresis.
    pub fn from_config(cfg: &DspConfig) -> Result<Self, DspError> {
        let threshold_db = cfg.ducking_threshold_db;
        if !threshold_db.is_finite()
            || !(MIN_THRESHOLD_DB..=MAX_THRESHOLD_DB).contains(&threshold_db)
        {
            return Err(DspError::InvalidParameter {
                field: "ducking_threshold_db",
                value: f64::from(threshold_db),
                constraint: "-96.0..=0.0 dBFS",
            });
        }
        let hysteresis_db = cfg.ducking_hysteresis_db;
        if !hysteresis_db.is_finite()
            || !(MIN_HYSTERESIS_DB..=MAX_HYSTERESIS_DB).contains(&hysteresis_db)
        {
            return Err(DspError::InvalidParameter {
                field: "ducking_hysteresis_db",
                value: f64::from(hysteresis_db),
                constraint: "0.0..=24.0 dB",
            });
        }

        Ok(Self {
            threshold_db,
            exit_threshold_db: threshold_db - hysteresis_db,
            level_db: -120.0,
            active: false,
        })
    }

    /// Feeds an interleaved stereo buffer to the detector and returns the new
    /// active state.
    ///
    /// The level is the RMS of the buffer in dBFS, compared against the entry
    /// threshold (when inactive) or the exit threshold (when active).
    pub fn process_interleaved(&mut self, samples: &[f32]) -> bool {
        let mut sum_sq = 0.0_f32;
        let mut count = 0_usize;
        for frame in samples.as_chunks::<CHANNELS>().0 {
            for sample in frame {
                sum_sq += *sample * *sample;
            }
            count += CHANNELS;
        }
        if count > 0 {
            #[allow(clippy::cast_precision_loss)]
            let mean_sq = sum_sq / count as f32;
            let rms = mean_sq.sqrt();
            self.level_db = if rms > 1.0e-9 {
                20.0 * rms.log10()
            } else {
                -120.0
            };
        }

        if self.active {
            if self.level_db < self.exit_threshold_db {
                self.active = false;
            }
        } else if self.level_db >= self.threshold_db {
            self.active = true;
        }
        self.active
    }

    /// Returns `true` while the trigger is active.
    #[must_use]
    pub fn is_active(&self) -> bool {
        self.active
    }

    /// Returns the last measured RMS level in dBFS.
    #[must_use]
    pub fn level_db(&self) -> f32 {
        self.level_db
    }

    /// Resets the detector to its inactive state.
    pub fn reset(&mut self) {
        self.level_db = -120.0;
        self.active = false;
    }
}

/// Applies the ducking attenuation ramp to a target channel.
#[derive(Debug, Clone)]
pub struct DuckingTarget {
    /// Target attenuation in dB (negative or zero).
    reduction_db: f32,
    /// Per-frame linear step toward full attenuation.
    attack_step: f32,
    /// Per-frame linear step back toward unity.
    release_step: f32,
    /// Hold duration in frames.
    hold_frames: u32,
    /// Frames remaining in the hold period.
    hold_left: u32,
    /// Frames remaining in the current linear ramp.
    ramp_left: u32,
    /// Current linear gain (`1.0` = no ducking).
    gain: f32,
    /// Linear gain the ramp is heading to.
    target: f32,
    /// Whether ducking is currently requested (including hold).
    ducked: bool,
    /// Whether the stage is enabled (`cfg.ducking_target`).
    enabled: bool,
}

impl DuckingTarget {
    /// Creates a target from `cfg`.
    ///
    /// # Errors
    ///
    /// Returns [`DspError::InvalidParameter`] for an invalid sample rate,
    /// reduction, hysteresis-independent time constant, or a `ducking_hold_ms`
    /// below [`MIN_HOLD_MS`].
    pub fn from_config(cfg: &DspConfig, sample_rate_hz: u32) -> Result<Self, DspError> {
        if !(MIN_SAMPLE_RATE_HZ..=MAX_SAMPLE_RATE_HZ).contains(&sample_rate_hz) {
            return Err(DspError::InvalidParameter {
                field: "sample_rate_hz",
                value: f64::from(sample_rate_hz),
                constraint: "8000..=192000 Hz",
            });
        }
        let reduction_db = cfg.ducking_reduction_db;
        if !reduction_db.is_finite()
            || !(MIN_REDUCTION_DB..=MAX_REDUCTION_DB).contains(&reduction_db)
        {
            return Err(DspError::InvalidParameter {
                field: "ducking_reduction_db",
                value: f64::from(reduction_db),
                constraint: "-60.0..=0.0 dB",
            });
        }
        let hold_ms = cfg.ducking_hold_ms;
        if !hold_ms.is_finite() || hold_ms < MIN_HOLD_MS || hold_ms > MAX_TIME_MS {
            return Err(DspError::InvalidParameter {
                field: "ducking_hold_ms",
                value: f64::from(hold_ms),
                constraint: "200.0..=10000.0 ms",
            });
        }
        let attack_ms = Self::validate_time(cfg.ducking_attack_ms, "ducking_attack_ms")?;
        let release_ms = Self::validate_time(cfg.ducking_release_ms, "ducking_release_ms")?;
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let hold_frames = ((sample_rate_hz as f32) * hold_ms / 1_000.0).round() as u32;

        let ducked_gain = 10.0_f32.powf(reduction_db / 20.0);
        let attack_step = Self::per_frame_step(attack_ms, sample_rate_hz, ducked_gain);
        let release_step = Self::per_frame_step(release_ms, sample_rate_hz, ducked_gain);

        Ok(Self {
            reduction_db,
            attack_step,
            release_step,
            hold_frames,
            hold_left: 0,
            ramp_left: 0,
            gain: 1.0,
            target: 1.0,
            ducked: false,
            enabled: cfg.ducking_target,
        })
    }

    /// Enables or bypasses the target without rebuilding it.
    pub fn set_enabled(&mut self, enabled: bool) {
        self.enabled = enabled;
        if !enabled {
            self.gain = 1.0;
            self.target = 1.0;
            self.ramp_left = 0;
            self.hold_left = 0;
            self.ducked = false;
        }
    }

    /// Returns `true` when the stage is enabled in the configuration.
    #[must_use]
    pub fn is_enabled(&self) -> bool {
        self.enabled
    }

    /// Returns `true` while the target is ducked (or holding the duck).
    #[must_use]
    pub fn is_ducked(&self) -> bool {
        self.ducked
    }

    /// Current linear gain applied to the target (`1.0` = not ducked).
    #[must_use]
    pub fn current_gain(&self) -> f32 {
        self.gain
    }

    /// Returns the configured attenuation in dB.
    #[must_use]
    pub fn reduction_db(&self) -> f32 {
        self.reduction_db
    }

    /// Drives the target from the aggregated trigger state and applies the
    /// ducking gain to an interleaved stereo buffer.
    ///
    /// `trigger_active` is the OR of every trigger channel's state. While it is
    /// true the target is pinned ducked and the hold timer is reloaded; once it
    /// clears, the hold runs out before the release ramp starts.
    pub fn process_interleaved(&mut self, samples: &mut [f32], trigger_active: bool) {
        if !self.enabled {
            return;
        }
        for frame in samples.as_chunks_mut::<CHANNELS>().0 {
            self.advance(trigger_active);
            for sample in frame.iter_mut() {
                *sample *= self.gain;
            }
        }
    }

    /// Advances the ramp/hold state machine by one frame and returns the gain.
    ///
    /// The gain moves one `attack_step` towards the ducked gain while the
    /// trigger is active and one `release_step` back towards unity once the
    /// hold expires, never overshooting the target in either direction.
    pub fn advance(&mut self, trigger_active: bool) -> f32 {
        if trigger_active {
            self.ducked = true;
            self.hold_left = self.hold_frames;
        } else if self.hold_left > 0 {
            self.hold_left -= 1;
        } else if self.ducked {
            self.ducked = false;
        }

        let desired = if self.ducked {
            10.0_f32.powf(self.reduction_db / 20.0)
        } else {
            1.0
        };
        if (desired - self.target).abs() > f32::EPSILON {
            self.target = desired;
            let step = self.attack_step.abs().max(self.release_step.abs());
            let frames = if step > 0.0 {
                ((desired - self.gain).abs() / step).ceil().max(1.0)
            } else {
                1.0
            };
            #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
            {
                self.ramp_left = frames as u32;
            }
        }

        if self.ramp_left > 0 {
            self.ramp_left -= 1;
            if self.ramp_left == 0 {
                self.gain = self.target;
            } else {
                let step = if self.target < self.gain {
                    -self.attack_step
                } else {
                    self.release_step
                };
                self.gain += step;
                // Overshoot guard: the ramp never crosses the target, in either
                // direction. `step` is negative while the attack ramps down and
                // positive while the release ramps up, so the crossing test
                // depends on which way the ramp is running. (The previous
                // expression tested `target > gain && gain > target`, which can
                // never hold, and snapped the gain to the target on the first
                // frame of every attack instead of ramping.)
                let crossed = if step < 0.0 {
                    self.gain <= self.target
                } else {
                    self.gain >= self.target
                };
                if crossed {
                    self.gain = self.target;
                }
            }
        } else {
            self.gain = self.target;
        }
        self.gain
    }

    /// Validates a time constant in milliseconds.
    fn validate_time(ms: f32, field: &'static str) -> Result<f32, DspError> {
        if !ms.is_finite() || !(0.0..=MAX_TIME_MS).contains(&ms) {
            return Err(DspError::InvalidParameter {
                field,
                value: f64::from(ms),
                constraint: "0.0..=10000.0 ms",
            });
        }
        Ok(ms)
    }

    /// Converts a duration in milliseconds into a linear gain step per frame.
    ///
    /// A zero-duration ramp produces a step of `1.0`, i.e. an instantaneous
    /// jump to the target gain.
    fn per_frame_step(ms: f32, sample_rate_hz: u32, ducked_gain: f32) -> f32 {
        if ms <= 0.0 {
            return 1.0;
        }
        #[allow(clippy::cast_precision_loss)]
        let frames = (sample_rate_hz as f32) * ms / 1_000.0;
        (1.0 - ducked_gain) / frames.max(1.0)
    }
}

#[cfg(test)]
// Test code relaxes the production lint policy for readability (§6.2 allows
// local `#[allow]` with a justification); tests use `expect` / `unwrap`
// (§4.1 permits them under `#[cfg(test)]`).
#[allow(
    clippy::arithmetic_side_effects,
    clippy::cast_precision_loss,
    clippy::expect_used,
    clippy::missing_docs_in_private_items,
    clippy::panic,
    clippy::unwrap_used
)]
mod tests {
    use super::{
        DuckingTarget, DuckingTrigger, MAX_HYSTERESIS_DB, MAX_REDUCTION_DB, MAX_THRESHOLD_DB,
        MIN_HOLD_MS, MIN_HYSTERESIS_DB, MIN_REDUCTION_DB, MIN_THRESHOLD_DB,
    };
    use crate::error::DspError;
    use crate::types::DspConfig;

    const SR: u32 = 48_000;

    fn loud_buffer(amplitude: f32, frames: usize) -> Vec<f32> {
        vec![amplitude; frames * 2]
    }

    #[test]
    fn trigger_activates_above_threshold_with_hysteresis() {
        let mut cfg = DspConfig::default();
        cfg.ducking_threshold_db = -30.0;
        cfg.ducking_hysteresis_db = 3.0;
        let mut trigger = DuckingTrigger::from_config(&cfg).expect("trigger");

        // Peak amplitude 0.1 => RMS -20 dBFS, above -30 dBFS.
        assert!(trigger.process_interleaved(&loud_buffer(0.1, 480)));
        assert!(trigger.is_active());

        // -32 dBFS is below the exit threshold (-33 dBFS)? 10^(-32/20) = 0.0251.
        let dropping = loud_buffer(0.025, 480);
        assert!(trigger.process_interleaved(&dropping));
        assert!(trigger.is_active(), "hysteresis should hold the trigger on");

        // Well below the exit threshold clears it.
        let quiet = loud_buffer(0.001, 480);
        assert!(!trigger.process_interleaved(&quiet));
        assert!(!trigger.is_active());
    }

    #[test]
    fn target_ducks_and_releases_with_hold() {
        let cfg = DspConfig::default();
        let mut target = DuckingTarget::from_config(&cfg, SR).expect("target");
        target.set_enabled(true);
        assert_eq!(target.reduction_db(), -12.0);

        // Attack ramp is 100 ms = 4800 frames at 48 kHz.
        let mut buffer = loud_buffer(1.0, 4_800);
        target.process_interleaved(&mut buffer, true);
        let expected = 10.0_f32.powf(-12.0 / 20.0);
        assert!(
            (target.current_gain() - expected).abs() < 1e-3,
            "gain {} expected {expected}",
            target.current_gain()
        );
        assert!(target.is_ducked());

        // Feed silence with the trigger released for 1 s: hold (200 ms) +
        // release (500 ms) = 700 ms, so after 1 s the target is back at unity.
        let mut tail = loud_buffer(1.0, 48_000);
        target.process_interleaved(&mut tail, false);
        assert!(
            (target.current_gain() - 1.0).abs() < 1e-3,
            "gain {}",
            target.current_gain()
        );
        assert!(!target.is_ducked());
    }

    #[test]
    fn the_attack_ramp_is_gradual_and_never_overshoots() {
        let cfg = DspConfig::default();
        let mut target = DuckingTarget::from_config(&cfg, SR).expect("target");
        target.set_enabled(true);
        // Default reduction is -12 dB, i.e. a ducked gain of ~0.251.
        let ducked = 10.0_f32.powf(-12.0 / 20.0);
        // Default attack is 100 ms = 4800 frames at 48 kHz. Halfway through it
        // the gain is on its way down: neither at unity nor already ducked. A
        // broken overshoot guard used to snap it to the target on frame one.
        let attack_frames = 4_800_usize;
        for _ in 0..(attack_frames / 2) {
            target.advance(true);
        }
        let midway = target.current_gain();
        assert!(midway < 1.0, "the attack never started: {midway}");
        assert!(midway > ducked, "the attack jumped to the target: {midway}");
        // The full attack lands exactly on the ducked gain...
        for _ in 0..attack_frames {
            target.advance(true);
        }
        assert!(
            (target.current_gain() - ducked).abs() < 1e-6,
            "gain {} expected {ducked}",
            target.current_gain()
        );
        // ...and never dips below it while the trigger stays active.
        for _ in 0..1_000 {
            target.advance(true);
            assert!(target.current_gain() >= ducked - 1e-6);
        }
    }

    #[test]
    fn hold_keeps_the_target_ducked_briefly_after_trigger_release() {
        let cfg = DspConfig::default();
        let mut target = DuckingTarget::from_config(&cfg, SR).expect("target");
        target.set_enabled(true);

        // Fully duck the target.
        for _ in 0..6_000 {
            target.advance(true);
        }
        assert!(target.is_ducked());

        // 100 ms without trigger is inside the 200 ms hold: still ducked.
        for _ in 0..4_800 {
            target.advance(false);
        }
        assert!(target.is_ducked(), "hold released too early");
    }

    #[test]
    fn disabled_target_is_a_no_op() {
        let cfg = DspConfig::default();
        let mut target = DuckingTarget::from_config(&cfg, SR).expect("target");
        assert!(!target.is_enabled());
        let mut buffer = loud_buffer(0.5, 256);
        target.process_interleaved(&mut buffer, true);
        assert!(buffer.iter().all(|s| (*s - 0.5).abs() < 1e-6));
    }

    #[test]
    fn short_hold_is_rejected() {
        let mut cfg = DspConfig::default();
        cfg.ducking_hold_ms = MIN_HOLD_MS - 1.0;
        assert!(matches!(
            DuckingTarget::from_config(&cfg, SR),
            Err(DspError::InvalidParameter { .. })
        ));
        cfg.ducking_hold_ms = MIN_HOLD_MS;
        assert!(DuckingTarget::from_config(&cfg, SR).is_ok());
    }

    #[test]
    fn invalid_parameters_are_rejected() {
        let mut cfg = DspConfig::default();
        cfg.ducking_reduction_db = MAX_REDUCTION_DB + 1.0;
        assert!(DuckingTarget::from_config(&cfg, SR).is_err());
        cfg.ducking_reduction_db = MIN_REDUCTION_DB;
        assert!(DuckingTarget::from_config(&cfg, SR).is_ok());

        cfg = DspConfig::default();
        cfg.ducking_threshold_db = MIN_THRESHOLD_DB;
        assert!(DuckingTrigger::from_config(&cfg).is_ok());
        cfg.ducking_threshold_db = MAX_THRESHOLD_DB;
        assert!(DuckingTrigger::from_config(&cfg).is_ok());
        cfg.ducking_threshold_db = MAX_THRESHOLD_DB + 1.0;
        assert!(DuckingTrigger::from_config(&cfg).is_err());

        cfg = DspConfig::default();
        cfg.ducking_hysteresis_db = MIN_HYSTERESIS_DB;
        assert!(DuckingTrigger::from_config(&cfg).is_ok());
        cfg.ducking_hysteresis_db = MAX_HYSTERESIS_DB;
        assert!(DuckingTrigger::from_config(&cfg).is_ok());
        cfg.ducking_hysteresis_db = MAX_HYSTERESIS_DB + 1.0;
        assert!(DuckingTrigger::from_config(&cfg).is_err());
    }
}
