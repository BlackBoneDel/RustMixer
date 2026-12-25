//! Per-channel DSP integration for the Monitor Bus and the Stream Bus.
//!
//! [`ChannelProcessor`] bundles the state the audio thread needs for one
//! session: the [`DspChain`] built from that channel's [`DspConfig`], the
//! fader and master gain ramps, and — in Product 2 — the consumer half of a
//! per-process capture ring.
//!
//! [`CaptureHub`] is the meeting point for the capture threads (#5) and the
//! render thread (#3): it hands the SPSC producer to the capture thread and the
//! consumer to the audio thread, keeping the two halves strictly separate (the
//! §1 SPSC rule: the backing buffer is never shared between producer and
//! consumer).
//!
//! ── Rendering ──────────────────────────────────────────────────────────────
//! A render pass is split into three steps so the ducking trigger can be ORed
//! across every channel before any channel applies its ducking attenuation:
//!
//! 1. [`ChannelProcessor::pull_input`] — read the capture ring (or silence)
//!    and update the channel's ducking trigger from the pre-DSP signal.
//! 2. [`ChannelProcessor::process`] — fader, DSP chain, bus master gain, then
//!    ducking attenuation, driven by the aggregated trigger state.
//! 3. [`ChannelProcessor::mix_into`] — accumulate into the Monitor Bus and/or
//!    Stream Bus mixdowns. OBS is excluded from the Stream Bus (§0.10).
//!
//! ── Module note ────────────────────────────────────────────────────────────
//! The SPSC ring ([`CaptureRing`] pair) lives here rather than behind the
//! `ringbuf` crate so the audio-thread boundary stays dependency-free and
//! verifiable offline; its contract matches the canonical §1 `HeapRb` usage
//! (`split` into producer and consumer, one thread each).

#![allow(clippy::arithmetic_side_effects)]

use crate::error::AudioError;
#[cfg(feature = "clap-plugins")]
use crate::plugins::PluginSlot;
use crate::types::{BusKind, ChannelState, SessionId, BUFFER_FRAMES, SAMPLE_RATE_HZ};
use parking_lot::Mutex;
use rm_dsp::chain::DspChain;
use rm_dsp::gain::Gain;
use rm_dsp::types::DspConfig;
use std::cell::UnsafeCell;
use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

/// Number of interleaved stereo channels in one frame.
pub const STEREO_CHANNELS: usize = 2;

/// Default capacity of the per-channel capture ring, in frames (≈ 1.33 s at
/// 48 kHz: absorbs a session switch or a scheduling hiccup).
pub const DEFAULT_CAPTURE_RING_FRAMES: usize = 64_000;

/// How long the per-channel clip flag stays asserted after a hot block, in
/// milliseconds (§3.1: `clip_flag` is "1 if peak >= -0.1 dBFS in the last
/// 500 ms").
pub const CLIP_HOLD_MS: u32 = 500;

// ==============================================================================
// SPSC CAPTURE RING
// ==============================================================================

/// Shared cursors of the SPSC ring. Written by the producer (`tail`) and the
/// consumer (`head`) with `Release`/`Acquire` (§3.1; never `Relaxed` for the
/// cross-thread hand-off).
struct RingShared {
    /// Write cursor in samples.
    tail: AtomicUsize,
    /// Read cursor in samples.
    head: AtomicUsize,
}

/// Owned backing storage of the SPSC ring.
///
/// `UnsafeCell` is required because the producer writes slots that the consumer
/// later reads; the `head`/`tail` cursors guarantee the two never touch the
/// same slot concurrently, which is the SPSC invariant.
struct RingStorage {
    /// Interleaved stereo samples, `capacity_frames * 2` long.
    samples: UnsafeCell<Vec<f32>>,
    /// Shared cursors.
    shared: RingShared,
}

// SAFETY: `RingStorage` is only ever accessed through the single producer
// handle and the single consumer handle created by `capture_ring`. A slot is
// written by the producer strictly before `tail` is published with `Release`,
// and the consumer reads it only after observing that `tail` with `Acquire`
// (and symmetrically when it advances `head`). The `Vec` itself is never
// reallocated after construction, so the pointer is stable for the lifetime of
// the `Arc`.
unsafe impl Sync for RingStorage {}
// SAFETY: as above; neither handle shares an `&mut Vec<f32>` with the other.
unsafe impl Send for RingStorage {}

/// Producer half of a per-channel capture ring (capture thread only).
pub struct CaptureProducer {
    /// Shared storage.
    storage: Arc<RingStorage>,
}

/// Consumer half of a per-channel capture ring (render thread only).
pub struct CaptureConsumer {
    /// Shared storage.
    storage: Arc<RingStorage>,
}

impl std::fmt::Debug for CaptureProducer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CaptureProducer")
            .field("capacity_frames", &self.capacity_frames())
            .finish()
    }
}

impl std::fmt::Debug for CaptureConsumer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CaptureConsumer")
            .field("capacity_frames", &self.capacity_frames())
            .finish()
    }
}

/// Creates an SPSC capture ring able to hold `capacity_frames` stereo frames.
///
/// `capacity_frames` is clamped to at least 1. The producer must only be used
/// by one thread and the consumer by another (§1 SPSC rule).
#[must_use]
pub fn capture_ring(capacity_frames: usize) -> (CaptureProducer, CaptureConsumer) {
    let frames = capacity_frames.max(1);
    let storage = Arc::new(RingStorage {
        samples: UnsafeCell::new(vec![0.0_f32; frames * STEREO_CHANNELS]),
        shared: RingShared {
            tail: AtomicUsize::new(0),
            head: AtomicUsize::new(0),
        },
    });
    (
        CaptureProducer {
            storage: Arc::clone(&storage),
        },
        CaptureConsumer { storage },
    )
}

impl CaptureProducer {
    /// Returns the capacity of the ring in stereo frames.
    #[must_use]
    pub fn capacity_frames(&self) -> usize {
        // SAFETY: storage is constructed with `frames * 2` samples and never
        // reallocated. The read happens on the producer thread while the
        // consumer only touches slots below `tail`.
        unsafe { (*self.storage.samples.get()).len() / STEREO_CHANNELS }
    }

    /// Pushes interleaved stereo frames into the ring.
    ///
    /// Returns the number of frames actually written: the ring never blocks
    /// and drops the excess when the consumer lags. A trailing partial frame
    /// is ignored.
    pub fn push_interleaved(&self, samples: &[f32]) -> usize {
        let frames = samples.len() / STEREO_CHANNELS;
        if frames == 0 {
            return 0;
        }
        // SAFETY: the producer is the single writer of `samples`; the consumer
        // never reads slots at or above `tail`.
        let buffer: &mut [f32] = unsafe { &mut *self.storage.samples.get() };
        let capacity_frames = buffer.len() / STEREO_CHANNELS;
        let tail = self.storage.shared.tail.load(Ordering::Relaxed);
        let head = self.storage.shared.head.load(Ordering::Acquire);
        let used_frames = tail.wrapping_sub(head) / STEREO_CHANNELS;
        let free_frames = capacity_frames.saturating_sub(used_frames);
        let to_write = frames.min(free_frames);
        if to_write == 0 {
            return 0;
        }

        let ring_index_frames = tail / STEREO_CHANNELS % capacity_frames;
        let first_frames = to_write.min(capacity_frames - ring_index_frames);
        let first_samples = first_frames * STEREO_CHANNELS;
        let start = ring_index_frames * STEREO_CHANNELS;
        buffer[start..start + first_samples].copy_from_slice(&samples[..first_samples]);

        let remaining_frames = to_write - first_frames;
        if remaining_frames > 0 {
            let remaining_samples = remaining_frames * STEREO_CHANNELS;
            buffer[..remaining_samples]
                .copy_from_slice(&samples[first_samples..first_samples + remaining_samples]);
        }

        // Release: the samples above must be visible before the new tail.
        self.storage.shared.tail.store(
            tail.wrapping_add(to_write * STEREO_CHANNELS),
            Ordering::Release,
        );
        to_write
    }

    /// Returns `true` when the ring has no free room for one more frame.
    #[must_use]
    pub fn is_full(&self) -> bool {
        let tail = self.storage.shared.tail.load(Ordering::Relaxed);
        let head = self.storage.shared.head.load(Ordering::Acquire);
        let capacity_samples = self.capacity_frames() * STEREO_CHANNELS;
        tail.wrapping_sub(head) >= capacity_samples
    }

    /// Returns the number of frames currently readable.
    #[must_use]
    pub fn used_frames(&self) -> usize {
        let tail = self.storage.shared.tail.load(Ordering::Relaxed);
        let head = self.storage.shared.head.load(Ordering::Acquire);
        tail.wrapping_sub(head) / STEREO_CHANNELS
    }
}

impl CaptureConsumer {
    /// Returns the capacity of the ring in stereo frames.
    #[must_use]
    pub fn capacity_frames(&self) -> usize {
        // SAFETY: same invariant as `CaptureProducer::capacity_frames`.
        unsafe { (*self.storage.samples.get()).len() / STEREO_CHANNELS }
    }

    /// Fills `out` with the next interleaved stereo frames from the ring.
    ///
    /// Returns the number of frames copied. When the ring is empty the missing
    /// frames are left as zeros in `out`, so a lagging capture thread produces
    /// silence rather than stale audio. Every sample of every complete frame in
    /// `out` is overwritten (zero when absent).
    pub fn pop_interleaved(&self, out: &mut [f32]) -> usize {
        let want_frames = out.len() / STEREO_CHANNELS;
        if want_frames == 0 {
            return 0;
        }
        // SAFETY: the consumer is the single reader of `samples` and only
        // touches slots in `head..tail`, which the producer has published.
        let buffer: &[f32] = unsafe { &*self.storage.samples.get() };
        let capacity_frames = buffer.len() / STEREO_CHANNELS;
        let head = self.storage.shared.head.load(Ordering::Relaxed);
        let tail = self.storage.shared.tail.load(Ordering::Acquire);
        let available_frames = tail.wrapping_sub(head) / STEREO_CHANNELS;
        let to_copy = want_frames.min(available_frames);

        if to_copy > 0 {
            let ring_index_frames = head / STEREO_CHANNELS % capacity_frames;
            let first_frames = to_copy.min(capacity_frames - ring_index_frames);
            let first_samples = first_frames * STEREO_CHANNELS;
            let start = ring_index_frames * STEREO_CHANNELS;
            out[..first_samples].copy_from_slice(&buffer[start..start + first_samples]);

            let remaining_frames = to_copy - first_frames;
            if remaining_frames > 0 {
                let remaining_samples = remaining_frames * STEREO_CHANNELS;
                out[first_samples..first_samples + remaining_samples]
                    .copy_from_slice(&buffer[..remaining_samples]);
            }

            // Release: the consumer has finished reading before head advances.
            self.storage.shared.head.store(
                head.wrapping_add(to_copy * STEREO_CHANNELS),
                Ordering::Release,
            );
        }

        let copied_samples = to_copy * STEREO_CHANNELS;
        let total_samples = want_frames * STEREO_CHANNELS;
        if copied_samples < total_samples {
            out[copied_samples..total_samples].fill(0.0);
        }
        to_copy
    }

    /// Returns the number of frames currently readable.
    #[must_use]
    pub fn available_frames(&self) -> usize {
        let head = self.storage.shared.head.load(Ordering::Relaxed);
        let tail = self.storage.shared.tail.load(Ordering::Acquire);
        tail.wrapping_sub(head) / STEREO_CHANNELS
    }
}

// ==============================================================================
// CAPTURE HUB
// ==============================================================================

/// One slot of the capture hub: the consumer waiting for the render thread.
struct CaptureSlot {
    /// Consumer half, taken exactly once by the mixer.
    consumer: Option<CaptureConsumer>,
    /// Process identifier owning the capture, for diagnostics.
    pid: u32,
}

/// Registry of per-session capture rings.
///
/// The session/capture layer calls [`CaptureHub::register`] when a process
/// starts being captured; the render thread calls [`CaptureHub::take_consumer`]
/// once to own the consumer. The ring is removed when the session disappears.
#[derive(Default)]
pub struct CaptureHub {
    /// Slots keyed by hot-path session id.
    slots: Mutex<HashMap<SessionId, CaptureSlot>>,
}

impl CaptureHub {
    /// Creates an empty hub.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Registers a capture ring for `session_id`/`pid` and returns its producer.
    ///
    /// A previous ring for the same session is replaced (dropping its
    /// producer/consumer, which is the documented way to stop a capture).
    pub fn register(
        &self,
        session_id: SessionId,
        pid: u32,
        capacity_frames: usize,
    ) -> CaptureProducer {
        let (producer, consumer) = capture_ring(capacity_frames);
        let mut slots = self.slots.lock();
        slots.insert(
            session_id,
            CaptureSlot {
                consumer: Some(consumer),
                pid,
            },
        );
        producer
    }

    /// Takes the consumer half for `session_id` (the mixer calls this once).
    pub fn take_consumer(&self, session_id: SessionId) -> Option<CaptureConsumer> {
        self.slots
            .lock()
            .get_mut(&session_id)
            .and_then(|slot| slot.consumer.take())
    }

    /// Removes the capture ring of `session_id`, returning `true` if present.
    pub fn unregister(&self, session_id: SessionId) -> bool {
        self.slots.lock().remove(&session_id).is_some()
    }

    /// Returns `true` when a ring is registered for `session_id`.
    #[must_use]
    pub fn contains(&self, session_id: SessionId) -> bool {
        self.slots.lock().contains_key(&session_id)
    }

    /// Returns the number of registered rings.
    #[must_use]
    pub fn len(&self) -> usize {
        self.slots.lock().len()
    }

    /// Returns `true` when no ring is registered.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.slots.lock().is_empty()
    }

    /// Returns `(session_id, pid)` for every registered capture.
    #[must_use]
    pub fn active_captures(&self) -> Vec<(SessionId, u32)> {
        self.slots
            .lock()
            .iter()
            .map(|(id, slot)| (*id, slot.pid))
            .collect()
    }
}

// ==============================================================================
// PER-CHANNEL PROCESSOR
// ==============================================================================

/// Audio-thread state for one channel: input ring, DSP chain and gain ramps.
pub struct ChannelProcessor {
    /// Hot-path session identifier (matches the shared channel state).
    pub session_id: SessionId,
    /// DSP chain built from the channel's [`DspConfig`].
    chain: DspChain,
    /// Fader gain ramp (click-free).
    fader_gain: Gain,
    /// Consumer half of the capture ring, if capture is active for the channel.
    capture: Option<CaptureConsumer>,
    /// Scratch buffer holding the pre-mixdown channel signal (pre-allocated).
    scratch: Vec<f32>,
    /// Bus the channel is routed to.
    bus: BusKind,
    /// Frames remaining in the 500 ms clip-flag hold (§3.1).
    clip_hold_frames: u32,
    /// Product 3 plugin slot (feature `clap-plugins`), drained once per block
    /// and processed after the built-in DSP chain.
    #[cfg(feature = "clap-plugins")]
    plugin_slot: Option<PluginSlot>,
}

impl ChannelProcessor {
    /// Builds a processor for `state` at the internal sample rate.
    ///
    /// `capture` is the consumer half of the channel's capture ring (Product 2,
    /// `None` while no capture is active). The chain starts from
    /// [`DspConfig::default`] (all stages bypassed); the mixer applies the
    /// channel's configured [`DspConfig`] through [`ChannelProcessor::rebuild_chain`].
    ///
    /// # Errors
    ///
    /// Returns [`AudioError::Unexpected`] when a DSP stage cannot be built at
    /// the canonical sample rate (never in practice).
    pub fn new(
        state: &ChannelState,
        capture: Option<CaptureConsumer>,
        scratch_frames: usize,
    ) -> Result<Self, AudioError> {
        let cfg = DspConfig::default();
        let chain = DspChain::from_config(&cfg, SAMPLE_RATE_HZ)
            .map_err(|error| AudioError::Unexpected(format!("channel DSP chain: {error}")))?;
        let fader_gain = Gain::from_config(&cfg, SAMPLE_RATE_HZ)
            .map_err(|error| AudioError::Unexpected(format!("channel fader ramp: {error}")))?;
        Ok(Self {
            session_id: state.session_id,
            chain,
            fader_gain,
            capture,
            scratch: vec![0.0_f32; scratch_frames.saturating_mul(STEREO_CHANNELS)],
            bus: state.bus,
            clip_hold_frames: 0,
            #[cfg(feature = "clap-plugins")]
            plugin_slot: None,
        })
    }

    /// Attaches the channel's plugin slot (feature `clap-plugins`).
    #[cfg(feature = "clap-plugins")]
    pub fn set_plugin_slot(&mut self, slot: PluginSlot) {
        self.plugin_slot = Some(slot);
    }

    /// Returns the channel's plugin slot, when attached.
    #[cfg(feature = "clap-plugins")]
    #[must_use]
    pub fn plugin_slot(&self) -> Option<&PluginSlot> {
        self.plugin_slot.as_ref()
    }

    /// Returns the channel's plugin slot mutably, when attached.
    #[cfg(feature = "clap-plugins")]
    pub fn plugin_slot_mut(&mut self) -> Option<&mut PluginSlot> {
        self.plugin_slot.as_mut()
    }

    /// Rebuilds the DSP chain from a new [`DspConfig`].
    ///
    /// # Errors
    ///
    /// Returns [`AudioError::Unexpected`] when a stage rejects the config; the
    /// previous chain stays in place.
    pub fn rebuild_chain(&mut self, cfg: &DspConfig) -> Result<(), AudioError> {
        let chain = DspChain::from_config(cfg, SAMPLE_RATE_HZ)
            .map_err(|error| AudioError::Unexpected(format!("DSP config: {error}")))?;
        self.chain = chain;
        Ok(())
    }

    /// Returns the bus the channel is routed to.
    #[must_use]
    pub fn bus(&self) -> BusKind {
        self.bus
    }

    /// Updates the bus the channel is routed to.
    pub fn set_bus(&mut self, bus: BusKind) {
        self.bus = bus;
    }

    /// Returns `true` when the channel contributes to the Stream Bus. OBS is
    /// excluded there to avoid a capture loop (§0.10).
    #[must_use]
    pub fn contributes_to_stream(&self, state: &ChannelState) -> bool {
        self.bus == BusKind::Stream && !crate::session::is_obs_executable(&state.exe_path)
    }

    /// Returns a reference to the channel's DSP chain.
    #[must_use]
    pub fn chain(&self) -> &DspChain {
        &self.chain
    }

    /// Returns a mutable reference to the channel's DSP chain.
    pub fn chain_mut(&mut self) -> &mut DspChain {
        &mut self.chain
    }

    /// Step 1: pulls the channel input from its capture ring (or silence) and
    /// updates the ducking trigger from the pre-DSP signal.
    ///
    /// Returns `true` when this channel currently triggers ducking.
    pub fn pull_input(&mut self, frames: usize) -> bool {
        let sample_count = frames.saturating_mul(STEREO_CHANNELS);
        if sample_count == 0 || sample_count > self.scratch.len() {
            return false;
        }
        let block = &mut self.scratch[..sample_count];
        match &self.capture {
            Some(consumer) => {
                consumer.pop_interleaved(block);
            },
            None => block.fill(0.0),
        }
        self.chain.process_trigger(block)
    }

    /// Step 2: fader, DSP chain and ducking attenuation, in place on the
    /// channel's scratch buffer.
    ///
    /// The bus master gain is applied once on the summed mixdown by the mixer,
    /// not per channel, so a channel's contribution is independent of how many
    /// other channels are playing.
    pub fn process(&mut self, state: &ChannelState, frames: usize, ducking_active: bool) {
        let sample_count = frames.saturating_mul(STEREO_CHANNELS);
        if sample_count == 0 || sample_count > self.scratch.len() {
            return;
        }
        let block = &mut self.scratch[..sample_count];

        // Fader: linear 0.0..=1.0 from the shared atomic (Acquire).
        let fader = state.fader_volume.load(Ordering::Acquire).clamp(0.0, 1.0);
        let muted = state.muted.load(Ordering::Acquire) != 0;
        let fader_target = if muted { 0.0 } else { fader };
        let _ = self.fader_gain.set_target_linear(fader_target);
        self.fader_gain.process_interleaved(block);

        // DSP chain: gain -> gate -> de-esser -> EQ -> compressor -> limiter
        // -> ducking target.
        self.chain.process_interleaved(block, ducking_active);

        // Product 3 plugin slot (feature `clap-plugins`): runs after the
        // built-in chain and before the bus mixdown, so the channel fader,
        // ducking and master gain still apply on top of the plugin output.
        #[cfg(feature = "clap-plugins")]
        if let Some(slot) = self.plugin_slot.as_mut() {
            slot.process(block, frames);
        }
    }

    /// Compares two blocks for residual signal (used to skip silent channels).
    fn has_signal(block: &[f32]) -> bool {
        block.iter().any(|sample| sample.abs() > 1.0e-7)
    }

    /// Step 3: accumulates the channel's processed signal into the bus it is
    /// routed to. Returns `true` when something was mixed.
    pub fn mix_into(
        &self,
        state: &ChannelState,
        frames: usize,
        monitor: &mut [f32],
        stream: &mut [f32],
    ) -> bool {
        let sample_count = frames.saturating_mul(STEREO_CHANNELS);
        if sample_count == 0 || sample_count > self.scratch.len() {
            return false;
        }
        let block = &self.scratch[..sample_count];
        if !Self::has_signal(block) {
            return false;
        }
        match self.bus {
            BusKind::Monitor => {
                for (dst, src) in monitor.iter_mut().zip(block.iter()) {
                    *dst += *src;
                }
                true
            },
            BusKind::Stream => {
                if self.contributes_to_stream(state) {
                    for (dst, src) in stream.iter_mut().zip(block.iter()) {
                        *dst += *src;
                    }
                    true
                } else {
                    false
                }
            },
        }
    }

    /// Mixes the current contribution into `monitor` regardless of the
    /// channel's bus assignment.
    ///
    /// Used by exclusive mode: while one session owns the output, only that
    /// channel sounds and it is heard on the Monitor Bus even if it is routed
    /// to the Stream Bus (which is suspended).
    pub fn mix_into_monitor_only(&self, frames: usize, monitor: &mut [f32]) -> bool {
        let sample_count = frames.saturating_mul(STEREO_CHANNELS);
        if sample_count == 0 || sample_count > self.scratch.len() {
            return false;
        }
        let block = &self.scratch[..sample_count];
        if !Self::has_signal(block) {
            return false;
        }
        for (dst, src) in monitor.iter_mut().zip(block.iter()) {
            *dst += *src;
        }
        true
    }

    /// Zeroes the channel's meters and clip flag (state suspended by exclusive
    /// mode: the channel contributes silence).
    pub fn silence_meters(&mut self, state: &ChannelState) {
        crate::engine::update_meters(state, &[]);
        self.clip_hold_frames = 0;
    }

    /// Returns the scratch buffer (the channel's current contribution).
    #[must_use]
    pub fn contribution(&self, frames: usize) -> &[f32] {
        let sample_count = frames
            .saturating_mul(STEREO_CHANNELS)
            .min(self.scratch.len());
        &self.scratch[..sample_count]
    }

    /// Refreshes the channel's peak/RMS meters and the clip flag.
    ///
    /// The clip flag stays asserted for 500 ms after the last block whose peak
    /// reached -0.1 dBFS (§3.1), so a single hot sample is visible to the 20 Hz
    /// UI polling instead of disappearing between ticks.
    pub fn update_meters(&mut self, state: &ChannelState, frames: usize) {
        let sample_count = frames
            .saturating_mul(STEREO_CHANNELS)
            .min(self.scratch.len());
        let contribution_len = sample_count;
        crate::engine::update_meters(state, &self.scratch[..contribution_len]);

        let hold_frames = CLIP_HOLD_MS.saturating_mul(crate::types::SAMPLE_RATE_HZ) / 1_000;
        let clipped = state.clip_flag.load(Ordering::Acquire) != 0;
        if clipped {
            self.clip_hold_frames = hold_frames;
        } else if self.clip_hold_frames > 0 {
            let frames_u32 = u32::try_from(frames).unwrap_or(u32::MAX);
            self.clip_hold_frames = self.clip_hold_frames.saturating_sub(frames_u32);
            if self.clip_hold_frames > 0 {
                state.clip_flag.store(1, Ordering::Release);
            }
        }
    }
}

// ==============================================================================
// STREAM BUS HAND-OFF
// ==============================================================================

/// Number of 480-frame blocks the Stream Bus queue can hold.
pub const STREAM_BLOCK_QUEUE_DEPTH: usize = 8;

/// Frames in one Stream Bus block (the canonical 10 ms buffer, §0.4).
pub const STREAM_BLOCK_FRAMES: usize = BUFFER_FRAMES as usize;

/// Lock-free hand-off of finished Stream Bus blocks from the mixer to the
/// Stream Bus render loop (thread #4).
///
/// The mixer is the single producer; the Stream render loop is the single
/// consumer. Both ends are halves of one [`capture_ring`], so the queue obeys
/// the same SPSC rule as the capture rings.
#[derive(Debug)]
pub struct StreamBlockQueue {
    /// Producer half (mixer thread).
    producer: CaptureProducer,
    /// Consumer half (Stream Bus render thread).
    consumer: CaptureConsumer,
}

impl StreamBlockQueue {
    /// Creates a queue with [`STREAM_BLOCK_QUEUE_DEPTH`] block slots.
    #[must_use]
    pub fn new() -> Self {
        let (producer, consumer) = capture_ring(STREAM_BLOCK_QUEUE_DEPTH * STREAM_BLOCK_FRAMES);
        Self { producer, consumer }
    }

    /// Splits the queue into its producer half (mixer) and consumer half
    /// (Stream Bus render thread).
    #[must_use]
    pub fn split(self) -> (CaptureProducer, CaptureConsumer) {
        (self.producer, self.consumer)
    }

    /// Pushes one finished Stream block; returns `false` when the queue is full
    /// (the Stream Bus drops the block and stays in sync with the mixer).
    pub fn push_block(&self, block: &[f32]) -> bool {
        self.producer.push_interleaved(block) == block.len() / STEREO_CHANNELS
    }

    /// Pops one block, zero-filling when the Stream Bus lags behind the mixer.
    pub fn pop_block(&self, out: &mut [f32]) -> usize {
        self.consumer.pop_interleaved(out)
    }
}

impl Default for StreamBlockQueue {
    fn default() -> Self {
        Self::new()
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
        capture_ring, CaptureHub, ChannelProcessor, StreamBlockQueue, DEFAULT_CAPTURE_RING_FRAMES,
        STEREO_CHANNELS, STREAM_BLOCK_QUEUE_DEPTH,
    };
    use crate::session::{SessionDescriptor, SessionRegistry};
    use crate::types::{BusKind, SessionId};
    use std::sync::atomic::Ordering;

    fn stereo_sine(frames: usize, amplitude: f32) -> Vec<f32> {
        let mut out = Vec::with_capacity(frames * STEREO_CHANNELS);
        for n in 0..frames {
            let value = amplitude * (n as f32 * 0.05).sin();
            out.push(value);
            out.push(value);
        }
        out
    }

    #[test]
    fn ring_is_fifo_and_preserves_frames() {
        let (producer, consumer) = capture_ring(16);
        assert_eq!(producer.capacity_frames(), 16);
        assert_eq!(consumer.capacity_frames(), 16);
        let input = stereo_sine(10, 0.5);
        assert_eq!(producer.push_interleaved(&input), 10);
        let mut output = vec![0.0_f32; 20];
        assert_eq!(consumer.pop_interleaved(&mut output), 10);
        assert_eq!(output, input);
        assert_eq!(consumer.available_frames(), 0);
    }

    #[test]
    fn ring_wraps_and_drops_when_full() {
        let (producer, consumer) = capture_ring(8);
        // Fill the ring completely without reading.
        for _ in 0..5 {
            let chunk = vec![0.0_f32; 2 * 6];
            producer.push_interleaved(&chunk);
        }
        assert!(producer.is_full());
        assert_eq!(producer.used_frames(), 8);
        // A full ring accepts nothing (non-blocking push, excess dropped).
        assert_eq!(producer.push_interleaved(&vec![7.0_f32; 2 * 6]), 0);

        // Drain everything: the first 8 frames came from the first block.
        let mut first = vec![0.0_f32; 2 * 8];
        assert_eq!(consumer.pop_interleaved(&mut first), 8);
        assert!(first.iter().all(|sample| *sample == 0.0));

        // The ring is empty again and now wraps: write 6 frames, read 2
        // (advancing head), then write 4 more across the wrap boundary.
        let six = vec![1.0_f32; 2 * 6];
        assert_eq!(producer.push_interleaved(&six), 6);
        let mut two = vec![0.0_f32; 2 * 2];
        assert_eq!(consumer.pop_interleaved(&mut two), 2);
        let four = vec![9.0_f32; 2 * 4];
        assert_eq!(producer.push_interleaved(&four), 4);

        let mut all = vec![0.0_f32; 2 * 8];
        assert_eq!(consumer.pop_interleaved(&mut all), 8);
        // Frames 0..4 are the remaining ones, frames 4..8 are the 9.0 block.
        assert!(all[..8].iter().all(|sample| *sample == 1.0));
        assert!(all[8..].iter().all(|sample| *sample == 9.0));
    }

    #[test]
    fn ring_returns_silence_when_empty() {
        let (_producer, consumer) = capture_ring(4);
        let mut out = vec![1.0_f32; 2 * 3];
        assert_eq!(consumer.pop_interleaved(&mut out), 0);
        assert!(out.iter().all(|sample| *sample == 0.0));
    }

    #[test]
    fn ring_producers_and_consumers_move_across_threads() {
        let (producer, consumer) = capture_ring(64);
        let handle = std::thread::spawn(move || {
            let input = stereo_sine(32, 0.25);
            let pushed = producer.push_interleaved(&input);
            (pushed, input)
        });
        let (pushed, input) = handle.join().expect("producer thread");
        assert_eq!(pushed, 32);
        let mut out = vec![0.0_f32; 2 * 32];
        assert_eq!(consumer.pop_interleaved(&mut out), 32);
        assert_eq!(out, input);
    }

    #[test]
    fn default_capture_ring_is_about_one_second() {
        assert_eq!(DEFAULT_CAPTURE_RING_FRAMES, 64_000);
        assert_eq!(DEFAULT_CAPTURE_RING_FRAMES / 48_000, 1);
    }

    #[test]
    fn capture_hub_hands_the_consumer_once() {
        let hub = CaptureHub::new();
        let id = SessionId::from_guid_str("app-1");
        assert!(hub.is_empty());
        let producer = hub.register(id, 4242, 32);
        assert!(hub.contains(id));
        assert_eq!(hub.len(), 1);
        assert_eq!(hub.active_captures(), vec![(id, 4242)]);

        let consumer = hub.take_consumer(id).expect("consumer");
        assert!(hub.take_consumer(id).is_none());
        let block = stereo_sine(16, 0.1);
        assert_eq!(producer.push_interleaved(&block), 16);
        let mut out = vec![0.0_f32; 32];
        assert_eq!(consumer.pop_interleaved(&mut out), 16);
        assert_eq!(out, block);

        assert!(hub.unregister(id));
        assert!(!hub.unregister(id));
        assert!(hub.is_empty());
    }

    #[test]
    fn mixer_routes_monitor_and_stream_buses_separately() {
        let registry = SessionRegistry::new();
        let monitor_desc = SessionDescriptor::from_com("guid-monitor", 10, "Spotify", "");
        let monitor_state = registry.insert(&monitor_desc, BusKind::Monitor);
        let stream_desc = SessionDescriptor::from_com("guid-stream", 20, "Discord", "");
        let stream_state = registry.insert(&stream_desc, BusKind::Stream);

        let (monitor_tx, monitor_rx) = capture_ring(64);
        let (stream_tx, stream_rx) = capture_ring(64);

        let mut monitor_proc =
            ChannelProcessor::new(&monitor_state, Some(monitor_rx), 480).expect("proc");
        let mut stream_proc =
            ChannelProcessor::new(&stream_state, Some(stream_rx), 480).expect("proc");

        let mut monitor_out = vec![0.0_f32; 2 * 16];
        let mut stream_out = vec![0.0_f32; 2 * 16];

        monitor_tx.push_interleaved(&vec![0.2_f32; 2 * 16]);
        stream_tx.push_interleaved(&vec![0.3_f32; 2 * 16]);

        let _ = monitor_proc.pull_input(16);
        let _ = stream_proc.pull_input(16);
        monitor_proc.process(&monitor_state, 16, false);
        stream_proc.process(&stream_state, 16, false);
        assert!(monitor_proc.mix_into(&monitor_state, 16, &mut monitor_out, &mut stream_out));
        assert!(stream_proc.mix_into(&stream_state, 16, &mut monitor_out, &mut stream_out));

        // The fader/master ramps are 10 ms (480 frames), so the first frames
        // are still ramping from unity; the settled tail matches the input.
        assert!(monitor_out.iter().all(|s| (*s - 0.2).abs() < 1e-5));
        assert!(stream_out.iter().all(|s| (*s - 0.3).abs() < 1e-5));
    }

    #[test]
    fn fader_read_is_clamped_to_full_scale() {
        let registry = SessionRegistry::new();
        let desc = SessionDescriptor::from_com("guid-clamp", 12, "App", "");
        let state = registry.insert(&desc, BusKind::Monitor);
        let (tx, rx) = capture_ring(2_048);
        let mut proc = ChannelProcessor::new(&state, Some(rx), 480).expect("proc");
        // A bogus atomic value above unity must never produce gain > 1.
        state.fader_volume.store(3.0, Ordering::Release);
        let block = vec![0.25_f32; 2 * 480];
        tx.push_interleaved(&block);
        let _ = proc.pull_input(480);
        proc.process(&state, 480, false);
        let tail = proc.contribution(480)[2 * 479];
        assert!(tail <= 0.2501, "tail {tail} exceeded unity");
        assert!((tail - 0.25).abs() < 1e-3, "tail {tail} not at unity");

        // Negative values collapse to silence.
        state.fader_volume.store(-1.0, Ordering::Release);
        tx.push_interleaved(&block);
        let _ = proc.pull_input(480);
        proc.process(&state, 480, false);
        let tail = proc.contribution(480)[2 * 479];
        assert!(tail.abs() < 1e-3, "negative fader tail {tail}");
    }

    #[test]
    fn fader_and_mute_scale_the_contribution() {
        let registry = SessionRegistry::new();
        let desc = SessionDescriptor::from_com("guid-fader", 11, "App", "");
        let state = registry.insert(&desc, BusKind::Monitor);
        let (tx, rx) = capture_ring(2_048);
        // The scratch buffer holds one 480-frame block (BLOCK_SAMPLES/2).
        let mut proc = ChannelProcessor::new(&state, Some(rx), 480).expect("proc");
        state.fader_volume.store(0.5, Ordering::Release);

        let block = vec![0.4_f32; 2 * 480];
        tx.push_interleaved(&block);
        let _ = proc.pull_input(480);
        proc.process(&state, 480, false);
        let contribution = proc.contribution(480);
        // The fader ramp is 10 ms = 480 frames, so it reaches 0.5 on the last
        // frame of the block.
        let last = contribution[2 * 479];
        assert!((last - 0.2).abs() < 1e-3, "tail {last}");
        // An earlier frame is still part-way through the ramp.
        assert!(contribution[2 * 240] > 0.2 && contribution[2 * 240] < 0.4);

        state.muted.store(1, Ordering::Release);
        tx.push_interleaved(&block);
        let _ = proc.pull_input(480);
        proc.process(&state, 480, false);
        // The mute ramp also takes a full block to reach silence.
        let last = proc.contribution(480)[2 * 479];
        assert!(last.abs() < 1e-3, "muted tail {last}");
    }

    #[cfg(feature = "clap-plugins")]
    #[test]
    fn a_channel_plugin_slot_runs_after_the_dsp_chain_before_the_bus() {
        use crate::plugins::{NativeGainInstance, PluginCommand, PluginSlot, PluginSlotHandle};
        let registry = SessionRegistry::new();
        let desc = SessionDescriptor::from_com("guid-plugin", 13, "Plugged", "");
        let state = registry.insert(&desc, BusKind::Monitor);
        let (tx, rx) = capture_ring(2_048);
        let mut proc = ChannelProcessor::new(&state, Some(rx), 480).expect("proc");
        // The channel fader is at unity so the plugin's effect is measurable.
        state.fader_volume.store(1.0, Ordering::Release);
        let handle = PluginSlotHandle::new();
        proc.set_plugin_slot(PluginSlot::new(handle.mailbox()));
        assert!(proc.plugin_slot().is_some());

        // No plugin loaded: the block passes through untouched.
        tx.push_interleaved(&vec![0.5_f32; 2 * 480]);
        let _ = proc.pull_input(480);
        proc.process(&state, 480, false);
        assert!((proc.contribution(480)[2 * 479] - 0.5).abs() < 1e-3);

        // A gain-0.25 plugin attenuates the channel output.
        assert!(handle.send(PluginCommand::Load(Box::new(NativeGainInstance::new(0.25)))));
        tx.push_interleaved(&vec![0.5_f32; 2 * 480]);
        let _ = proc.pull_input(480);
        proc.process(&state, 480, false);
        let tail = proc.contribution(480)[2 * 479];
        assert!((tail - 0.125).abs() < 1e-3, "plugin tail {tail}");
        assert!(proc.plugin_slot().expect("slot").is_active());

        // Bypassing the plugin restores the dry signal.
        assert!(handle.send(PluginCommand::SetBypassed(true)));
        tx.push_interleaved(&vec![0.5_f32; 2 * 480]);
        let _ = proc.pull_input(480);
        proc.process(&state, 480, false);
        let tail = proc.contribution(480)[2 * 479];
        assert!((tail - 0.5).abs() < 1e-3, "bypassed tail {tail}");

        // The fader still applies on top of the plugin output.
        assert!(handle.send(PluginCommand::SetBypassed(false)));
        state.fader_volume.store(0.5, Ordering::Release);
        tx.push_interleaved(&vec![0.5_f32; 2 * 480]);
        let _ = proc.pull_input(480);
        proc.process(&state, 480, false);
        let tail = proc.contribution(480)[2 * 479];
        assert!(
            (tail - 0.0625).abs() < 1e-3,
            "fader plus plugin tail {tail}"
        );
        assert!(proc.plugin_slot_mut().is_some());

        // Attaching a second slot replaces the first.
        let other = PluginSlotHandle::new();
        assert!(other.send(PluginCommand::Load(Box::new(NativeGainInstance::new(2.0)))));
        proc.set_plugin_slot(PluginSlot::new(other.mailbox()));
        tx.push_interleaved(&vec![0.5_f32; 2 * 480]);
        let _ = proc.pull_input(480);
        proc.process(&state, 480, false);
        // 0.5 input * 0.5 fader * 2.0 new plugin gain = 0.5.
        let tail = proc.contribution(480)[2 * 479];
        assert!((tail - 0.5).abs() < 1e-3, "replaced slot tail {tail}");
    }

    #[test]
    fn obs_is_excluded_from_the_stream_bus() {
        let registry = SessionRegistry::new();
        let desc = SessionDescriptor::from_com(
            "guid-obs",
            30,
            "OBS",
            r"C:\Program Files\obs-studio\bin\64bit\obs64.exe",
        );
        let obs_state = registry.insert(&desc, BusKind::Stream);
        let (tx, rx) = capture_ring(64);
        let mut proc = ChannelProcessor::new(&obs_state, Some(rx), 16).expect("proc");
        assert!(!proc.contributes_to_stream(&obs_state));

        let block = vec![0.4_f32; 2 * 8];
        tx.push_interleaved(&block);
        let mut monitor_out = vec![0.0_f32; 2 * 8];
        let mut stream_out = vec![0.0_f32; 2 * 8];
        let _ = proc.pull_input(8);
        proc.process(&obs_state, 8, false);
        assert!(!proc.mix_into(&obs_state, 8, &mut monitor_out, &mut stream_out));
        assert!(stream_out.iter().all(|s| *s == 0.0));
    }

    #[test]
    fn clip_flag_is_held_for_half_a_second() {
        let registry = SessionRegistry::new();
        let desc = SessionDescriptor::from_com("guid-clip", 12, "Hot", "");
        let state = registry.insert(&desc, BusKind::Monitor);
        let (tx, rx) = capture_ring(4_096);
        let mut proc = ChannelProcessor::new(&state, Some(rx), 480).expect("proc");

        // One hot block (peak 0.995 >= -0.1 dBFS).
        tx.push_interleaved(&vec![0.995_f32; 2 * 480]);
        let _ = proc.pull_input(480);
        proc.process(&state, 480, false);
        proc.update_meters(&state, 480);
        assert_eq!(state.clip_flag.load(Ordering::Acquire), 1);

        // 480 frames later (10 ms) the clip flag is still held...
        let _ = proc.pull_input(480);
        proc.process(&state, 480, false);
        proc.update_meters(&state, 480);
        assert_eq!(state.clip_flag.load(Ordering::Acquire), 1);

        // ...and after 500 ms of silence it has cleared.
        for _ in 0..60 {
            let _ = proc.pull_input(480);
            proc.process(&state, 480, false);
            proc.update_meters(&state, 480);
        }
        assert_eq!(state.clip_flag.load(Ordering::Acquire), 0);
    }

    #[test]
    fn ducking_trigger_on_one_channel_ducks_another() {
        let registry = SessionRegistry::new();
        let voice_desc = SessionDescriptor::from_com("guid-voice", 40, "Voice", "");
        let voice_state = registry.insert(&voice_desc, BusKind::Monitor);
        let music_desc = SessionDescriptor::from_com("guid-music", 41, "Music", "");
        let music_state = registry.insert(&music_desc, BusKind::Monitor);

        let mut voice_cfg = rm_dsp::types::DspConfig::default();
        voice_cfg.ducking_trigger = true;
        let mut music_cfg = rm_dsp::types::DspConfig::default();
        music_cfg.ducking_target = true;

        let (voice_tx, voice_rx) = capture_ring(4_096);
        let (music_tx, music_rx) = capture_ring(4_096);
        let mut voice_proc =
            ChannelProcessor::new(&voice_state, Some(voice_rx), 480).expect("proc");
        let mut music_proc =
            ChannelProcessor::new(&music_state, Some(music_rx), 480).expect("proc");
        voice_proc.rebuild_chain(&voice_cfg).expect("voice chain");
        music_proc.rebuild_chain(&music_cfg).expect("music chain");

        // Voice is loud (0.5), music is steady (0.5).
        voice_tx.push_interleaved(&vec![0.5_f32; 2 * 480]);
        music_tx.push_interleaved(&vec![0.5_f32; 2 * 480]);

        // Pass 1: the voice channel triggers ducking.
        assert!(voice_proc.pull_input(480));
        assert!(!music_proc.pull_input(480));

        // Pass 2: both channels process with the aggregated trigger active.
        music_proc.process(&music_state, 480, true);
        voice_proc.process(&voice_state, 480, true);

        // The music channel is ducked: its tail is well below the 0.5 input
        // (the default 100 ms attack has only started within one 10 ms block,
        // so check the ducking state rather than the exact gain).
        assert!(music_proc.chain().is_ducked() || music_proc.chain().is_triggering());
        let tail = music_proc.contribution(480)[2 * 479];
        assert!(tail < 0.5, "music tail {tail} was not attenuated");
        assert!(voice_proc.chain().is_triggering());
    }

    #[test]
    fn a_silent_channel_is_not_counted_as_mixed() {
        let registry = SessionRegistry::new();
        let desc = SessionDescriptor::from_com("guid-silent", 13, "Quiet", "");
        let state = registry.insert(&desc, BusKind::Monitor);
        let (tx, rx) = capture_ring(2_048);
        let mut proc = ChannelProcessor::new(&state, Some(rx), 480).expect("proc");

        // Nothing was pushed: the ring yields silence, so the channel has no
        // signal to contribute and mix_into must report "nothing mixed".
        let _ = proc.pull_input(480);
        proc.process(&state, 480, false);
        let mut monitor_out = vec![0.0_f32; 2 * 480];
        let mut stream_out = vec![0.0_f32; 2 * 480];
        assert!(!proc.mix_into(&state, 480, &mut monitor_out, &mut stream_out));
        assert!(monitor_out.iter().all(|s| *s == 0.0));

        // A real signal is mixed and reported.
        tx.push_interleaved(&vec![0.3_f32; 2 * 480]);
        let _ = proc.pull_input(480);
        proc.process(&state, 480, false);
        assert!(proc.mix_into(&state, 480, &mut monitor_out, &mut stream_out));
        assert!(monitor_out[2 * 479].abs() > 0.2);
    }

    #[test]
    fn oversized_blocks_are_refused_without_touching_the_scratch() {
        let registry = SessionRegistry::new();
        let desc = SessionDescriptor::from_com("guid-oversize", 14, "Big", "");
        let state = registry.insert(&desc, BusKind::Monitor);
        let (tx, rx) = capture_ring(2_048);
        // Scratch holds 16 frames; asking for 480 must be refused without
        // indexing past the buffer, and without consuming the ring.
        let mut proc = ChannelProcessor::new(&state, Some(rx), 16).expect("proc");
        tx.push_interleaved(&vec![0.5_f32; 2 * 16]);
        let _ = proc.pull_input(480);
        assert!(
            proc.contribution(16).iter().all(|s| *s == 0.0),
            "an oversized pull must not write into the scratch buffer"
        );
        // The 16 frames are still in the ring, so a valid pull picks them up.
        let _ = proc.pull_input(16);
        proc.process(&state, 16, false);
        assert!(proc.contribution(16)[2 * 15].abs() > 0.4);
        let mut monitor_out = vec![0.0_f32; 2 * 16];
        let mut stream_out = vec![0.0_f32; 2 * 16];
        assert!(proc.mix_into(&state, 16, &mut monitor_out, &mut stream_out));
        // Asking mix_into for more frames than the scratch holds is refused too.
        assert!(!proc.mix_into(&state, 480, &mut monitor_out, &mut stream_out));
    }

    #[test]
    fn stream_block_queue_holds_eight_blocks() {
        assert_eq!(STREAM_BLOCK_QUEUE_DEPTH, 8);
        let queue = StreamBlockQueue::new();
        let (producer, consumer) = queue.split();
        assert_eq!(consumer.capacity_frames(), 8 * super::STREAM_BLOCK_FRAMES);
    }

    #[test]
    fn stream_block_queue_round_trips_fixed_blocks() {
        let queue = StreamBlockQueue::new();
        let (producer, consumer) = queue.split();
        let block = vec![0.25_f32; super::STREAM_BLOCK_FRAMES * STEREO_CHANNELS];
        assert!(producer.push_interleaved(&block) == super::STREAM_BLOCK_FRAMES);
        let mut out = vec![0.0_f32; block.len()];
        assert_eq!(
            consumer.pop_interleaved(&mut out),
            super::STREAM_BLOCK_FRAMES
        );
        assert_eq!(out, block);

        // Overflow beyond the queue depth drops blocks rather than blocking.
        let mut accepted = 0_usize;
        for _ in 0..STREAM_BLOCK_QUEUE_DEPTH + 2 {
            if producer.push_interleaved(&block) == super::STREAM_BLOCK_FRAMES {
                accepted += 1;
            }
        }
        assert_eq!(accepted, STREAM_BLOCK_QUEUE_DEPTH);
    }
}
