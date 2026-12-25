//! Drift correction between the Monitor Bus clock and the Stream Bus endpoint
//! (§0.5 thread #4, §1 `rubato` SlipResampler).
//!
//! The Monitor Bus and the Stream Bus are two independent WASAPI endpoints.
//! Their hardware clocks never agree exactly (typically tens of ppm apart), so
//! a block queue fed by the Monitor render loop and drained by the Stream
//! render loop slowly gains or loses frames. Left alone, the queue eventually
//! overflows (blocks dropped, audible glitches) or runs dry (silence gaps).
//!
//! [`DriftResampler`] absorbs that difference by resampling the queued blocks
//! with an asynchronous sinc resampler ([`rubato::SincFixedOut`]) that always
//! produces exactly one Stream block per render call. The input frame count it
//! consumes is adjusted through a small proportional controller
//! ([`DriftController`]) driven by the queue fill level:
//!
//! * queue above target (Monitor clock faster) → ratio below `1.0`, the
//!   resampler consumes more input frames per block;
//! * queue below target (Monitor clock slower) → ratio above `1.0`, it
//!   consumes fewer.
//!
//! The ratio is clamped to `1.0 ± [`MAX_RELATIVE_RATIO_DELTA`]` (0.5 %), three
//! orders of magnitude above real crystal drift, so the correction is
//! inaudible. The correction is on by default: with no Stream device in the
//! profile the Stream Bus renders to the `"RustMixer Stream"` virtual device,
//! whose clock is not the Monitor Bus endpoint's. When both buses are pinned to
//! the *same* endpoint no resampling is needed and the Stream path stays a
//! plain pass-through ([`stream_needs_drift_correction`] answers that question
//! for the engine).

// Float arithmetic and usize↔f64 conversions are intrinsic to the resampling
// ratio controller; the module-level allow matches the DSP stages' policy
// (§6.2 permits local `#[allow]` with a justification).
#![allow(clippy::arithmetic_side_effects)]
#![allow(clippy::cast_precision_loss)]

use crate::mixer::STEREO_CHANNELS;
use crate::mixer::STREAM_BLOCK_FRAMES;
use crate::types::{AudioEngineConfig, SAMPLE_RATE_HZ};
use rubato::{
    Resampler, SincFixedOut, SincInterpolationParameters, SincInterpolationType, WindowFunction,
};

/// Maximum relative deviation of the resampling ratio from unity.
///
/// 0.5 % (5 000 ppm) is far above the tens of ppm a real device pair drifts,
/// and well inside the range the sinc resampler can represent without audible
/// artefacts.
pub const MAX_RELATIVE_RATIO_DELTA: f64 = 0.005;

/// Sinc filter length used for drift correction (64 taps, squared
/// Blackman-Harris window). Empirically ~33 µs per 480-frame stereo block on
/// the reference host, i.e. 0.3 % of the 10 ms real-time budget.
pub const DRIFT_SINC_LEN: usize = 64;

/// Oversampling factor of the sinc interpolation table.
pub const DRIFT_OVERSAMPLING: usize = 16;

/// Cutoff frequency of the anti-aliasing filter, relative to Nyquist.
pub const DRIFT_CUTOFF: f32 = 0.95;

/// Proportion of the input-frame error fed back into the ratio per block.
///
/// Small enough that the ratio never jumps, large enough to close a full-queue
/// deviation in a few hundred blocks (a couple of seconds).
pub const DRIFT_PROPORTIONAL_GAIN: f64 = 0.001;

/// Queue fill the controller steers toward, in stereo frames.
///
/// Half of the [`crate::mixer::STREAM_BLOCK_QUEUE_DEPTH`] block slots
/// (8 × 480 = 3 840 frames): a 20 ms cushion on each side of the target.
pub const DRIFT_TARGET_FILL_FRAMES: usize =
    (crate::mixer::STREAM_BLOCK_QUEUE_DEPTH / 2) * STREAM_BLOCK_FRAMES;

/// Returns `true` when the Monitor Bus and the Stream Bus render to different
/// endpoints and therefore need drift correction (§1: "ratio ~1.0 cuando
/// monitor y stream van al mismo device; activado solo cuando apuntan a
/// diferentes dispositivos físicos").
///
/// * No Stream device configured (`None` or empty): the Stream Bus thread
///   renders to the `"RustMixer Stream"` virtual device, an endpoint of its
///   own next to the Monitor Bus default endpoint, so correction is **on**.
///   It is off only when the Monitor Bus was explicitly pointed at the same
///   virtual device.
/// * Stream device configured: correction is on unless the Monitor Bus renders
///   to the very same endpoint (both ids set and equal).
///
/// Uses `config.monitor_device_id`; see [`stream_needs_drift_correction_for`]
/// for a Monitor endpoint chosen at runtime.
#[must_use]
pub fn stream_needs_drift_correction(config: &AudioEngineConfig) -> bool {
    stream_needs_drift_correction_for(config, &config.monitor_device_id)
}

/// Like [`stream_needs_drift_correction`], but for a Monitor Bus endpoint that
/// was selected at runtime ([`crate::engine::AudioEngine::set_monitor_device`]).
///
/// An empty `monitor_device_id` in `config` does not imply the default endpoint
/// any more once the user picked a device, so the drift decision has to use the
/// endpoint the render loop actually opens (§3.1 hot changes).
#[must_use]
pub fn stream_needs_drift_correction_for(
    config: &AudioEngineConfig,
    monitor_device_id: &str,
) -> bool {
    let stream = config
        .stream_device_id
        .as_deref()
        .filter(|id| !id.is_empty());
    let Some(stream_id) = stream else {
        // No Stream device configured: the Stream thread renders to the
        // `"RustMixer Stream"` virtual device (engine config default), which
        // has its own clock next to the Monitor Bus endpoint. Correction is
        // needed unless the Monitor Bus was explicitly pointed at the same
        // virtual device.
        return monitor_device_id != crate::types::STREAM_VIRTUAL_DEVICE_NAME;
    };
    // An empty Monitor id names the default endpoint, which never equals a
    // configured Stream id. Two explicit ids are the same device only when
    // they are equal.
    monitor_device_id != stream_id
}

/// Pure proportional controller that maps a queue fill level to a resampling
/// ratio in `1.0 ± MAX_RELATIVE_RATIO_DELTA`.
#[derive(Debug, Clone, Copy)]
pub struct DriftController {
    /// Queue fill the controller steers toward, in stereo frames.
    target_fill_frames: usize,
    /// Gain applied to the relative fill error.
    gain: f64,
    /// Largest relative deviation accepted.
    max_delta: f64,
}

impl Default for DriftController {
    fn default() -> Self {
        Self::new(
            DRIFT_TARGET_FILL_FRAMES,
            DRIFT_PROPORTIONAL_GAIN,
            MAX_RELATIVE_RATIO_DELTA,
        )
    }
}

impl DriftController {
    /// Builds a controller steering `fill_frames` toward `target_fill_frames`.
    ///
    /// `gain` and `max_delta` are stored as given; a non-finite or negative
    /// value is clamped to `0.0`, so the controller degrades to unity ratio
    /// instead of producing an invalid resampling ratio.
    #[must_use]
    pub fn new(target_fill_frames: usize, gain: f64, max_delta: f64) -> Self {
        let sanitized_gain = if gain.is_finite() && gain > 0.0 {
            gain
        } else {
            0.0
        };
        let sanitized_delta = if max_delta.is_finite() && max_delta > 0.0 {
            max_delta
        } else {
            0.0
        };
        Self {
            target_fill_frames: target_fill_frames.max(1),
            gain: sanitized_gain,
            max_delta: sanitized_delta,
        }
    }

    /// Returns the target queue fill in frames.
    #[must_use]
    pub fn target_fill_frames(&self) -> usize {
        self.target_fill_frames
    }

    /// Returns the resampling ratio for a queue holding `fill_frames` frames.
    ///
    /// The ratio is `output frames / input frames` (the `rubato` convention):
    /// a queue above target yields a ratio below `1.0` so more input frames
    /// are consumed per output block, and an empty queue yields a ratio above
    /// `1.0` so fewer input frames are consumed.
    #[must_use]
    pub fn ratio_for_fill(&self, fill_frames: usize) -> f64 {
        let target = self.target_fill_frames as f64;
        let error = (fill_frames as f64 - target) / target;
        let ratio = 1.0 - self.gain * error;
        ratio.clamp(1.0 - self.max_delta, 1.0 + self.max_delta)
    }
}

/// Asynchronous drift-correcting resampler that turns queued stereo frames into
/// fixed-size Stream blocks.
///
/// One call to [`DriftResampler::process`] consumes a variable number of input
/// frames (driven by the controller) and appends exactly `block_frames`
/// interleaved stereo frames to an internal FIFO that
/// [`DriftResampler::render_into`] drains in whatever chunk size the render
/// client asks for.
pub struct DriftResampler {
    /// The `rubato` sinc resampler, fixed output size = one Stream block.
    resampler: SincFixedOut<f32>,
    /// Frames produced per resampler run (one Stream block).
    block_frames: usize,
    /// Queue fill controller.
    controller: DriftController,
    /// Scratch: planarity input, left channel.
    input_l: Vec<f32>,
    /// Scratch: planarity input, right channel.
    input_r: Vec<f32>,
    /// Scratch: planarity output, left channel.
    output_l: Vec<f32>,
    /// Scratch: planarity output, right channel.
    output_r: Vec<f32>,
    /// Interleaved output FIFO not yet handed to the caller.
    pending: Vec<f32>,
    /// Read cursor into `pending` (frames already drained).
    pending_read: usize,
    /// Ratio most recently pushed into the resampler.
    last_ratio: f64,
    /// Number of resampler runs performed (diagnostics).
    processed_blocks: u64,
    /// Number of times the ratio changed (diagnostics).
    ratio_updates: u64,
}

impl std::fmt::Debug for DriftResampler {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DriftResampler")
            .field("block_frames", &self.block_frames)
            .field("ratio", &self.last_ratio)
            .field("pending_frames", &self.pending_frames())
            .field("processed_blocks", &self.processed_blocks)
            .finish()
    }
}

impl DriftResampler {
    /// Creates a drift resampler producing blocks of `block_frames` stereo
    /// frames.
    ///
    /// # Errors
    ///
    /// Returns [`rm_dsp::DspError::ResamplerInit`] when `block_frames` is `0`
    /// or `rubato` rejects the configuration (invalid ratio bounds).
    pub fn new(block_frames: usize) -> Result<Self, rm_dsp::DspError> {
        if block_frames == 0 {
            return Err(rm_dsp::DspError::ResamplerInit {
                ratio: 1.0,
                reason: "block_frames must be greater than 0".to_owned(),
            });
        }
        let parameters = SincInterpolationParameters {
            sinc_len: DRIFT_SINC_LEN,
            f_cutoff: DRIFT_CUTOFF,
            interpolation: SincInterpolationType::Cubic,
            oversampling_factor: DRIFT_OVERSAMPLING,
            window: WindowFunction::BlackmanHarris2,
        };
        let resampler = SincFixedOut::<f32>::new(
            1.0,
            1.0 + MAX_RELATIVE_RATIO_DELTA,
            parameters,
            block_frames,
            STEREO_CHANNELS,
        )
        .map_err(|error| rm_dsp::DspError::ResamplerInit {
            ratio: 1.0,
            reason: error.to_string(),
        })?;

        let input_capacity = resampler.input_frames_max().max(1);
        let output_capacity = resampler.output_frames_max().max(1);
        Ok(Self {
            resampler,
            block_frames,
            controller: DriftController::default(),
            input_l: vec![0.0; input_capacity],
            input_r: vec![0.0; input_capacity],
            output_l: vec![0.0; output_capacity],
            output_r: vec![0.0; output_capacity],
            pending: Vec::new(),
            pending_read: 0,
            last_ratio: 1.0,
            processed_blocks: 0,
            ratio_updates: 0,
        })
    }

    /// Returns the number of frames produced per resampler run.
    #[must_use]
    pub fn block_frames(&self) -> usize {
        self.block_frames
    }

    /// Returns the ratio currently applied to the resampler.
    #[must_use]
    pub fn current_ratio(&self) -> f64 {
        self.last_ratio
    }

    /// Returns the number of frames waiting in the output FIFO.
    #[must_use]
    pub fn pending_frames(&self) -> usize {
        self.pending.len().saturating_sub(self.pending_read) / STEREO_CHANNELS
    }

    /// Returns the number of resampler runs performed so far.
    #[must_use]
    pub fn processed_blocks(&self) -> u64 {
        self.processed_blocks
    }

    /// Returns the number of ratio changes applied so far.
    #[must_use]
    pub fn ratio_updates(&self) -> u64 {
        self.ratio_updates
    }

    /// Resamples one block worth of input frames.
    ///
    /// `fill` is the queue fill in frames observed before this block; it drives
    /// the drift controller. `pull` fills `input_l`/`input_r` with
    /// `resampler.input_frames_next()` planar frames; it is called with the
    /// exact frame count required and must overwrite every frame (zero-filling
    /// when the queue is dry).
    fn resample_block(&mut self, fill_frames: usize, pull: impl FnOnce(&mut [f32], &mut [f32])) {
        let ratio = self.controller.ratio_for_fill(fill_frames);
        if (ratio - self.last_ratio).abs() > 1.0e-12 {
            if self.resampler.set_resample_ratio(ratio, true).is_ok() {
                self.ratio_updates = self.ratio_updates.saturating_add(1);
            }
            self.last_ratio = ratio;
        }

        let need = self.resampler.input_frames_next();
        let input_len = need.min(self.input_l.len());
        for sample in self.input_l.iter_mut().take(input_len) {
            *sample = 0.0;
        }
        for sample in self.input_r.iter_mut().take(input_len) {
            *sample = 0.0;
        }
        pull(
            self.input_l.get_mut(..input_len).unwrap_or(&mut []),
            self.input_r.get_mut(..input_len).unwrap_or(&mut []),
        );

        let input_channels: [&[f32]; STEREO_CHANNELS] = [
            self.input_l.get(..input_len).unwrap_or(&[]),
            self.input_r.get(..input_len).unwrap_or(&[]),
        ];
        let (output_l, output_r) = (&mut self.output_l, &mut self.output_r);
        let output_capacity = output_l.len().min(output_r.len());
        let mut output_channels: [&mut [f32]; STEREO_CHANNELS] = [
            output_l.get_mut(..output_capacity).unwrap_or(&mut []),
            output_r.get_mut(..output_capacity).unwrap_or(&mut []),
        ];

        match self
            .resampler
            .process_into_buffer(&input_channels, &mut output_channels, None)
        {
            Ok((_consumed, produced)) => {
                let frames = produced.min(output_capacity);
                if frames == 0 {
                    // Never let the drain loop spin: a resampler that produced
                    // nothing makes this block silence.
                    for _ in 0..self.block_frames * STEREO_CHANNELS {
                        self.pending.push(0.0);
                    }
                } else {
                    self.pending.reserve(frames * STEREO_CHANNELS);
                    for index in 0..frames {
                        let left = self.output_l.get(index).copied().unwrap_or(0.0);
                        let right = self.output_r.get(index).copied().unwrap_or(0.0);
                        self.pending.push(left);
                        self.pending.push(right);
                    }
                }
                self.processed_blocks = self.processed_blocks.saturating_add(1);
            },
            Err(error) => {
                // Fault policy (§4.5): a resampling failure must never stall or
                // crash the audio thread — fill the block with silence instead.
                tracing::warn!(%error, "drift resampler failed; emitting silence for this block");
                for _ in 0..self.block_frames * STEREO_CHANNELS {
                    self.pending.push(0.0);
                }
            },
        }
    }

    /// Runs the resampler, pulling input through `pull`, until at least `frames`
    /// interleaved stereo frames are available in the output FIFO.
    ///
    /// `available` reports the current queue fill in frames (used both for the
    /// drift controller and to decide how much to pull); `pull` writes the next
    /// queued frames into the two planar channels, zero-filling on underrun.
    pub fn render_into(
        &mut self,
        out: &mut [f32],
        frames: usize,
        mut available: impl FnMut() -> usize,
        mut pull: impl FnMut(&mut [f32], &mut [f32]),
    ) {
        let wanted_frames = frames.min(out.len() / STEREO_CHANNELS);
        let wanted_samples = wanted_frames * STEREO_CHANNELS;
        if wanted_samples == 0 {
            return;
        }

        // At most a handful of runs are needed (each one appends a full block),
        // and the bound guarantees the real-time loop can never spin even if a
        // resampler ever misbehaves.
        let max_runs = wanted_frames / self.block_frames.max(1) + 2;
        for _ in 0..max_runs {
            if self.pending_frames() >= wanted_frames {
                break;
            }
            let fill = available();
            self.resample_block(fill, &mut pull);
        }

        let start = self.pending_read;
        let end = start + wanted_samples;
        match self.pending.get(start..end) {
            Some(source) => {
                if let Some(dest) = out.get_mut(..wanted_samples) {
                    dest.copy_from_slice(source);
                }
                self.pending_read = end;
            },
            None => {
                // Fewer frames than requested: emit what exists, zero the rest.
                let available_samples = self.pending.len().saturating_sub(start);
                if let Some(dest) = out.get_mut(..wanted_samples) {
                    dest.fill(0.0);
                    if let Some(source) = self.pending.get(start..self.pending.len()) {
                        if let Some(head) = dest.get_mut(..available_samples) {
                            head.copy_from_slice(source);
                        }
                    }
                }
                self.pending_read = self.pending.len();
            },
        }
        // Compact the FIFO once everything queued has been drained, or when
        // enough fully-consumed frames piled up to be worth shifting.
        if self.pending_read >= self.pending.len() {
            self.pending.clear();
            self.pending_read = 0;
        } else if self.pending_read >= self.block_frames * 4 * STEREO_CHANNELS {
            self.pending.drain(..self.pending_read);
            self.pending_read = 0;
        }
    }
}

/// Sample rate the drift resampler is configured for (the internal 48 kHz,
/// §0.4). Kept as a constant so the constructor and tests agree.
pub const DRIFT_SAMPLE_RATE_HZ: u32 = SAMPLE_RATE_HZ;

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
        stream_needs_drift_correction, stream_needs_drift_correction_for, DriftController,
        DriftResampler, DRIFT_PROPORTIONAL_GAIN, DRIFT_TARGET_FILL_FRAMES,
        MAX_RELATIVE_RATIO_DELTA,
    };
    use crate::mixer::STEREO_CHANNELS;
    use crate::types::{AudioEngineConfig, BUFFER_FRAMES};

    #[test]
    fn drift_constants_match_the_canonical_block_geometry() {
        assert_eq!(MAX_RELATIVE_RATIO_DELTA, 0.005);
        // Half of the 8-block Stream queue (8 / 2 * 480 frames).
        assert_eq!(DRIFT_TARGET_FILL_FRAMES, 1_920);
    }

    #[test]
    fn controller_ratio_is_unity_at_target_fill() {
        let controller = DriftController::default();
        assert_eq!(controller.target_fill_frames(), DRIFT_TARGET_FILL_FRAMES);
        let ratio = controller.ratio_for_fill(DRIFT_TARGET_FILL_FRAMES);
        assert!((ratio - 1.0).abs() < 1e-12, "ratio {ratio}");
    }

    #[test]
    fn controller_lowers_ratio_when_the_queue_is_full() {
        let controller = DriftController::default();
        let full = DRIFT_TARGET_FILL_FRAMES * 2;
        let ratio = controller.ratio_for_fill(full);
        assert!(ratio < 1.0, "ratio {ratio}");
        assert!(
            (ratio - (1.0 - DRIFT_PROPORTIONAL_GAIN)).abs() < 1e-12,
            "ratio {ratio}"
        );
    }

    #[test]
    fn controller_raises_ratio_when_the_queue_is_dry() {
        let controller = DriftController::default();
        let ratio = controller.ratio_for_fill(0);
        assert!(ratio > 1.0, "ratio {ratio}");
        assert!(
            (ratio - (1.0 + DRIFT_PROPORTIONAL_GAIN)).abs() < 1e-12,
            "ratio {ratio}"
        );
    }

    #[test]
    fn controller_clamps_the_ratio_to_the_configured_band() {
        let controller = DriftController::new(100, 1.0, MAX_RELATIVE_RATIO_DELTA);
        let high = controller.ratio_for_fill(0);
        let low = controller.ratio_for_fill(1_000_000);
        assert!(
            (high - (1.0 + MAX_RELATIVE_RATIO_DELTA)).abs() < 1e-12,
            "high {high}"
        );
        assert!(
            (low - (1.0 - MAX_RELATIVE_RATIO_DELTA)).abs() < 1e-12,
            "low {low}"
        );
    }

    #[test]
    fn controller_sanitizes_non_finite_gain_to_unity() {
        let controller = DriftController::new(100, f64::NAN, f64::INFINITY);
        assert_eq!(controller.ratio_for_fill(1_000_000), 1.0);
        assert_eq!(controller.ratio_for_fill(0), 1.0);
    }

    #[test]
    fn drift_is_on_for_the_default_configuration() {
        // No Stream device: the Stream thread renders to the "RustMixer
        // Stream" virtual device, an endpoint of its own, so its clock can
        // drift against the Monitor Bus endpoint and must be corrected.
        let config = AudioEngineConfig::default();
        assert!(stream_needs_drift_correction(&config));
    }

    #[test]
    fn drift_is_off_only_when_both_buses_name_the_same_endpoint() {
        let mut config = AudioEngineConfig::default();
        config.stream_device_id = Some("stream-device".to_owned());
        assert!(stream_needs_drift_correction(&config));

        // Monitor pinned to the same endpoint as the Stream device: no drift.
        config.monitor_device_id = "stream-device".to_owned();
        assert!(!stream_needs_drift_correction(&config));

        // Different endpoints again.
        config.monitor_device_id = "monitor-device".to_owned();
        assert!(stream_needs_drift_correction(&config));

        // A Monitor Bus pointed at the virtual device the Stream Bus uses by
        // default is the same endpoint, so an empty Stream id needs no drift.
        config.monitor_device_id = crate::types::STREAM_VIRTUAL_DEVICE_NAME.to_owned();
        config.stream_device_id = None;
        assert!(!stream_needs_drift_correction(&config));
        config.stream_device_id = Some(String::new());
        assert!(!stream_needs_drift_correction(&config));
    }

    #[test]
    fn drift_for_uses_the_runtime_monitor_endpoint() {
        let mut config = AudioEngineConfig::default();
        config.stream_device_id = Some("shared-endpoint".to_owned());
        // The profile leaves the Monitor Bus on the default endpoint.
        assert!(stream_needs_drift_correction(&config));
        // The user then picks the very endpoint the Stream Bus renders to.
        assert!(!stream_needs_drift_correction_for(
            &config,
            "shared-endpoint"
        ));
        assert!(stream_needs_drift_correction_for(&config, "other-endpoint"));
        // The virtual default of the Stream Bus is a separate endpoint from
        // any Monitor device except itself.
        let default = AudioEngineConfig::default();
        assert!(stream_needs_drift_correction_for(&default, "speakers"));
        assert!(!stream_needs_drift_correction_for(
            &default,
            crate::types::STREAM_VIRTUAL_DEVICE_NAME
        ));
    }

    #[test]
    fn resampler_rejects_a_zero_frame_block() {
        let error = DriftResampler::new(0).expect_err("zero block must fail");
        match error {
            rm_dsp::DspError::ResamplerInit { ratio, reason } => {
                assert!((ratio - 1.0).abs() < 1e-12);
                assert!(reason.contains("block_frames"), "reason {reason}");
            },
            other => panic!("unexpected error: {other:?}"),
        }
    }

    #[test]
    fn resampler_produces_exact_blocks_from_a_sine_at_unity() {
        let block = BUFFER_FRAMES as usize;
        let mut resampler = DriftResampler::new(block).expect("resampler");
        assert_eq!(resampler.block_frames(), block);

        // A 1 kHz sine at 48 kHz, fed continuously at the target fill level.
        let input: Vec<f32> = (0..8 * block)
            .map(|n| 0.5 * (std::f32::consts::TAU * 1_000.0 * n as f32 / 48_000.0).sin())
            .collect();
        let mut cursor = 0usize;
        let mut peak = 0.0f32;
        let mut crossings = 0usize;
        let mut previous = 0.0f32;

        for _ in 0..4 {
            let mut out = vec![0.0f32; block * STEREO_CHANNELS];
            resampler.render_into(
                &mut out,
                block,
                || DRIFT_TARGET_FILL_FRAMES,
                |left, right| {
                    for index in 0..left.len() {
                        let sample = input[cursor % input.len()];
                        left[index] = sample;
                        right[index] = sample;
                        cursor += 1;
                    }
                },
            );
            for frame in out.as_chunks::<STEREO_CHANNELS>().0 {
                peak = peak.max(frame[0].abs());
                if previous <= 0.0 && frame[0] > 0.0 {
                    crossings += 1;
                }
                previous = frame[0];
            }
        }
        assert!(resampler.processed_blocks() >= 4);
        assert!(peak > 0.4 && peak <= 0.5 + 0.05, "peak {peak}");
        assert!(crossings >= 3, "crossings {crossings}");
        assert_eq!(resampler.pending_frames(), 0);
        assert!((resampler.current_ratio() - 1.0).abs() < 1e-12);
    }

    #[test]
    fn resampler_keeps_the_rate_near_unity_when_drifted() {
        let block = BUFFER_FRAMES as usize;
        let mut resampler = DriftResampler::new(block).expect("resampler");

        // Empty queue for several blocks: the controller raises the ratio.
        for _ in 0..5 {
            let mut out = vec![0.0f32; block * STEREO_CHANNELS];
            resampler.render_into(
                &mut out,
                block,
                || 0,
                |left, right| {
                    for sample in left.iter_mut() {
                        *sample = 0.25;
                    }
                    for sample in right.iter_mut() {
                        *sample = 0.25;
                    }
                },
            );
        }
        let raised = resampler.current_ratio();
        assert!(raised > 1.0, "raised {raised}");
        assert!(
            raised <= 1.0 + MAX_RELATIVE_RATIO_DELTA + 1e-12,
            "raised {raised}"
        );
        assert!(resampler.ratio_updates() >= 1);

        // Full queue: the ratio swings below unity.
        for _ in 0..5 {
            let mut out = vec![0.0f32; block * STEREO_CHANNELS];
            resampler.render_into(
                &mut out,
                block,
                || DRIFT_TARGET_FILL_FRAMES * 2,
                |left, right| {
                    for sample in left.iter_mut() {
                        *sample = 0.25;
                    }
                    for sample in right.iter_mut() {
                        *sample = 0.25;
                    }
                },
            );
        }
        let lowered = resampler.current_ratio();
        assert!(lowered < 1.0, "lowered {lowered}");
        assert!(
            lowered >= 1.0 - DRIFT_PROPORTIONAL_GAIN - 1e-12,
            "lowered {lowered}"
        );
    }

    #[test]
    fn resampler_handles_requests_larger_than_one_block() {
        let block = 64usize;
        let mut resampler = DriftResampler::new(block).expect("resampler");
        let mut out = vec![0.0f32; block * 3 * STEREO_CHANNELS];
        resampler.render_into(
            &mut out,
            block * 3,
            || DRIFT_TARGET_FILL_FRAMES,
            |left, right| {
                for sample in left.iter_mut() {
                    *sample = 0.125;
                }
                for sample in right.iter_mut() {
                    *sample = 0.125;
                }
            },
        );
        assert!(
            resampler.processed_blocks() >= 3,
            "{}",
            resampler.processed_blocks()
        );
        // The later samples carry the resampled signal (non-zero once the
        // filter delay has passed).
        assert!(out[out.len() - 1].is_finite());
        assert_eq!(resampler.pending_frames(), 0);
    }
}
