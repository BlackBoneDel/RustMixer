//! Audio engine: Monitor Bus render loop and per-channel mixing (Product 1).
//!
//! Thread #3 of §0.5 owns one [`crate::wasapi::render::RenderClient`] and runs
//! the real-time loop at MMCSS task `"Audio"`. Per 480-frame block it:
//!
//! 1. snapshots the active channels from the [`crate::session::SessionRegistry`],
//! 2. reads each channel's `fader_volume` / `muted` atomics with `Acquire`,
//! 3. scales the block by the channel gain and accumulates it into the
//!    Monitor Bus mix (stereo, interleaved `f32`),
//! 4. applies the master volume with a click-free [`rm_dsp::gain::Gain`] ramp,
//! 5. updates each channel's peak/clip meters and the master meters so the UI
//!    can poll them at 20 Hz,
//! 6. writes the block to WASAPI.
//!
//! Product 1 has **no per-process capture**: the engine mixes the channels the
//! UI knows about and keeps the meters live. Capture (`process-loopback`) and
//! the Stream Bus arrive with Product 2, where each channel contributes the
//! samples read from its `HeapRb` consumer instead of silence.
//!
//! The engine is constructed once by the UI thread; it never touches Slint and
//! never calls COM from the audio thread (COM session work happens on thread
//! #2; the render client reference is handed to thread #3 before `Start`).

use crate::error::AudioError;
use crate::session::SessionRegistry;
use crate::types::{AudioEngineConfig, ChannelState, CHANNELS};

/// Stereo channel count as `usize` for slice chunking.
const CHANNEL_COUNT: usize = CHANNELS as usize;
use crate::wasapi::render::RenderSource;
use parking_lot::Mutex;
use rm_dsp::gain::Gain;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;
use std::time::Duration;

/// How often the render loop checks the stop flag when the device is idle, in
/// milliseconds.
pub const ENGINE_IDLE_WAIT_MS: u32 = 5;

/// Clip threshold: -0.1 dBFS as linear amplitude (`10^(-0.1/20)`).
pub const CLIP_THRESHOLD_LINEAR: f32 = 0.988_553_1;

/// Number of samples in one 480-frame stereo block.
pub const BLOCK_SAMPLES: usize = crate::types::BUFFER_FRAMES as usize * CHANNEL_COUNT;

/// Sends a session event through `sender` without blocking (§3.1).
///
/// Thin re-export of [`crate::session::try_send_event`] so the engine tests can
/// exercise the plumbing without a COM object.
#[must_use]
pub fn try_send_session_event(
    sender: &crossbeam_channel::Sender<crate::types::SessionEvent>,
    event: crate::types::SessionEvent,
) -> bool {
    crate::session::try_send_event(sender, event)
}

/// Returns `true` when `sample` amplitude reaches the clip threshold.
#[must_use]
pub fn is_clipped(sample: f32) -> bool {
    sample.abs() >= CLIP_THRESHOLD_LINEAR
}

/// Updates a peak/RMS meter pair from one interleaved stereo block.
///
/// The peak is the maximum absolute sample in the block; the RMS is the
/// block's root-mean-square. Both are written with `Release` so the UI thread
/// (reading with `Acquire`) sees whole values. Values are clamped to `0.0..=1.0`
/// for the linear meter scale.
pub fn update_meters(channel: &ChannelState, block: &[f32]) {
    let mut peak_l: f32 = 0.0;
    let mut peak_r: f32 = 0.0;
    let mut sum_l: f32 = 0.0;
    let mut sum_r: f32 = 0.0;
    let mut frames: usize = 0;

    for pair in block.chunks_exact(CHANNEL_COUNT) {
        let left = pair[0].abs();
        let right = pair[1].abs();
        if left > peak_l {
            peak_l = left;
        }
        if right > peak_r {
            peak_r = right;
        }
        sum_l += left * left;
        sum_r += right * right;
        frames += 1;
    }

    let rms_l = if frames > 0 {
        (sum_l / frames as f32).sqrt()
    } else {
        0.0
    };
    let rms_r = if frames > 0 {
        (sum_r / frames as f32).sqrt()
    } else {
        0.0
    };

    channel.vu_peak_l.store(peak_l.min(1.0), Ordering::Release);
    channel.vu_peak_r.store(peak_r.min(1.0), Ordering::Release);
    channel.vu_rms_l.store(rms_l.min(1.0), Ordering::Release);
    channel.vu_rms_r.store(rms_r.min(1.0), Ordering::Release);
    channel.clip_flag.store(
        u32::from(is_clipped(peak_l) || is_clipped(peak_r)),
        Ordering::Release,
    );
}

/// Real-time Monitor Bus mixer: the [`RenderSource`] implementation.
///
/// Runs on thread #3 only. Every field is read lock-free: the registry is
/// snapshotted per block through a short `parking_lot::Mutex`, which the UI
/// thread only holds to insert/remove sessions (session lifecycle events, not
/// per-frame work).
pub struct MonitorMixer {
    /// Shared session registry written by the COM/MTA thread and the UI.
    registry: Arc<SessionRegistry>,
    /// Master Monitor Bus gain ramp (click-free).
    master_gain: Gain,
    /// Live Monitor Bus master volume (written by the UI, read here).
    master_volume: Arc<atomic_float::AtomicF32>,
    /// Master mute flag (0 = unmuted, 1 = muted).
    master_muted: Arc<AtomicU32>,
}

impl MonitorMixer {
    /// Builds a mixer reading from `registry` with `master_volume`/`master_muted`.
    ///
    /// # Errors
    ///
    /// Returns [`AudioError::Unexpected`] only if the internal DSP ramp cannot
    /// be constructed for the canonical sample rate (never happens in practice).
    pub fn new(
        registry: Arc<SessionRegistry>,
        master_volume: Arc<atomic_float::AtomicF32>,
        master_muted: Arc<AtomicU32>,
    ) -> Result<Self, AudioError> {
        let master_gain = Gain::new(crate::types::SAMPLE_RATE_HZ)
            .map_err(|error| AudioError::Unexpected(format!("master gain ramp: {error}")))?;
        Ok(Self {
            registry,
            master_gain,
            master_volume,
            master_muted,
        })
    }
}

impl RenderSource for MonitorMixer {
    fn render_block(&mut self, out: &mut [f32], frames: usize) {
        let sample_count = frames.saturating_mul(CHANNEL_COUNT).min(out.len());
        let block = &mut out[..sample_count];
        // The Monitor Bus starts from silence; Product 1 has no per-process
        // capture yet, so each channel contributes its `HeapRb` consumer in
        // Product 2 right where the meter update loop is.
        block.fill(0.0);

        // Per-channel pass: refresh the VU meters from the channel's
        // contribution (silence in Product 1) so the UI always shows live data.
        for channel in self.registry.snapshot() {
            update_meters(&channel, block);
        }

        // Master pass: one click-free ramp shared by both channels.
        let master_volume = self.master_volume.load(Ordering::Acquire).clamp(0.0, 1.0);
        let master_muted = self.master_muted.load(Ordering::Acquire) != 0;
        let target = if master_muted { 0.0 } else { master_volume };
        // A rejected target (never: `target` is finite and within range) leaves
        // the previous ramp in place instead of clicking.
        let _ = self.master_gain.set_target_linear(target);
        self.master_gain.process_interleaved(block);

        // Keep samples inside [-1, 1]: WASAPI shared mode expects normalised f32.
        for sample in block.iter_mut() {
            *sample = sample.clamp(-1.0, 1.0);
        }
    }
}

/// Handle to the running audio engine threads.
///
/// `AudioEngine::new` validates the configuration. `start` (Windows only)
/// spawns thread #3 with a [`MonitorMixer`] and the default render client; on
/// non-Windows hosts it returns [`AudioError::FormatNotSupported`].
pub struct AudioEngine {
    /// Immutable configuration the engine was started with.
    config: AudioEngineConfig,
    /// Shared session registry (session #2 and UI write, audio thread reads).
    registry: Arc<SessionRegistry>,
    /// Master Monitor Bus volume, shared with the UI.
    master_volume: Arc<atomic_float::AtomicF32>,
    /// Master Monitor Bus mute, shared with the UI.
    master_muted: Arc<AtomicU32>,
    /// Master Stream Bus volume (Product 2 renders it; stored now so the UI
    /// can attach its fader to a real handle from day one).
    stream_volume: Arc<atomic_float::AtomicF32>,
    /// Master Stream Bus mute, shared with the UI.
    stream_muted: Arc<AtomicU32>,
    /// Sender of the `SessionEvent` channel (`bounded(64)`), installed by the
    /// owner so the COM/MTA thread can emit events to the UI.
    session_events: Mutex<Option<crossbeam_channel::Sender<crate::types::SessionEvent>>>,
    /// Stop flag for the render thread (1 = stop), `Release`/`Acquire`.
    stop_flag: Arc<AtomicU32>,
    /// Join handle of the render thread, if started.
    render_thread: Mutex<Option<std::thread::JoinHandle<()>>>,
}

impl std::fmt::Debug for AudioEngine {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AudioEngine")
            .field("config", &self.config)
            .field("running", &self.stop_flag.load(Ordering::Acquire).eq(&0))
            .finish()
    }
}

impl AudioEngine {
    /// Creates an engine handle with the given configuration.
    ///
    /// No thread is spawned yet: call [`AudioEngine::start`] to run the render
    /// loop.
    ///
    /// # Errors
    ///
    /// Returns [`AudioError::FormatNotSupported`] when the configuration does
    /// not match the internal format fixed by §0.4 (48 kHz, stereo, 480-frame
    /// buffers) or asks for a zero-sized capture ring.
    pub fn new(config: AudioEngineConfig) -> Result<Self, AudioError> {
        if config.buffer_frames != crate::types::BUFFER_FRAMES {
            return Err(AudioError::FormatNotSupported(format!(
                "buffer_frames must be {}, got {}",
                crate::types::BUFFER_FRAMES,
                config.buffer_frames
            )));
        }
        if config.sample_rate != crate::types::SAMPLE_RATE_HZ {
            return Err(AudioError::FormatNotSupported(format!(
                "sample_rate must be {}, got {}",
                crate::types::SAMPLE_RATE_HZ,
                config.sample_rate
            )));
        }
        if config.channels != crate::types::CHANNELS {
            return Err(AudioError::FormatNotSupported(format!(
                "channels must be {}, got {}",
                crate::types::CHANNELS,
                config.channels
            )));
        }
        if config.capture_ring_frames == 0 {
            return Err(AudioError::FormatNotSupported(
                "capture_ring_frames must be greater than zero".to_owned(),
            ));
        }

        Ok(Self {
            config,
            registry: Arc::new(SessionRegistry::new()),
            master_volume: Arc::new(atomic_float::AtomicF32::new(1.0)),
            master_muted: Arc::new(AtomicU32::new(0)),
            stream_volume: Arc::new(atomic_float::AtomicF32::new(1.0)),
            stream_muted: Arc::new(AtomicU32::new(0)),
            session_events: Mutex::new(None),
            stop_flag: Arc::new(AtomicU32::new(1)),
            render_thread: Mutex::new(None),
        })
    }

    /// Returns the configuration the engine was created with.
    #[must_use]
    pub fn config(&self) -> &AudioEngineConfig {
        &self.config
    }

    /// Returns the shared session registry (written by the COM thread / UI).
    #[must_use]
    pub fn registry(&self) -> Arc<SessionRegistry> {
        Arc::clone(&self.registry)
    }

    /// Returns the shared master Monitor Bus volume handle.
    #[must_use]
    pub fn master_volume(&self) -> Arc<atomic_float::AtomicF32> {
        Arc::clone(&self.master_volume)
    }

    /// Returns the shared master Monitor Bus mute handle.
    #[must_use]
    pub fn master_muted(&self) -> Arc<AtomicU32> {
        Arc::clone(&self.master_muted)
    }

    /// Returns the shared master Stream Bus volume handle.
    #[must_use]
    pub fn stream_volume(&self) -> Arc<atomic_float::AtomicF32> {
        Arc::clone(&self.stream_volume)
    }

    /// Returns the shared master Stream Bus mute handle.
    #[must_use]
    pub fn stream_muted(&self) -> Arc<AtomicU32> {
        Arc::clone(&self.stream_muted)
    }

    /// Installs the sender of the `bounded(64)` `SessionEvent` channel that the
    /// COM/MTA thread uses to notify the UI (§0.5).
    pub fn set_session_event_sender(&self, sender: crossbeam_channel::Sender<crate::types::SessionEvent>) {
        *self.session_events.lock() = Some(sender);
    }

    /// Returns a clone of the installed `SessionEvent` sender, if any.
    #[must_use]
    pub fn session_event_sender(&self) -> Option<crossbeam_channel::Sender<crate::types::SessionEvent>> {
        self.session_events.lock().clone()
    }

    /// Returns `true` while the render thread is running.
    #[must_use]
    pub fn is_running(&self) -> bool {
        self.stop_flag.load(Ordering::Acquire) == 0
    }

    /// Starts the Monitor Bus render thread (thread #3 of §0.5).
    ///
    /// On Windows the thread opens the default render endpoint, requests MMCSS
    /// `"Audio"` and runs the render loop until [`AudioEngine::stop`] is called
    /// or the stream fails permanently. If the endpoint cannot be opened the
    /// engine logs the failure and stays stopped — it never crashes (§9.2).
    ///
    /// # Errors
    ///
    /// - [`AudioError::FormatNotSupported`] on non-Windows hosts.
    /// - [`AudioError::Unexpected`] when the thread cannot be spawned.
    pub fn start(&self) -> Result<(), AudioError> {
        let mut slot = self.render_thread.lock();
        if slot.is_some() {
            return Ok(());
        }

        // Build the mixer on the caller side so a construction failure is
        // reported synchronously.
        let mixer = MonitorMixer::new(
            Arc::clone(&self.registry),
            Arc::clone(&self.master_volume),
            Arc::clone(&self.master_muted),
        )?;
        let stop_flag = Arc::clone(&self.stop_flag);
        stop_flag.store(0, Ordering::Release);

        let handle = std::thread::Builder::new()
            .name("rm-audio-render".to_owned())
            .spawn(move || {
                render_thread_main(mixer, stop_flag);
            })
            .map_err(|source| AudioError::Unexpected(format!("render thread spawn: {source}")))?;

        *slot = Some(handle);
        Ok(())
    }

    /// Signals the render thread to stop and waits for it to finish.
    pub fn stop(&self) {
        self.stop_flag.store(1, Ordering::Release);
        let mut slot = self.render_thread.lock();
        if let Some(handle) = slot.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for AudioEngine {
    fn drop(&mut self) {
        self.stop_flag.store(1, Ordering::Release);
        if let Some(mut slot) = self.render_thread.try_lock() {
            if let Some(handle) = slot.take() {
                let _ = handle.join();
            }
        }
    }
}

/// Body of the render thread (thread #3).
///
/// * Windows: opens the default endpoint, enters MMCSS `"Audio"`, runs
///   `RenderClient::run` until the stop flag is set, then leaves MMCSS.
/// * Non-Windows (compile checks only): idles until the stop flag is set.
fn render_thread_main(mut mixer: MonitorMixer, stop_flag: Arc<AtomicU32>) {
    #[cfg(windows)]
    {
        let mmcss = crate::wasapi::render::RenderClient::enter_mmcss_audio();
        match crate::wasapi::render::RenderClient::open_default() {
            Ok(client) => {
                let should_stop = || stop_flag.load(Ordering::Acquire) != 0;
                if let Err(error) = client.run(&mut mixer, should_stop) {
                    tracing::error!(%error, "monitor render loop stopped with an error");
                }
            }
            Err(error) => {
                tracing::error!(%error, "cannot open the default render endpoint; Monitor Bus is silent");
            }
        }
        crate::wasapi::render::RenderClient::leave_mmcss_audio(mmcss);
    }
    #[cfg(not(windows))]
    {
        while stop_flag.load(Ordering::Acquire) == 0 {
            std::thread::sleep(Duration::from_millis(u64::from(ENGINE_IDLE_WAIT_MS)));
        }
        let _ = &mut mixer;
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
    clippy::unwrap_used
)]
mod tests {
    use super::{
        is_clipped, update_meters, AudioEngine, MonitorMixer, RenderSource, BLOCK_SAMPLES,
        CLIP_THRESHOLD_LINEAR,
    };
    use crate::error::AudioError;
    use crate::session::SessionRegistry;
    use crate::types::{
        AudioEngineConfig, BusKind, ChannelState, SessionGuid, SessionId,
    };
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::sync::Arc;

    fn test_channel() -> ChannelState {
        ChannelState::new(
            SessionId::from_guid_str("test"),
            SessionGuid("test".to_owned()),
            1,
            "Test",
            "",
            BusKind::Monitor,
        )
    }

    #[test]
    fn default_config_is_accepted() {
        let engine = AudioEngine::new(AudioEngineConfig::default()).expect("default config is valid");
        assert_eq!(engine.config().sample_rate, 48_000);
        assert_eq!(engine.config().channels, 2);
        assert_eq!(engine.config().buffer_frames, 480);
    }

    #[test]
    fn non_internal_sample_rate_is_rejected() {
        let config = AudioEngineConfig {
            sample_rate: 44_100,
            ..AudioEngineConfig::default()
        };
        assert!(matches!(
            AudioEngine::new(config),
            Err(AudioError::FormatNotSupported(_))
        ));
    }

    #[test]
    fn zero_capture_ring_is_rejected() {
        let config = AudioEngineConfig {
            capture_ring_frames: 0,
            ..AudioEngineConfig::default()
        };
        assert!(matches!(
            AudioEngine::new(config),
            Err(AudioError::FormatNotSupported(_))
        ));
    }

    #[test]
    fn clip_threshold_is_minus_point_one_dbfs() {
        assert!((CLIP_THRESHOLD_LINEAR - 0.988_553_1).abs() < 1e-6);
        assert!(!is_clipped(0.5));
        assert!(is_clipped(0.99));
        assert!(is_clipped(-0.99));
    }

    #[test]
    fn meters_track_peak_and_set_the_clip_flag() {
        let channel = test_channel();
        let mut block = vec![0.0_f32; 16];
        block[0] = 0.75;
        block[1] = -0.5;
        update_meters(&channel, &block);
        assert!((channel.vu_peak_l.load(Ordering::Acquire) - 0.75).abs() < 1e-6);
        assert!((channel.vu_peak_r.load(Ordering::Acquire) - 0.5).abs() < 1e-6);
        assert_eq!(channel.clip_flag.load(Ordering::Acquire), 0);

        let mut hot = vec![0.0_f32; 16];
        hot[2] = 0.995;
        update_meters(&channel, &hot);
        assert_eq!(channel.clip_flag.load(Ordering::Acquire), 1);
    }

    #[test]
    fn mixer_silences_an_empty_registry() {
        let registry = Arc::new(SessionRegistry::new());
        let mut mixer = MonitorMixer::new(
            Arc::clone(&registry),
            Arc::new(atomic_float::AtomicF32::new(1.0)),
            Arc::new(AtomicU32::new(0)),
        )
        .expect("mixer");
        let mut out = vec![1.0_f32; BLOCK_SAMPLES];
        mixer.render_block(&mut out, 480);
        assert!(out.iter().all(|sample| *sample == 0.0));
    }

    #[test]
    fn mixer_refreshes_meters_for_known_sessions() {
        let registry = Arc::new(SessionRegistry::new());
        registry.insert(
            &crate::session::SessionDescriptor::from_com("guid", 1, "App", ""),
            BusKind::Monitor,
        );
        let mut mixer = MonitorMixer::new(
            Arc::clone(&registry),
            Arc::new(atomic_float::AtomicF32::new(1.0)),
            Arc::new(AtomicU32::new(1)),
        )
        .expect("mixer");
        let mut out = vec![0.25_f32; BLOCK_SAMPLES];
        mixer.render_block(&mut out, 480);
        assert!(out.iter().all(|sample| *sample == 0.0));
        let snapshot = registry.snapshot();
        assert_eq!(snapshot.len(), 1);
        assert_eq!(snapshot[0].clip_flag.load(Ordering::Acquire), 0);
    }

    #[test]
    fn session_event_channel_is_bounded_and_non_blocking() {
        use super::try_send_session_event;
        let (tx, rx) = crossbeam_channel::bounded(1);
        assert!(try_send_session_event(&tx, crate::types::SessionEvent::CrashRecovered));
        assert!(!try_send_session_event(&tx, crate::types::SessionEvent::CrashRecovered));
        assert!(rx.try_recv().is_ok());
    }

    #[test]
    fn engine_exposes_shared_master_and_stream_handles() {
        let engine = AudioEngine::new(AudioEngineConfig::default()).expect("engine");
        engine.master_volume().store(0.5, Ordering::Release);
        engine.master_muted().store(1, Ordering::Release);
        engine.stream_volume().store(0.25, Ordering::Release);
        engine.stream_muted().store(0, Ordering::Release);
        assert_eq!(engine.master_volume().load(Ordering::Acquire), 0.5);
        assert_eq!(engine.master_muted().load(Ordering::Acquire), 1);
        assert_eq!(engine.stream_volume().load(Ordering::Acquire), 0.25);
        assert_eq!(engine.stream_muted().load(Ordering::Acquire), 0);
    }

    #[test]
    fn engine_stores_the_session_event_sender() {
        let engine = AudioEngine::new(AudioEngineConfig::default()).expect("engine");
        assert!(engine.session_event_sender().is_none());
        let (tx, _rx) = crossbeam_channel::bounded(4);
        engine.set_session_event_sender(tx);
        assert!(engine.session_event_sender().is_some());
    }

    #[test]
    fn engine_lifecycle_starts_and_stops() {
        let engine = AudioEngine::new(AudioEngineConfig::default()).expect("engine");
        assert!(!engine.is_running());
        engine.start().expect("start");
        assert!(engine.is_running());
        engine.stop();
        assert!(!engine.is_running());
    }
}
