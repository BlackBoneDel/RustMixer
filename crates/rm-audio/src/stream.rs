//! Stream Bus render loop (thread #4 of §0.5).
//!
//! The mixer (thread #3) pushes one finished 480-frame Stream Bus block per
//! Monitor block into a [`crate::mixer::StreamBlockQueue`]. This module owns
//! the consumer half and renders those blocks to the Stream endpoint — the
//! `"RustMixer Stream"` virtual device by default, or `stream_device_id` when
//! the profile names one — at MMCSS task `"Audio"`.
//!
//! Fault policy (§4.5): a Stream Bus failure is never fatal. The loop retries
//! the render client through [`crate::wasapi::render::RenderClient`]'s own
//! three-attempt policy; when the device cannot be opened at all the thread
//! records the error and exits, and the Monitor Bus keeps working.
//!
//! ── Drift correction (§0.5 thread #4, §1 `rubato`) ─────────────────────────
//! When the Monitor Bus and the Stream Bus render to different endpoints their
//! hardware clocks drift apart. [`crate::drift::DriftResampler`] (a `rubato`
//! `SincFixedOut` with a small proportional ratio controller) then resamples
//! the queued blocks so the Stream device always receives exactly the frames it
//! asks for while the queue stays at its target fill level. With both buses on
//! the same endpoint the resampler stays dormant and blocks pass straight
//! through.

use crate::error::AudioError;
use crate::mixer::{CaptureConsumer, STEREO_CHANNELS};
use crate::wasapi::render::RenderSource;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;

/// Idle wait used when the Stream Bus consumer has no data ready, in ms.
pub const STREAM_IDLE_WAIT_MS: u64 = 5;

/// [`RenderSource`] adapter over the Stream Bus block queue.
///
/// Pops complete blocks pushed by the mixer; when the Stream Bus thread runs
/// ahead of the mixer the missing frames are rendered as silence so the
/// virtual device never plays stale audio.
pub struct StreamRenderSource {
    /// Consumer half of the Stream Bus block queue.
    consumer: CaptureConsumer,
    /// Scratch buffer holding the popped interleaved samples.
    scratch: Vec<f32>,
    /// Number of blocks that were completely empty (for diagnostics/tests).
    empty_polls: u64,
    /// Drift-correcting resampler; `None` while both buses share an endpoint
    /// (plain pass-through) or when resampler construction failed at startup.
    drift: Option<crate::drift::DriftResampler>,
}

impl StreamRenderSource {
    /// Creates the adapter reading from `consumer`.
    #[must_use]
    pub fn new(consumer: CaptureConsumer) -> Self {
        Self {
            consumer,
            scratch: Vec::new(),
            empty_polls: 0,
            drift: None,
        }
    }

    /// Creates the adapter with a drift-correcting resampler (§0.5 thread #4).
    ///
    /// Falls back to the plain pass-through adapter when the resampler cannot
    /// be built, logging the cause: drift correction is an enhancement and must
    /// never keep the Stream Bus silent (§4.5).
    #[must_use]
    pub fn with_drift(consumer: CaptureConsumer) -> Self {
        let mut source = Self::new(consumer);
        match crate::drift::DriftResampler::new(crate::mixer::STREAM_BLOCK_FRAMES) {
            Ok(resampler) => {
                source.drift = Some(resampler);
            }
            Err(error) => {
                tracing::warn!(%error, "drift resampler unavailable; Stream Bus runs un-resampled");
            }
        }
        source
    }

    /// Returns `true` while the drift resampler is active.
    #[must_use]
    pub fn is_drift_corrected(&self) -> bool {
        self.drift.is_some()
    }

    /// Returns the drift ratio currently applied, or `1.0` when inactive.
    #[must_use]
    pub fn drift_ratio(&self) -> f64 {
        self.drift
            .as_ref()
            .map_or(1.0, crate::drift::DriftResampler::current_ratio)
    }

    /// Returns the number of render calls that found no queued frames.
    #[must_use]
    pub fn empty_polls(&self) -> u64 {
        self.empty_polls
    }

    /// Returns the number of frames currently queued.
    #[must_use]
    pub fn queued_frames(&self) -> usize {
        self.consumer.available_frames()
    }
}

impl RenderSource for StreamRenderSource {
    fn render_block(&mut self, out: &mut [f32], frames: usize) {
        let raw_samples = frames.saturating_mul(STEREO_CHANNELS).min(out.len());
        // Always work in whole stereo frames; an odd trailing sample is ignored.
        let sample_count = (raw_samples / STEREO_CHANNELS) * STEREO_CHANNELS;
        if sample_count == 0 {
            return;
        }

        if self.drift.is_some() {
            // Drift-corrected path: the resampler decides how many queued
            // frames to consume and always emits exactly `frames` frames.
            let wanted_frames = sample_count / STEREO_CHANNELS;
            let mut scratch = std::mem::take(&mut self.scratch);
            let consumer = &self.consumer;
            let mut pulled_frames = 0usize;
            if let Some(drift) = self.drift.as_mut() {
                drift.render_into(
                    out,
                    wanted_frames,
                    || consumer.available_frames(),
                    |left, right| {
                        let pull_frames = left.len().min(right.len());
                        let pull_samples = pull_frames.saturating_mul(STEREO_CHANNELS);
                        if pull_samples == 0 {
                            return;
                        }
                        if scratch.len() < pull_samples {
                            scratch.resize(pull_samples, 0.0);
                        }
                        let popped = consumer.pop_interleaved(&mut scratch[..pull_samples]);
                        pulled_frames = pulled_frames.saturating_add(popped);
                        for index in 0..pull_frames {
                            left[index] = scratch[index * STEREO_CHANNELS];
                            right[index] = scratch[index * STEREO_CHANNELS + 1];
                        }
                    },
                );
            }
            if pulled_frames == 0 {
                self.empty_polls = self.empty_polls.saturating_add(1);
            }
            self.scratch = scratch;
            return;
        }

        if self.scratch.len() < sample_count {
            self.scratch.resize(sample_count, 0.0);
        }
        let block = &mut self.scratch[..sample_count];
        let popped = self.consumer.pop_interleaved(block);
        if popped == 0 {
            self.empty_polls = self.empty_polls.saturating_add(1);
        }
        out[..sample_count].copy_from_slice(block);
    }
}

/// Handle to the Stream Bus render thread (thread #4).
pub struct StreamBusThread {
    /// Stop flag: 0 = run, 1 = stop. `Release`/`Acquire`.
    stop: Arc<AtomicU32>,
    /// Join handle of the thread.
    handle: Option<std::thread::JoinHandle<()>>,
    /// Shared record of the last failure (for diagnostics).
    last_error: Arc<parking_lot::Mutex<Option<String>>>,
    /// Whether the thread was started with the drift-correcting resampler
    /// (recorded before the loop starts, read by diagnostics/tests).
    drift_corrected: Arc<AtomicU32>,
}

impl std::fmt::Debug for StreamBusThread {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StreamBusThread")
            .field("running", &self.is_running())
            .field("last_error", &self.last_error.lock())
            .finish()
    }
}

impl StreamBusThread {
    /// Spawns the Stream Bus render thread.
    ///
    /// `device_id = None` uses the default render endpoint (Product 2 profile
    /// default is the `"RustMixer Stream"` virtual device, so callers pass its
    /// id when known). `drift` enables the `rubato` drift-correcting resampler
    /// ([`crate::drift::stream_needs_drift_correction`]): it must be `true` only
    /// when the Monitor Bus and the Stream Bus render to different endpoints.
    ///
    /// # Errors
    ///
    /// Returns [`AudioError::Unexpected`] when the thread cannot be spawned.
    pub fn spawn(
        device_id: Option<String>,
        consumer: CaptureConsumer,
        drift: bool,
    ) -> Result<Self, AudioError> {
        let stop = Arc::new(AtomicU32::new(0));
        let stop_for_thread = Arc::clone(&stop);
        let last_error = Arc::new(parking_lot::Mutex::new(None));
        let error_for_thread = Arc::clone(&last_error);
        let drift_corrected = Arc::new(AtomicU32::new(0));
        let drift_flag = Arc::clone(&drift_corrected);

        let handle = std::thread::Builder::new()
            .name("rm-stream-render".to_owned())
            .spawn(move || {
                stream_thread_main(
                    device_id,
                    consumer,
                    drift,
                    stop_for_thread,
                    error_for_thread,
                    drift_flag,
                )
            })
            .map_err(|source| AudioError::Unexpected(format!("stream thread spawn: {source}")))?;

        Ok(Self {
            stop,
            handle: Some(handle),
            last_error,
            drift_corrected,
        })
    }

    /// Returns `true` while the Stream Bus thread is running.
    #[must_use]
    pub fn is_running(&self) -> bool {
        self.stop.load(Ordering::Acquire) == 0
    }

    /// Returns the last failure message recorded by the thread, if any.
    #[must_use]
    pub fn last_error(&self) -> Option<String> {
        self.last_error.lock().clone()
    }

    /// Returns `true` when the thread started with the drift-correcting
    /// resampler active (Monitor and Stream render to different endpoints).
    #[must_use]
    pub fn is_drift_corrected(&self) -> bool {
        self.drift_corrected.load(Ordering::Acquire) != 0
    }

    /// Signals the thread to stop and waits for it to finish.
    pub fn stop(mut self) {
        self.shutdown();
    }

    /// Shared shutdown used by `stop` and `Drop`.
    fn shutdown(&mut self) {
        self.stop.store(1, Ordering::Release);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for StreamBusThread {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// Body of the Stream Bus render thread.
fn stream_thread_main(
    device_id: Option<String>,
    consumer: CaptureConsumer,
    drift: bool,
    stop: Arc<AtomicU32>,
    last_error: Arc<parking_lot::Mutex<Option<String>>>,
    drift_flag: Arc<AtomicU32>,
) {
    let mut source = if drift {
        StreamRenderSource::with_drift(consumer)
    } else {
        StreamRenderSource::new(consumer)
    };
    if source.is_drift_corrected() {
        drift_flag.store(1, Ordering::Release);
    }
    #[cfg(windows)]
    {
        let mmcss = crate::wasapi::render::RenderClient::enter_mmcss_audio();
        let client = match &device_id {
            Some(id) => crate::wasapi::render::RenderClient::open_device_by_id(id),
            None => crate::wasapi::render::RenderClient::open_default(),
        };
        match client {
            Ok(client) => {
                let should_stop = || stop.load(Ordering::Acquire) != 0;
                if let Err(error) = client.run(&mut source, should_stop) {
                    tracing::warn!(%error, "stream render loop stopped with an error");
                    *last_error.lock() = Some(error.to_string());
                }
            }
            Err(error) => {
                tracing::warn!(%error, "cannot open the Stream Bus endpoint; Stream Bus is silent");
                *last_error.lock() = Some(error.to_string());
                // Drain the queue so the mixer is never blocked by a full ring.
                let mut out = vec![0.0_f32; 2 * crate::mixer::STEREO_CHANNELS];
                while stop.load(Ordering::Acquire) == 0 {
                    source.render_block(&mut out, 1);
                    std::thread::sleep(std::time::Duration::from_millis(STREAM_IDLE_WAIT_MS));
                }
            }
        }
        crate::wasapi::render::RenderClient::leave_mmcss_audio(mmcss);
    }
    #[cfg(not(windows))]
    {
        let _ = &device_id;
        // Compile-only host: keep consuming the queue until stopped so any
        // test harness sees the same bounding behaviour.
        let mut out = vec![0.0_f32; 2 * crate::types::CHANNELS as usize];
        while stop.load(Ordering::Acquire) == 0 {
            source.render_block(&mut out, 1);
            std::thread::sleep(std::time::Duration::from_millis(STREAM_IDLE_WAIT_MS));
        }
        let _ = &last_error;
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
    use super::{StreamBusThread, StreamRenderSource};
    use crate::mixer::{StreamBlockQueue, STREAM_BLOCK_FRAMES};
    use crate::wasapi::render::RenderSource;

    #[test]
    fn idle_wait_stays_short_for_low_stream_latency() {
        assert_eq!(super::STREAM_IDLE_WAIT_MS, 5);
    }

    #[test]
    fn stream_source_passes_blocks_through_and_zero_fills_when_empty() {
        let queue = StreamBlockQueue::new();
        let (producer, consumer) = queue.split();
        let mut source = StreamRenderSource::new(consumer);

        let block = vec![0.25_f32; STREAM_BLOCK_FRAMES * 2];
        assert!(producer.push_interleaved(&block) == STREAM_BLOCK_FRAMES);

        let mut out = vec![1.0_f32; STREAM_BLOCK_FRAMES * 2];
        source.render_block(&mut out, STREAM_BLOCK_FRAMES);
        assert!(out.iter().all(|sample| (*sample - 0.25).abs() < 1e-6));
        assert_eq!(source.empty_polls(), 0);

        // Nothing queued: the source renders silence and counts the empty poll.
        source.render_block(&mut out, STREAM_BLOCK_FRAMES);
        assert!(out.iter().all(|sample| *sample == 0.0));
        assert_eq!(source.empty_polls(), 1);
        assert_eq!(source.queued_frames(), 0);
    }

    #[test]
    fn stream_source_handles_partial_queue_at_the_end() {
        let queue = StreamBlockQueue::new();
        let (producer, consumer) = queue.split();
        let mut source = StreamRenderSource::new(consumer);

        let partial = vec![0.5_f32; 2 * 100];
        assert_eq!(producer.push_interleaved(&partial), 100);

        let mut out = vec![1.0_f32; STREAM_BLOCK_FRAMES * 2];
        source.render_block(&mut out, STREAM_BLOCK_FRAMES);
        // First 100 frames are the queued data; the rest is silence.
        assert!(out[..200].iter().all(|sample| (*sample - 0.5).abs() < 1e-6));
        assert!(out[200..].iter().all(|sample| *sample == 0.0));
        assert_eq!(source.empty_polls(), 0);
    }

    #[test]
    fn stream_thread_spawns_and_stops() {
        let queue = StreamBlockQueue::new();
        let (_producer, consumer) = queue.split();
        let thread = StreamBusThread::spawn(None, consumer, false).expect("stream thread");
        assert!(thread.is_running());
        thread.stop();
    }

    #[test]
    fn drift_source_reports_an_active_resampler_and_silence_when_empty() {
        let queue = StreamBlockQueue::new();
        let (_producer, consumer) = queue.split();
        let mut source = StreamRenderSource::with_drift(consumer);
        assert!(source.is_drift_corrected());
        assert!((source.drift_ratio() - 1.0).abs() < 1e-12);
        assert_eq!(source.empty_polls(), 0);

        let mut out = vec![1.0_f32; STREAM_BLOCK_FRAMES * 2];
        source.render_block(&mut out, STREAM_BLOCK_FRAMES);
        assert!(out.iter().all(|sample| sample.is_finite()));
        assert_eq!(source.empty_polls(), 1);

        // An empty queue drives the controller above unity (consume fewer
        // input frames per block).
        source.render_block(&mut out, STREAM_BLOCK_FRAMES);
        assert!(source.drift_ratio() > 1.0, "ratio {}", source.drift_ratio());
        assert!(source.empty_polls() >= 2);
    }

    #[test]
    fn drift_source_passes_audio_through_at_unity_without_drift() {
        let queue = StreamBlockQueue::new();
        let (producer, consumer) = queue.split();
        let mut source = StreamRenderSource::with_drift(consumer);

        // Fill the queue to its target level (half depth) with a constant DC
        // level so the resampled output can be checked for amplitude.
        let target_blocks = crate::drift::DRIFT_TARGET_FILL_FRAMES / STREAM_BLOCK_FRAMES;
        let block = vec![0.5_f32; STREAM_BLOCK_FRAMES * 2];
        for _ in 0..=target_blocks * 2 {
            let _ = producer.push_interleaved(&block);
        }

        let mut out = vec![0.0_f32; STREAM_BLOCK_FRAMES * 2];
        let mut peak = 0.0_f32;
        let mut finite = true;
        for _ in 0..6 {
            let _ = producer.push_interleaved(&block);
            source.render_block(&mut out, STREAM_BLOCK_FRAMES);
            finite &= out.iter().all(|sample| sample.is_finite());
            for sample in &out {
                peak = peak.max(sample.abs());
            }
        }
        assert!(finite, "resampled output must stay finite");
        assert!(peak > 0.35, "audio must pass through, peak {peak}");
        assert!(peak <= 0.6, "resampling must not amplify, peak {peak}");
    }

    #[test]
    fn pass_through_source_reports_unity_drift_ratio() {
        let queue = StreamBlockQueue::new();
        let (_producer, consumer) = queue.split();
        let source = StreamRenderSource::new(consumer);
        assert!(!source.is_drift_corrected());
        assert!((source.drift_ratio() - 1.0).abs() < 1e-12);
    }

    #[test]
    fn stream_thread_reports_the_drift_decision() {
        let queue = StreamBlockQueue::new();
        let (_producer, consumer) = queue.split();
        let thread = StreamBusThread::spawn(None, consumer, true).expect("stream thread");
        // The thread sets the flag before it starts rendering; poll briefly.
        for _ in 0..100 {
            if thread.is_drift_corrected() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        assert!(thread.is_drift_corrected());
        thread.stop();

        let queue = StreamBlockQueue::new();
        let (_producer, consumer) = queue.split();
        let plain = StreamBusThread::spawn(None, consumer, false).expect("stream thread");
        std::thread::sleep(std::time::Duration::from_millis(20));
        assert!(!plain.is_drift_corrected());
        plain.stop();
    }

    #[test]
    fn stream_thread_stops_on_drop() {
        let queue = StreamBlockQueue::new();
        let (_producer, consumer) = queue.split();
        let thread = StreamBusThread::spawn(Some("device-id".to_owned()), consumer, true)
            .expect("stream thread");
        drop(thread);
    }
}
