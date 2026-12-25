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
use crate::mixer::{CaptureHub, ChannelProcessor};
use crate::session::SessionRegistry;
use crate::types::{AudioEngineConfig, ChannelState, CHANNELS};

/// Stereo channel count as `usize` for slice chunking.
const CHANNEL_COUNT: usize = CHANNELS as usize;
use crate::wasapi::output::OutputControl;
use crate::wasapi::render::RenderSource;
use parking_lot::Mutex;
use rm_dsp::gain::Gain;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;

/// How often the render loop checks the stop flag when the device is idle, in
/// milliseconds.
// §6.2 exception: only the non-Windows render loop sleeps on this interval, so
// a Windows build never reads it.
#[allow(dead_code)]
pub const ENGINE_IDLE_WAIT_MS: u32 = 5;

/// Clip threshold: -0.1 dBFS as linear amplitude (`10^(-0.1/20)`).
pub const CLIP_THRESHOLD_LINEAR: f32 = 0.988_553_1;

/// Number of samples in one 480-frame stereo block.
pub const BLOCK_SAMPLES: usize = crate::types::BUFFER_FRAMES as usize * CHANNEL_COUNT;

/// Sends a session event through `sender` without blocking (§3.1).
///
/// Thin re-export of [`crate::session::try_send_event`] so the engine tests can
/// exercise the plumbing without a COM object.
///
/// §6.2 exception: the callers are this module's tests, which `cargo clippy`
/// does not analyse, so the function looks unused.
#[allow(dead_code)]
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

    for pair in block.as_chunks::<CHANNEL_COUNT>().0 {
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

/// Shared peak meters of both output buses, written by the render thread and
/// read by the UI with `Acquire` (§3.1).
///
/// Each value is the linear peak of the last render block after the master
/// gain ramp and before the final clamp, so the UI shows the real output
/// ceiling behaviour.
#[derive(Debug)]
pub struct MasterMeters {
    /// Monitor Bus left peak (linear 0.0..=1.0).
    pub monitor_peak_l: atomic_float::AtomicF32,
    /// Monitor Bus right peak.
    pub monitor_peak_r: atomic_float::AtomicF32,
    /// Stream Bus left peak.
    pub stream_peak_l: atomic_float::AtomicF32,
    /// Stream Bus right peak.
    pub stream_peak_r: atomic_float::AtomicF32,
    /// Monitor Bus clip flag (1 when a block reached -0.1 dBFS).
    pub monitor_clip: AtomicU32,
    /// Stream Bus clip flag.
    pub stream_clip: AtomicU32,
}

impl Default for MasterMeters {
    fn default() -> Self {
        Self {
            monitor_peak_l: atomic_float::AtomicF32::new(0.0),
            monitor_peak_r: atomic_float::AtomicF32::new(0.0),
            stream_peak_l: atomic_float::AtomicF32::new(0.0),
            stream_peak_r: atomic_float::AtomicF32::new(0.0),
            monitor_clip: AtomicU32::new(0),
            stream_clip: AtomicU32::new(0),
        }
    }
}

impl MasterMeters {
    /// Updates the Monitor Bus peaks and clip flag from a final block.
    pub fn update_monitor(&self, block: &[f32]) {
        let (left, right) = peak_pair(block);
        self.monitor_peak_l.store(left.min(1.0), Ordering::Release);
        self.monitor_peak_r.store(right.min(1.0), Ordering::Release);
        self.monitor_clip.store(
            u32::from(is_clipped(left) || is_clipped(right)),
            Ordering::Release,
        );
    }

    /// Updates the Stream Bus peaks and clip flag from a final block.
    pub fn update_stream(&self, block: &[f32]) {
        let (left, right) = peak_pair(block);
        self.stream_peak_l.store(left.min(1.0), Ordering::Release);
        self.stream_peak_r.store(right.min(1.0), Ordering::Release);
        self.stream_clip.store(
            u32::from(is_clipped(left) || is_clipped(right)),
            Ordering::Release,
        );
    }

    /// Returns the Monitor Bus peaks `(left, right)`.
    #[must_use]
    pub fn monitor_peaks(&self) -> (f32, f32) {
        (
            self.monitor_peak_l.load(Ordering::Acquire),
            self.monitor_peak_r.load(Ordering::Acquire),
        )
    }

    /// Returns the Stream Bus peaks `(left, right)`.
    #[must_use]
    pub fn stream_peaks(&self) -> (f32, f32) {
        (
            self.stream_peak_l.load(Ordering::Acquire),
            self.stream_peak_r.load(Ordering::Acquire),
        )
    }
}

/// Returns the `(left, right)` absolute peaks of an interleaved stereo block.
#[must_use]
fn peak_pair(block: &[f32]) -> (f32, f32) {
    let mut left = 0.0_f32;
    let mut right = 0.0_f32;
    for pair in block.as_chunks::<CHANNEL_COUNT>().0 {
        let l = pair[0].abs();
        let r = pair[1].abs();
        if l > left {
            left = l;
        }
        if r > right {
            right = r;
        }
    }
    (left, right)
}

/// Real-time Monitor Bus + Stream Bus mixer: the [`RenderSource`] implementation.
///
/// Runs on thread #3 only. Every field is read lock-free: the registry is
/// snapshotted per block through a short `parking_lot::Mutex`, which the UI
/// thread only holds to insert/remove sessions (session lifecycle events, not
/// per-frame work).
///
/// Product 2 adds per-channel processing ([`ChannelProcessor`]): each channel
/// reads its capture ring, runs its DSP chain and is summed into the Monitor
/// Bus and — when routed there and not OBS — the Stream Bus. The Stream Bus
/// block is pushed into a [`StreamBlockQueue`] for the Stream Bus render loop
/// (thread #4).
pub struct MonitorMixer {
    /// Shared session registry written by the COM/MTA thread and the UI.
    registry: Arc<SessionRegistry>,
    /// Per-channel processors keyed by session id, built on demand.
    processors: Vec<ChannelProcessor>,
    /// Per-channel capture rings shared with the capture threads.
    captures: Arc<CaptureHub>,
    /// Master Monitor Bus gain ramp (click-free).
    master_gain: Gain,
    /// Master Stream Bus gain ramp (click-free).
    stream_gain: Gain,
    /// Live Monitor Bus master volume (written by the UI, read here).
    master_volume: Arc<atomic_float::AtomicF32>,
    /// Master mute flag (0 = unmuted, 1 = muted).
    master_muted: Arc<AtomicU32>,
    /// Live Stream Bus master volume (written by the UI, read here).
    stream_volume: Arc<atomic_float::AtomicF32>,
    /// Stream Bus master mute flag (0 = unmuted, 1 = muted).
    stream_muted: Arc<AtomicU32>,
    /// Stream Bus mixdown scratch buffer (pre-allocated).
    stream_scratch: Vec<f32>,
    /// Producer half of the Stream Bus block queue (thread #4 consumes it).
    stream_producer: Option<crate::mixer::CaptureProducer>,
    /// Shared master meters written after the master gain ramps.
    meters: Arc<MasterMeters>,
    /// Per-channel DSP configurations written by the UI/config layer. The
    /// mixer rebuilds a channel's chain when its configuration changes.
    dsp_configs:
        Arc<Mutex<std::collections::HashMap<crate::types::SessionId, rm_dsp::types::DspConfig>>>,
    /// Product 3 soundboard player (render thread only; `None` until attached
    /// through [`MonitorMixer::with_soundboard`]).
    soundboard: Option<crate::soundboard::SoundboardPlayer>,
    /// Product 3 exclusive-mode handle shared with the UI/IPC threads
    /// (`None` until attached through [`MonitorMixer::with_exclusive_mode`]).
    exclusive: Option<Arc<crate::exclusive::ExclusiveMode>>,
    /// Product 3 plugin manager (feature `clap-plugins`): consulted when a
    /// processor is created or re-synced to attach its mailbox slot.
    #[cfg(feature = "clap-plugins")]
    plugins: Option<Arc<crate::plugins::PluginManager>>,
    /// Diagnostic WAV recorder (`diagnostics` feature): `Some` only when the
    /// engine was configured with `diagnostic_wav` and a path.
    diagnostics: Option<crate::diagnostics::DiagnosticRecorder>,
    /// Monitor Bus endpoint the render client must be opened on (empty = the
    /// system default). Read by the render loop before every open (§3.1).
    monitor_device: Arc<Mutex<String>>,
    /// Restart control of the render loop: bumped on `DefaultDeviceChanged`.
    output: Arc<OutputControl>,
}

impl MonitorMixer {
    /// Builds a mixer reading from `registry` with `master_volume`/`master_muted`.
    ///
    /// The Stream Bus handles default to unity/unmuted and no Stream Bus queue
    /// is attached; use [`MonitorMixer::with_stream_state`] to connect them.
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
        Self::with_stream_state(
            registry,
            master_volume,
            master_muted,
            Arc::new(atomic_float::AtomicF32::new(1.0)),
            Arc::new(AtomicU32::new(0)),
            Arc::new(CaptureHub::new()),
            None,
            Arc::new(Mutex::new(std::collections::HashMap::new())),
            Arc::new(MasterMeters::default()),
        )
    }

    /// Builds a mixer with explicit Stream Bus state, capture hub and Stream
    /// Bus queue producer.
    ///
    /// # Errors
    ///
    /// Returns [`AudioError::Unexpected`] only if the internal DSP ramp cannot
    /// be constructed for the canonical sample rate.
    pub fn with_stream_state(
        registry: Arc<SessionRegistry>,
        master_volume: Arc<atomic_float::AtomicF32>,
        master_muted: Arc<AtomicU32>,
        stream_volume: Arc<atomic_float::AtomicF32>,
        stream_muted: Arc<AtomicU32>,
        captures: Arc<CaptureHub>,
        stream_producer: Option<crate::mixer::CaptureProducer>,
        dsp_configs: Arc<
            Mutex<std::collections::HashMap<crate::types::SessionId, rm_dsp::types::DspConfig>>,
        >,
        meters: Arc<MasterMeters>,
    ) -> Result<Self, AudioError> {
        let master_gain = Gain::new(crate::types::SAMPLE_RATE_HZ)
            .map_err(|error| AudioError::Unexpected(format!("master gain ramp: {error}")))?;
        let stream_gain = Gain::new(crate::types::SAMPLE_RATE_HZ)
            .map_err(|error| AudioError::Unexpected(format!("stream gain ramp: {error}")))?;
        Ok(Self {
            registry,
            processors: Vec::new(),
            captures,
            master_gain,
            stream_gain,
            master_volume,
            master_muted,
            stream_volume,
            stream_muted,
            stream_scratch: vec![0.0_f32; BLOCK_SAMPLES],
            stream_producer,
            meters,
            dsp_configs,
            soundboard: None,
            exclusive: None,
            monitor_device: Arc::new(Mutex::new(String::new())),
            output: Arc::new(OutputControl::new()),
            #[cfg(feature = "clap-plugins")]
            plugins: None,
            diagnostics: None,
        })
    }

    /// Attaches (or replaces) the diagnostic WAV recorder (`diagnostics`
    /// feature). The engine keeps running without recording when the feature
    /// is off or the recorder could not be created.
    pub fn with_diagnostics(mut self, recorder: crate::diagnostics::DiagnosticRecorder) -> Self {
        self.diagnostics = Some(recorder);
        self
    }

    /// Attaches the Product 3 plugin manager to the mixer (feature
    /// `clap-plugins`). Channels pick up their mailbox slot on the next sync.
    #[cfg(feature = "clap-plugins")]
    #[must_use]
    pub fn with_plugin_manager(mut self, plugins: Arc<crate::plugins::PluginManager>) -> Self {
        self.plugins = Some(plugins);
        self
    }

    /// Attaches the Product 3 soundboard player to the mixer.
    ///
    /// The player's voices are mixed into the bus blocks before the master
    /// gain, so the Monitor/Stream master fader and mute also control them.
    #[must_use]
    pub fn with_soundboard(mut self, soundboard: crate::soundboard::SoundboardPlayer) -> Self {
        self.soundboard = Some(soundboard);
        self
    }

    /// Attaches the Product 3 exclusive-mode handle to the mixer.
    ///
    /// While the handle names an owner session, only that channel is mixed
    /// (into the Monitor Bus) and the Stream Bus plus the soundboard stay
    /// silent.
    #[must_use]
    pub fn with_exclusive_mode(mut self, exclusive: Arc<crate::exclusive::ExclusiveMode>) -> Self {
        self.exclusive = Some(exclusive);
        self
    }

    /// Shares the Monitor Bus endpoint selection and the restart control with
    /// the engine handle (§3.1).
    #[must_use]
    pub fn with_output(
        mut self,
        monitor_device: Arc<Mutex<String>>,
        output: Arc<OutputControl>,
    ) -> Self {
        self.monitor_device = monitor_device;
        self.output = output;
        self
    }

    /// Returns the Monitor Bus endpoint this mix renders to (empty = default).
    #[must_use]
    pub fn monitor_device_id(&self) -> String {
        self.monitor_device.lock().clone()
    }

    /// Returns the restart control shared with the render loop (§3.1).
    #[must_use]
    pub fn output_control(&self) -> Arc<OutputControl> {
        Arc::clone(&self.output)
    }

    /// Returns `true` when `session_id`'s channel currently runs an active
    /// (loaded and not bypassed) plugin (feature `clap-plugins`).
    ///
    /// The channel must have been rendered at least once so its processor and
    /// mailbox slot exist.
    #[cfg(feature = "clap-plugins")]
    #[must_use]
    pub fn channel_plugin_active(&self, session_id: crate::types::SessionId) -> bool {
        self.processors
            .iter()
            .find(|proc| proc.session_id == session_id)
            .and_then(ChannelProcessor::plugin_slot)
            .is_some_and(crate::plugins::PluginSlot::is_active)
    }

    /// Ensures every active session has a [`ChannelProcessor`] and drops the
    /// processors of sessions that no longer exist.
    fn sync_processors(&mut self, channels: &[Arc<ChannelState>]) {
        // Drop processors whose session disappeared.
        self.processors
            .retain(|proc| channels.iter().any(|c| c.session_id == proc.session_id));

        for state in channels {
            let existing = self
                .processors
                .iter()
                .position(|p| p.session_id == state.session_id);
            match existing {
                Some(position) => {
                    // Re-apply the configured DSP chain when the config layer
                    // published a new one for this session.
                    if let Some(cfg) = self.dsp_configs.lock().remove(&state.session_id) {
                        if let Err(error) = self.processors[position].rebuild_chain(&cfg) {
                            tracing::warn!(%error, session = ?state.session_id, "DSP config rejected");
                        }
                    }
                },
                None => {
                    let consumer = self.captures.take_consumer(state.session_id);
                    match ChannelProcessor::new(state, consumer, BLOCK_SAMPLES / CHANNEL_COUNT) {
                        Ok(mut processor) => {
                            if let Some(cfg) = self.dsp_configs.lock().remove(&state.session_id) {
                                if let Err(error) = processor.rebuild_chain(&cfg) {
                                    tracing::warn!(%error, session = ?state.session_id, "DSP config rejected");
                                }
                            }
                            #[cfg(feature = "clap-plugins")]
                            if let Some(plugins) = &self.plugins {
                                let handle = plugins.slot_handle(state.session_id);
                                processor.set_plugin_slot(crate::plugins::PluginSlot::new(
                                    handle.mailbox(),
                                ));
                            }
                            self.processors.push(processor);
                        },
                        Err(error) => {
                            tracing::warn!(
                                %error,
                                session = ?state.session_id,
                                "cannot create the channel DSP processor"
                            );
                        },
                    }
                },
            }
        }
    }
}

impl RenderSource for MonitorMixer {
    fn render_block(&mut self, out: &mut [f32], frames: usize) {
        let sample_count = frames.saturating_mul(CHANNEL_COUNT).min(out.len());
        let block = &mut out[..sample_count];
        let channels = self.registry.snapshot();
        self.sync_processors(&channels);

        block.fill(0.0);
        if self.stream_scratch.len() < sample_count {
            self.stream_scratch.resize(sample_count, 0.0);
        }
        let stream_block = &mut self.stream_scratch[..sample_count];
        stream_block.fill(0.0);

        // Product 3 exclusive mode: while a session owns the output, only that
        // channel is heard (on the Monitor Bus) and every other channel, the
        // soundboard and the Stream Bus stay silent.
        let exclusive_owner = self.exclusive.as_ref().and_then(|mode| mode.owner_id_of());

        // Pass 1: pull every channel's capture input and collect the OR of
        // their ducking triggers, so every target sees the global state.
        // Non-owner channels are still drained so their capture rings do not
        // back up, but in exclusive mode their triggers are ignored.
        let mut ducking_active = false;
        for state in &channels {
            let Some(processor) = self
                .processors
                .iter_mut()
                .find(|p| p.session_id == state.session_id)
            else {
                continue;
            };
            let triggers = processor.pull_input(frames);
            if triggers && (exclusive_owner.is_none() || exclusive_owner == Some(state.session_id))
            {
                ducking_active = true;
            }
        }

        // Pass 2: DSP chain + fader + ducking, then mix into the buses.
        for state in &channels {
            let Some(position) = self
                .processors
                .iter()
                .position(|p| p.session_id == state.session_id)
            else {
                continue;
            };
            if self.processors[position].bus() != state.bus {
                self.processors[position].set_bus(state.bus);
            }
            let processor = &mut self.processors[position];
            if exclusive_owner.is_some() && exclusive_owner != Some(state.session_id) {
                processor.silence_meters(state);
                continue;
            }
            processor.process(state, frames, ducking_active);
            if exclusive_owner.is_some() {
                // The exclusive owner plays on the Monitor Bus only; the Stream
                // Bus block stays silent for the whole exclusive session.
                let _ = processor.mix_into_monitor_only(frames, block);
            } else {
                let _ = processor.mix_into(state, frames, block, stream_block);
            }
            processor.update_meters(state, frames);
        }

        // Product 3 soundboard: mix queued clips into both buses before the
        // master gain so the bus fader/mute also govern the soundboard. The
        // soundboard is paused while an exclusive owner is active.
        if exclusive_owner.is_none() {
            if let Some(soundboard) = &mut self.soundboard {
                soundboard.mix(block, stream_block, frames);
            }
        }

        // Master pass (Monitor Bus): one click-free ramp shared by both channels.
        let master_volume = self.master_volume.load(Ordering::Acquire).clamp(0.0, 1.0);
        let master_muted = self.master_muted.load(Ordering::Acquire) != 0;
        let target = if master_muted { 0.0 } else { master_volume };
        let _ = self.master_gain.set_target_linear(target);
        self.master_gain.process_interleaved(block);
        self.meters.update_monitor(block);
        for sample in block.iter_mut() {
            *sample = sample.clamp(-1.0, 1.0);
        }

        // Stream Bus: apply its master gain and hand the block to thread #4.
        let stream_volume = self.stream_volume.load(Ordering::Acquire).clamp(0.0, 1.0);
        let stream_muted = self.stream_muted.load(Ordering::Acquire) != 0;
        let stream_target = if stream_muted { 0.0 } else { stream_volume };
        let _ = self.stream_gain.set_target_linear(stream_target);
        self.stream_gain.process_interleaved(stream_block);
        self.meters.update_stream(stream_block);
        for sample in stream_block.iter_mut() {
            *sample = sample.clamp(-1.0, 1.0);
        }
        if let Some(producer) = &self.stream_producer {
            let _ = producer.push_interleaved(stream_block);
        }

        // Diagnostic WAV recording (`diagnostics` feature): the audio thread
        // only appends to in-memory chunks; the writer thread does all I/O.
        if let Some(recorder) = &mut self.diagnostics {
            recorder.push_monitor(block);
            recorder.push_stream(stream_block);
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
    /// Per-channel capture rings shared between capture threads and the mixer.
    captures: Arc<CaptureHub>,
    /// Pending per-channel DSP configurations (session id -> config). The mixer
    /// consumes an entry on its next block and rebuilds that channel's chain.
    dsp_configs:
        Arc<Mutex<std::collections::HashMap<crate::types::SessionId, rm_dsp::types::DspConfig>>>,
    /// Shared master meters written by the mixer and read by the UI.
    meters: Arc<MasterMeters>,
    /// Product 3 soundboard handle shared with the UI/IPC threads.
    soundboard: Arc<crate::soundboard::Soundboard>,
    /// Product 3 exclusive-mode handle shared with the UI/IPC threads.
    exclusive: Arc<crate::exclusive::ExclusiveMode>,
    /// Product 3 plugin manager shared with the UI/IPC threads (feature
    /// `clap-plugins`).
    #[cfg(feature = "clap-plugins")]
    plugins: Arc<crate::plugins::PluginManager>,
    /// Stream Bus endpoint the render loop (thread #4) opens: `None` = the
    /// `"RustMixer Stream"` virtual device (§0.10). Starts as a copy of
    /// `config.stream_device_id` and is replaced by
    /// [`AudioEngine::set_stream_device`] (§3.3, hot change).
    stream_device: Mutex<Option<String>>,
    /// Producer half of the Stream Bus block queue handed to the mixer by
    /// [`AudioEngine::start`]. Replaced by a fresh queue in
    /// [`AudioEngine::stop`] so the engine can be started again.
    stream_producer: Mutex<Option<crate::mixer::CaptureProducer>>,
    /// Consumer half of the Stream Bus block queue (thread #4 reads it).
    stream_consumer: Mutex<Option<crate::mixer::CaptureConsumer>>,
    /// Sender of the `SessionEvent` channel (`bounded(64)`), installed by the
    /// owner so the COM/MTA thread can emit events to the UI.
    session_events: Mutex<Option<crossbeam_channel::Sender<crate::types::SessionEvent>>>,
    /// Stop flag for the render thread (1 = stop), `Release`/`Acquire`.
    stop_flag: Arc<AtomicU32>,
    /// Monitor Bus endpoint the render client must be opened on (empty = the
    /// system default endpoint). Updated by [`AudioEngine::on_default_device_changed`]
    /// (§3.1).
    monitor_device: Arc<Mutex<String>>,
    /// Restart control shared with the render loop (§3.1).
    output: Arc<OutputControl>,
    /// The mix handed to the render thread, kept here so its processing
    /// state is never rebuilt when the render client restarts. `Some` while
    /// the render thread is running.
    mixer: Arc<Mutex<Option<MonitorMixer>>>,
    /// Join handle of the render thread, if started.
    render_thread: Mutex<Option<std::thread::JoinHandle<()>>>,
    /// Stream Bus render thread (thread #4), when started.
    stream_thread: Mutex<Option<crate::stream::StreamBusThread>>,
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

        let monitor_device = Arc::new(Mutex::new(config.monitor_device_id.clone()));
        Ok(Self {
            stream_device: Mutex::new(
                config
                    .stream_device_id
                    .clone()
                    .filter(|id| !id.trim().is_empty()),
            ),
            config,
            registry: Arc::new(SessionRegistry::new()),
            master_volume: Arc::new(atomic_float::AtomicF32::new(1.0)),
            master_muted: Arc::new(AtomicU32::new(0)),
            stream_volume: Arc::new(atomic_float::AtomicF32::new(1.0)),
            stream_muted: Arc::new(AtomicU32::new(0)),
            captures: Arc::new(CaptureHub::new()),
            dsp_configs: Arc::new(Mutex::new(std::collections::HashMap::new())),
            meters: Arc::new(MasterMeters::default()),
            soundboard: Arc::new(crate::soundboard::Soundboard::new()),
            exclusive: Arc::new(crate::exclusive::ExclusiveMode::new()),
            #[cfg(feature = "clap-plugins")]
            plugins: Arc::new(crate::plugins::PluginManager::native()),
            stream_producer: Mutex::new(None),
            stream_consumer: Mutex::new(None),
            session_events: Mutex::new(None),
            monitor_device,
            output: Arc::new(OutputControl::new()),
            stop_flag: Arc::new(AtomicU32::new(1)),
            mixer: Arc::new(Mutex::new(None)),
            render_thread: Mutex::new(None),
            stream_thread: Mutex::new(None),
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

    /// Returns the shared master meters of both output buses.
    #[must_use]
    pub fn master_meters(&self) -> Arc<MasterMeters> {
        Arc::clone(&self.meters)
    }

    /// Returns the Product 3 soundboard handle (clip bank + trigger queue).
    ///
    /// The render thread owns the queue consumer; UI and IPC code register
    /// clips and queue triggers through this handle.
    #[must_use]
    pub fn soundboard(&self) -> Arc<crate::soundboard::Soundboard> {
        Arc::clone(&self.soundboard)
    }

    /// Returns the Product 3 exclusive-mode handle shared with the mixer.
    #[must_use]
    pub fn exclusive_mode(&self) -> Arc<crate::exclusive::ExclusiveMode> {
        Arc::clone(&self.exclusive)
    }

    /// Returns the Product 3 plugin manager shared with the mixer (feature
    /// `clap-plugins`).
    #[cfg(feature = "clap-plugins")]
    #[must_use]
    pub fn plugin_manager(&self) -> Arc<crate::plugins::PluginManager> {
        Arc::clone(&self.plugins)
    }

    /// Returns the capture hub shared by the capture threads and the engine.
    ///
    /// The capture layer registers a ring with
    /// [`CaptureHub::register`](crate::mixer::CaptureHub::register); the mixer
    /// picks up the consumer half on the next render block.
    #[must_use]
    pub fn capture_hub(&self) -> Arc<CaptureHub> {
        Arc::clone(&self.captures)
    }

    /// Takes the consumer half of the Stream Bus block queue (thread #4).
    ///
    /// Returns `None` when the engine has already handed it out or has not
    /// started yet.
    #[must_use]
    pub fn take_stream_consumer(&self) -> Option<crate::mixer::CaptureConsumer> {
        self.stream_consumer.lock().take()
    }

    /// Registers a capture ring for a live session and returns its producer.
    ///
    /// Convenience wrapper over [`CaptureHub::register`] using the configured
    /// `capture_ring_frames`.
    pub fn register_capture(
        &self,
        session_id: crate::types::SessionId,
        pid: u32,
    ) -> crate::mixer::CaptureProducer {
        self.captures
            .register(session_id, pid, self.config.capture_ring_frames)
    }

    /// Removes the capture ring of `session_id`.
    pub fn unregister_capture(&self, session_id: crate::types::SessionId) -> bool {
        self.captures.unregister(session_id)
    }

    /// Publishes a new [`rm_dsp::types::DspConfig`] for a live session.
    ///
    /// The mixer picks the configuration up on its next render block (a short
    /// mutex, never held across audio processing) and rebuilds that channel's
    /// DSP chain. A configuration rejected by a stage is logged and ignored.
    pub fn set_channel_dsp_config(
        &self,
        session_id: crate::types::SessionId,
        cfg: rm_dsp::types::DspConfig,
    ) {
        self.dsp_configs.lock().insert(session_id, cfg);
    }

    /// Returns the number of DSP configurations waiting for the mixer.
    #[must_use]
    pub fn pending_dsp_configs(&self) -> usize {
        self.dsp_configs.lock().len()
    }

    /// Installs the sender of the `bounded(64)` `SessionEvent` channel that the
    /// COM/MTA thread uses to notify the UI (§0.5).
    pub fn set_session_event_sender(
        &self,
        sender: crossbeam_channel::Sender<crate::types::SessionEvent>,
    ) {
        *self.session_events.lock() = Some(sender);
    }

    /// Returns a clone of the installed `SessionEvent` sender, if any.
    #[must_use]
    pub fn session_event_sender(
        &self,
    ) -> Option<crossbeam_channel::Sender<crate::types::SessionEvent>> {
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

        // Stream Bus block queue: the mixer owns the producer, thread #4 gets
        // the consumer through `take_stream_consumer`.
        let stream_queue = crate::mixer::StreamBlockQueue::new();
        let (stream_producer, stream_consumer) = stream_queue.split();
        *self.stream_consumer.lock() = Some(stream_consumer);

        // Build the mixer on the caller side so a construction failure is
        // reported synchronously.
        let mixer = self.build_mixer(Some(stream_producer))?;
        let stop_flag = Arc::clone(&self.stop_flag);
        stop_flag.store(0, Ordering::Release);
        *self.mixer.lock() = Some(mixer);

        let device = Arc::clone(&self.monitor_device);
        let output = Arc::clone(&self.output);
        let thread_mixer = Arc::clone(&self.mixer);
        let handle = std::thread::Builder::new()
            .name("rm-audio-render".to_owned())
            .spawn(move || {
                render_thread_main(thread_mixer, stop_flag, device, output);
            })
            .map_err(|source| AudioError::Unexpected(format!("render thread spawn: {source}")))?;

        *slot = Some(handle);

        // Thread #4: Stream Bus render loop consuming the block queue.
        let stream_consumer = self.stream_consumer.lock().take();
        if let Some(consumer) = stream_consumer {
            self.spawn_stream_thread(consumer);
        }
        Ok(())
    }

    /// Starts the Stream Bus render thread (thread #4) on the current Stream
    /// device, with or without drift correction (§0.5, §1).
    ///
    /// Drift correction is decided against the endpoint the Monitor render
    /// loop opens right now, so a Monitor device chosen at runtime is taken
    /// into account.
    fn spawn_stream_thread(&self, consumer: crate::mixer::CaptureConsumer) {
        let device_id = self.stream_device.lock().clone();
        let needs_drift = crate::drift::stream_needs_drift_correction_for(
            &self.config,
            self.monitor_device.lock().as_str(),
        );
        match crate::stream::StreamBusThread::spawn(device_id, consumer, needs_drift) {
            Ok(thread) => *self.stream_thread.lock() = Some(thread),
            Err(error) => {
                tracing::warn!(%error, "Stream Bus thread unavailable; Stream Bus is silent");
            },
        }
    }

    /// Re-decides the drift correction of the running Stream Bus thread.
    ///
    /// Only the resampler's pass-through switch is flipped: the thread, its
    /// render client and the block queue keep running, so a Monitor device
    /// change never interrupts the Stream Bus.
    fn refresh_stream_drift(&self) {
        let needs_drift = crate::drift::stream_needs_drift_correction_for(
            &self.config,
            self.monitor_device.lock().as_str(),
        );
        if let Some(thread) = self.stream_thread.lock().as_ref() {
            let _ = thread.set_drift_corrected(needs_drift);
        }
    }

    /// Builds the [`MonitorMixer`] wired to this engine's shared handles
    /// (master volumes, capture hub, DSP configs, meters, soundboard and
    /// exclusive mode).
    ///
    /// # Errors
    ///
    /// Returns [`AudioError::Unexpected`] when the internal DSP ramps cannot
    /// be constructed at the canonical sample rate.
    pub fn build_mixer(
        &self,
        stream_producer: Option<crate::mixer::CaptureProducer>,
    ) -> Result<MonitorMixer, AudioError> {
        MonitorMixer::with_stream_state(
            Arc::clone(&self.registry),
            Arc::clone(&self.master_volume),
            Arc::clone(&self.master_muted),
            Arc::clone(&self.stream_volume),
            Arc::clone(&self.stream_muted),
            Arc::clone(&self.captures),
            stream_producer,
            Arc::clone(&self.dsp_configs),
            Arc::clone(&self.meters),
        )
        .map(|mixer| {
            let mixer = mixer
                .with_soundboard(crate::soundboard::SoundboardPlayer::new(Arc::clone(
                    &self.soundboard,
                )))
                .with_exclusive_mode(Arc::clone(&self.exclusive))
                .with_output(Arc::clone(&self.monitor_device), Arc::clone(&self.output));
            #[cfg(feature = "clap-plugins")]
            let mixer = mixer.with_plugin_manager(Arc::clone(&self.plugins));
            self.attach_diagnostics(mixer)
        })
    }

    /// Attaches the diagnostic WAV recorder described by the engine config
    /// (§3.1 `diagnostic_wav` / `diagnostic_path`).
    ///
    /// Recording requires the `diagnostics` feature: without it a `true`
    /// `diagnostic_wav` logs one warning and the mixer runs unrecorded.
    fn attach_diagnostics(&self, mixer: MonitorMixer) -> MonitorMixer {
        if !self.config.diagnostic_wav {
            return mixer;
        }
        #[cfg(feature = "diagnostics")]
        {
            let Some(directory) = self.config.diagnostic_path.as_ref() else {
                tracing::warn!(
                    "diagnostic_wav is enabled but diagnostic_path is None; recording disabled"
                );
                return mixer;
            };
            match crate::diagnostics::DiagnosticRecorder::new(directory) {
                Ok(recorder) => {
                    tracing::info!(dir = %directory.display(), "diagnostic WAV recording enabled");
                    mixer.with_diagnostics(recorder)
                },
                Err(error) => {
                    tracing::warn!(%error, dir = %directory.display(), "diagnostic recorder unavailable; continuing without recording");
                    mixer
                },
            }
        }
        #[cfg(not(feature = "diagnostics"))]
        {
            tracing::warn!("diagnostic_wav ignored: the `diagnostics` feature is not compiled in");
            mixer
        }
    }

    /// Handles `SessionEvent::DefaultDeviceChanged` (§3.1).
    ///
    /// The event reported a new default render endpoint. When the profile did
    /// **not** pin a Monitor Bus device (`monitor_device_id` empty) the render
    /// client is restarted on the new endpoint: the render loop drops the old
    /// `RenderClient`, opens the current default and keeps feeding the same
    /// mix, so faders, DSP chains, capture rings, the soundboard and exclusive
    /// mode survive the switch.
    ///
    /// When the profile pins an explicit Monitor Bus device, the saved choice
    /// wins and nothing restarts (the Monitor Bus was never on the default
    /// endpoint).
    ///
    /// Returns `true` when a restart was requested.
    #[must_use]
    pub fn on_default_device_changed(&self, new_device_id: &str) -> bool {
        if !self.config.monitor_device_id.is_empty() {
            tracing::debug!(
                device = %self.config.monitor_device_id,
                "default device changed; the Monitor Bus keeps its configured endpoint"
            );
            return false;
        }
        *self.monitor_device.lock() = String::new();
        let generation = self.output.request_restart();
        self.refresh_stream_drift();
        tracing::info!(
            device = %new_device_id,
            generation,
            "default output device changed; restarting the Monitor render client"
        );
        true
    }

    /// Points the Monitor Bus at `device_id` (empty = system default) and
    /// restarts the render client (§3.1 "hot changes").
    ///
    /// Used when the user picks another Monitor Bus device at runtime (Settings
    /// panel, §3.3) and by [`AudioEngine::on_default_device_changed`]. Nothing
    /// restarts when `device_id` already is the endpoint the render loop opens.
    ///
    /// The Stream Bus stays where it is. It does re-decide its drift
    /// correction, because the Monitor endpoint it was compared with changed
    /// (§1: correction is off only when both buses share one endpoint).
    pub fn set_monitor_device(&self, device_id: &str) {
        let changed = {
            let mut current = self.monitor_device.lock();
            if current.as_str() == device_id {
                false
            } else {
                device_id.clone_into(&mut current);
                true
            }
        };
        if changed {
            let generation = self.output.request_restart();
            self.refresh_stream_drift();
            tracing::info!(
                device = %device_id,
                generation,
                "Monitor Bus device changed; restarting the render client"
            );
        }
    }

    /// Sets the Stream Bus output device (`None` or empty = the `"RustMixer
    /// Stream"` virtual device, §0.10; §3.3 `AppProfile::stream_device_id`).
    ///
    /// The device takes effect immediately when the Stream Bus thread is
    /// running: that thread renders to exactly one endpoint for its whole life,
    /// so it is stopped and started again on the new one. The block queue and
    /// the mix are shared with the engine, so nothing is lost apart from the
    /// few milliseconds the switch takes. When the engine is not running the
    /// choice is stored and used by the next [`AudioEngine::start`].
    ///
    /// Returns `true` when the stored device changed (whitespace is trimmed,
    /// an empty string is stored as `None`).
    #[must_use]
    pub fn set_stream_device(&self, device_id: Option<&str>) -> bool {
        let wanted = device_id
            .map(str::trim)
            .filter(|id| !id.is_empty())
            .map(str::to_owned);
        let changed = {
            let mut current = self.stream_device.lock();
            if *current == wanted {
                false
            } else {
                *current = wanted.clone();
                true
            }
        };
        if !changed {
            return false;
        }
        tracing::info!(device = ?wanted, "Stream Bus device changed");
        if self.is_running() {
            // The mixer has already handed its consumer over to the thread;
            // without a fresh block queue there is nothing to restart with, and
            // the new device is reported on the next start.
            let consumer = self.stream_consumer.lock().take();
            if let Some(consumer) = consumer {
                if let Some(thread) = self.stream_thread.lock().take() {
                    thread.stop();
                }
                self.spawn_stream_thread(consumer);
            }
        }
        true
    }

    /// Returns the Stream Bus endpoint the engine renders to: `None` for the
    /// `"RustMixer Stream"` virtual device (§0.10).
    #[must_use]
    pub fn stream_device(&self) -> Option<String> {
        self.stream_device.lock().clone()
    }

    /// Returns `true` when the Stream Bus thread is correcting the drift
    /// against the Monitor Bus endpoint (§0.5 thread #4, §1). `false` while
    /// no Stream Bus thread is running.
    #[must_use]
    pub fn stream_drift_corrected(&self) -> bool {
        self.stream_thread
            .lock()
            .as_ref()
            .is_some_and(crate::stream::StreamBusThread::is_drift_corrected)
    }

    /// Returns the Monitor Bus endpoint the render loop opens (empty = the
    /// system default endpoint).
    #[must_use]
    pub fn monitor_device(&self) -> String {
        self.monitor_device.lock().clone()
    }

    /// Returns the number of render clients the render loop has opened so far
    /// (0 before the first [`AudioEngine::start`]).
    #[must_use]
    pub fn render_client_open_count(&self) -> u32 {
        self.output.open_count()
    }

    /// Returns `true` when a requested render-client restart has not been
    /// served yet (no render thread running, or still switching devices).
    #[must_use]
    pub fn render_restart_pending(&self) -> bool {
        self.output.restart_pending()
    }

    /// Returns the render-loop restart control (diagnostics and tests).
    #[must_use]
    pub fn output_control(&self) -> Arc<OutputControl> {
        Arc::clone(&self.output)
    }

    /// Signals the render thread to stop and waits for it to finish.
    pub fn stop(&self) {
        self.stop_flag.store(1, Ordering::Release);
        let mut slot = self.render_thread.lock();
        if let Some(handle) = slot.take() {
            let _ = handle.join();
        }
        if let Some(thread) = self.stream_thread.lock().take() {
            thread.stop();
        }
        // The mixer hands its Stream block consumer to `start`; put a fresh one
        // in place so the engine can be started again, e.g. after a Stream Bus
        // device change while stopped or a full stop/start cycle.
        if self.mixer.lock().take().is_some() {
            let (producer, consumer) = crate::mixer::StreamBlockQueue::new().split();
            *self.stream_consumer.lock() = Some(consumer);
            *self.stream_producer.lock() = Some(producer);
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
        if let Some(thread) = self
            .stream_thread
            .try_lock()
            .and_then(|mut slot| slot.take())
        {
            thread.stop();
        }
    }
}

/// Body of the render thread (thread #3).
///
/// * Windows: requests MMCSS `"Audio"` and runs
///   [`crate::wasapi::output::run_output_loop`], which opens the Monitor Bus
///   endpoint, renders the mix and re-opens the render client whenever the
///   endpoint fails or a device change is reported through `output` (§3.1:
///   "send `SessionEvent::DefaultDeviceChanged` and the engine restarts the
///   render client"). The mix lives in `mixer` for the whole run, so a restart
///   never rebuilds channels, DSP chains or capture rings.
/// * Non-Windows (compile checks only): idles until the stop flag is set.
fn render_thread_main(
    mixer: Arc<Mutex<Option<MonitorMixer>>>,
    stop_flag: Arc<AtomicU32>,
    monitor_device: Arc<Mutex<String>>,
    output: Arc<OutputControl>,
) {
    let should_stop = || stop_flag.load(Ordering::Acquire) != 0;
    #[cfg(not(windows))]
    let _ = (&monitor_device, &output, &should_stop);
    #[cfg(windows)]
    {
        let device_id = || monitor_device.lock().clone();
        let mmcss = crate::wasapi::render::RenderClient::enter_mmcss_audio();
        let mut slot = mixer.lock();
        if let Some(source) = slot.as_mut() {
            crate::wasapi::output::run_output_loop(
                &crate::wasapi::output::WasapiOpener,
                source,
                &device_id,
                &output,
                &should_stop,
                &std::thread::sleep,
            );
        }
        drop(slot);
        crate::wasapi::render::RenderClient::leave_mmcss_audio(mmcss);
    }
    #[cfg(not(windows))]
    {
        // Compile-only host: no WASAPI, so no endpoint is ever opened. The
        // loop still honours stop requests so the thread joins promptly.
        while !should_stop() {
            std::thread::sleep(std::time::Duration::from_millis(u64::from(
                ENGINE_IDLE_WAIT_MS,
            )));
        }
        let _ = &mixer;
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
    use crate::types::{AudioEngineConfig, BusKind, ChannelState, SessionGuid, SessionId};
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
        let engine =
            AudioEngine::new(AudioEngineConfig::default()).expect("default config is valid");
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

        // RMS, not peak: eight frames with a 0.6 left sample give
        // sqrt(0.36/8) ~= 0.2121 on the left and 0 on the right.
        let mut rms_block = vec![0.0_f32; 16];
        rms_block[0] = 0.6;
        update_meters(&channel, &rms_block);
        let rms_l = channel.vu_rms_l.load(Ordering::Acquire);
        assert!(
            (rms_l - (0.36_f32 / 8.0).sqrt()).abs() < 1e-5,
            "rms {rms_l}"
        );
        assert_eq!(channel.vu_rms_r.load(Ordering::Acquire), 0.0);

        // The same check on the right channel, with a different level so a
        // swapped or shared accumulator is visible.
        let mut rms_right = vec![0.0_f32; 16];
        rms_right[1] = 0.8;
        update_meters(&channel, &rms_right);
        let rms_r = channel.vu_rms_r.load(Ordering::Acquire);
        assert!(
            (rms_r - (0.64_f32 / 8.0).sqrt()).abs() < 1e-5,
            "right rms {rms_r}"
        );
        assert_eq!(channel.vu_rms_l.load(Ordering::Acquire), 0.0);
        assert!((channel.vu_peak_r.load(Ordering::Acquire) - 0.8).abs() < 1e-6);

        // Both meters are clamped to the 0.0..=1.0 linear scale.
        let over = vec![2.0_f32; 16];
        update_meters(&channel, &over);
        assert_eq!(channel.vu_peak_l.load(Ordering::Acquire), 1.0);
        assert_eq!(channel.vu_peak_r.load(Ordering::Acquire), 1.0);
        assert_eq!(channel.vu_rms_l.load(Ordering::Acquire), 1.0);
        assert_eq!(channel.vu_rms_r.load(Ordering::Acquire), 1.0);
    }

    #[test]
    fn soundboard_voices_mix_into_the_bus_before_the_master_gain() {
        use crate::soundboard::{encode_wav_pcm16, Soundboard, SoundboardPlayer};

        let registry = Arc::new(SessionRegistry::new());
        let master_volume = Arc::new(atomic_float::AtomicF32::new(0.5));
        let master_muted = Arc::new(AtomicU32::new(0));
        let soundboard = Arc::new(Soundboard::new());
        let bytes = encode_wav_pcm16(&[0.5_f32; 8 * 480], 2);
        soundboard.register("beep", &bytes).expect("register clip");
        let player = SoundboardPlayer::new(Arc::clone(&soundboard));

        let mut mixer = MonitorMixer::new(
            Arc::clone(&registry),
            Arc::clone(&master_volume),
            Arc::clone(&master_muted),
        )
        .expect("mixer")
        .with_soundboard(player);

        assert!(soundboard.trigger("beep", BusKind::Monitor, 1.0));
        let mut out = vec![0.0_f32; BLOCK_SAMPLES];
        // Two renders: the 10 ms master gain ramp settles on the second one.
        mixer.render_block(&mut out, 480);
        mixer.render_block(&mut out, 480);
        // Soundboard sample 0.5 through the 0.5 master fader -> 0.25.
        let tail = out[BLOCK_SAMPLES - 1].abs();
        assert!((tail - 0.25).abs() < 1e-3, "soundboard tail {tail}");
        assert_eq!(soundboard.active_voices(), 1);

        // Master mute also silences the soundboard (it sits before the gain).
        master_muted.store(1, Ordering::Release);
        mixer.render_block(&mut out, 480);
        mixer.render_block(&mut out, 480);
        assert!(out.iter().all(|sample| sample.abs() < 1e-6));

        // A Stream Bus clip does not leak into the Monitor Bus (fresh player
        // so the mixer's player does not consume the trigger first).
        let stream_board = Arc::new(Soundboard::new());
        stream_board
            .register("beep", &bytes)
            .expect("register clip");
        let mut solo = SoundboardPlayer::new(Arc::clone(&stream_board));
        assert!(stream_board.trigger("beep", BusKind::Stream, 1.0));
        let mut monitor = vec![0.0_f32; BLOCK_SAMPLES];
        let mut stream = vec![0.0_f32; BLOCK_SAMPLES];
        solo.mix(&mut monitor, &mut stream, 480);
        assert!(monitor.iter().all(|sample| *sample == 0.0));
        assert!(stream.iter().any(|sample| sample.abs() > 0.4));
        let _ = &mut mixer;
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
        assert!(try_send_session_event(
            &tx,
            crate::types::SessionEvent::CrashRecovered
        ));
        assert!(!try_send_session_event(
            &tx,
            crate::types::SessionEvent::CrashRecovered
        ));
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
    fn engine_publishes_dsp_configs_for_the_mixer() {
        use rm_dsp::types::DspConfig;
        let engine = AudioEngine::new(AudioEngineConfig::default()).expect("engine");
        assert_eq!(engine.pending_dsp_configs(), 0);
        let id = crate::types::SessionId::from_guid_str("dsp-test");
        let mut cfg = DspConfig::default();
        cfg.gain_db = 3.0;
        engine.set_channel_dsp_config(id, cfg);
        assert_eq!(engine.pending_dsp_configs(), 1);
    }

    #[test]
    fn mixer_applies_published_dsp_config_to_the_channel() {
        use rm_dsp::types::DspConfig;

        let registry = Arc::new(SessionRegistry::new());
        let descriptor = crate::session::SessionDescriptor::from_com("guid-dsp", 77, "Boosted", "");
        let state = registry.insert(&descriptor, BusKind::Monitor);

        let dsp_configs = Arc::new(parking_lot::Mutex::new(std::collections::HashMap::new()));
        let mut cfg = DspConfig::default();
        cfg.gain_db = 6.0206; // +6 dB => x2
        dsp_configs.lock().insert(state.session_id, cfg);

        let hub = Arc::new(crate::mixer::CaptureHub::new());
        let producer = hub.register(state.session_id, 77, 4_096);
        let mut mixer = MonitorMixer::with_stream_state(
            Arc::clone(&registry),
            Arc::new(atomic_float::AtomicF32::new(1.0)),
            Arc::new(AtomicU32::new(0)),
            Arc::new(atomic_float::AtomicF32::new(1.0)),
            Arc::new(AtomicU32::new(0)),
            hub,
            None,
            dsp_configs,
            Arc::new(super::MasterMeters::default()),
        )
        .expect("mixer");

        // Feed a quiet tone through the capture ring and render one block.
        for _ in 0..4 {
            producer.push_interleaved(&vec![0.25_f32; BLOCK_SAMPLES]);
        }
        let mut out = vec![0.0_f32; BLOCK_SAMPLES];
        mixer.render_block(&mut out, 480);
        // The gain stage ramps from unity to +6 dB over 10 ms, so the tail of
        // the block must sit near 0.5.
        let last = out[BLOCK_SAMPLES - 1].abs();
        assert!(last > 0.45 && last <= 0.52, "tail {last}");
    }

    #[test]
    fn mixer_pushes_stream_blocks_to_the_queue() {
        use crate::mixer::{CaptureHub, StreamBlockQueue, STREAM_BLOCK_FRAMES};

        let registry = Arc::new(SessionRegistry::new());
        let descriptor = crate::session::SessionDescriptor::from_com("guid-s", 5, "Music", "");
        registry.insert(&descriptor, BusKind::Stream);

        let hub = Arc::new(CaptureHub::new());
        let (producer, consumer) = StreamBlockQueue::new().split();
        let mut mixer = MonitorMixer::with_stream_state(
            Arc::clone(&registry),
            Arc::new(atomic_float::AtomicF32::new(1.0)),
            Arc::new(AtomicU32::new(0)),
            Arc::new(atomic_float::AtomicF32::new(1.0)),
            Arc::new(AtomicU32::new(0)),
            hub,
            Some(producer),
            Arc::new(parking_lot::Mutex::new(std::collections::HashMap::new())),
            Arc::new(super::MasterMeters::default()),
        )
        .expect("mixer");

        let mut out = vec![0.0_f32; BLOCK_SAMPLES];
        mixer.render_block(&mut out, 480);
        // The mixer pushes one Stream block per render block, even when silent.
        assert_eq!(consumer.available_frames(), STREAM_BLOCK_FRAMES);
        let mut stream_out = vec![0.5_f32; BLOCK_SAMPLES];
        assert_eq!(
            consumer.pop_interleaved(&mut stream_out),
            STREAM_BLOCK_FRAMES
        );
        assert!(stream_out.iter().all(|sample| *sample == 0.0));
    }

    #[test]
    fn master_meters_track_the_final_blocks() {
        let meters = super::MasterMeters::default();
        assert_eq!(meters.monitor_peaks(), (0.0, 0.0));
        let mut block = vec![0.0_f32; 16];
        block[2] = -0.5;
        block[3] = 0.25;
        meters.update_monitor(&block);
        assert_eq!(meters.monitor_peaks(), (0.5, 0.25));
        assert_eq!(meters.monitor_clip.load(Ordering::Acquire), 0);

        let mut hot = vec![0.0_f32; 16];
        hot[0] = 0.995;
        meters.update_stream(&hot);
        assert_eq!(meters.stream_peaks(), (0.995, 0.0));
        assert_eq!(meters.stream_clip.load(Ordering::Acquire), 1);
    }

    #[test]
    fn engine_exposes_shared_master_meters() {
        let engine = AudioEngine::new(AudioEngineConfig::default()).expect("engine");
        let meters = engine.master_meters();
        meters.update_monitor(&vec![0.3_f32; 8]);
        assert_eq!(engine.master_meters().monitor_peaks(), (0.3, 0.3));
    }

    /// Builds a mixer whose single channel is fed a constant signal from a
    /// capture ring, returning the mixer and the handles the master pass reads.
    #[allow(clippy::type_complexity)]
    fn mixer_with_signal(
        bus: BusKind,
        amplitude: f32,
    ) -> (
        MonitorMixer,
        Arc<SessionRegistry>,
        Arc<atomic_float::AtomicF32>,
        Arc<AtomicU32>,
        Arc<atomic_float::AtomicF32>,
        Arc<AtomicU32>,
        Option<crate::mixer::CaptureConsumer>,
    ) {
        use crate::mixer::{CaptureHub, StreamBlockQueue};

        let registry = Arc::new(SessionRegistry::new());
        let descriptor = crate::session::SessionDescriptor::from_com("guid-mix", 9, "App", "");
        let state = registry.insert(&descriptor, bus);
        let hub = Arc::new(CaptureHub::new());
        let producer = hub.register(state.session_id, 9, 4_096);
        producer.push_interleaved(&vec![amplitude; 8 * BLOCK_SAMPLES]);

        let master_volume = Arc::new(atomic_float::AtomicF32::new(1.0));
        let master_muted = Arc::new(AtomicU32::new(0));
        let stream_volume = Arc::new(atomic_float::AtomicF32::new(1.0));
        let stream_muted = Arc::new(AtomicU32::new(0));
        let (stream_producer, stream_consumer) = StreamBlockQueue::new().split();
        let mixer = MonitorMixer::with_stream_state(
            Arc::clone(&registry),
            Arc::clone(&master_volume),
            Arc::clone(&master_muted),
            Arc::clone(&stream_volume),
            Arc::clone(&stream_muted),
            hub,
            Some(stream_producer),
            Arc::new(parking_lot::Mutex::new(std::collections::HashMap::new())),
            Arc::new(super::MasterMeters::default()),
        )
        .expect("mixer");
        (
            mixer,
            registry,
            master_volume,
            master_muted,
            stream_volume,
            stream_muted,
            Some(stream_consumer),
        )
    }

    /// Renders one block and returns the absolute tail sample.
    fn render_tail(mixer: &mut MonitorMixer) -> f32 {
        let mut out = vec![0.0_f32; BLOCK_SAMPLES];
        mixer.render_block(&mut out, 480);
        out[BLOCK_SAMPLES - 1].abs()
    }

    #[test]
    fn diagnostic_wav_config_writes_recorded_blocks() {
        if !cfg!(feature = "diagnostics") {
            return;
        }
        let dir = std::env::temp_dir().join(format!(
            "rm-audio-engine-diag-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos())
        ));
        let config = AudioEngineConfig {
            diagnostic_wav: true,
            diagnostic_path: Some(dir.clone()),
            ..AudioEngineConfig::default()
        };
        let engine = AudioEngine::new(config).expect("engine");
        // The recorder is attached by `build_mixer` through `attach_diagnostics`.
        let mut mixer = engine.build_mixer(None).expect("mixer");
        let mut out = vec![0.0_f32; BLOCK_SAMPLES];
        mixer.render_block(&mut out, 480);
        // Dropping the mixer finishes the recorder and flushes the partial chunk.
        drop(mixer);

        let monitor = dir.join("monitor-000001.wav");
        assert!(
            monitor.exists(),
            "monitor wav written at {}",
            monitor.display()
        );
        let bytes = std::fs::read(&monitor).expect("read wav");
        assert!(bytes.starts_with(b"RIFF"));
        // 480 stereo frames -> 960 samples -> 1920 data bytes.
        assert_eq!(bytes.len(), 44 + 960 * 2);
        // The Stream Bus recorded its (silent) block too.
        assert!(dir.join("stream-000001.wav").exists());

        // Disabled config writes nothing.
        let dir_off = dir.join("off");
        let engine_off = AudioEngine::new(AudioEngineConfig {
            diagnostic_wav: false,
            diagnostic_path: Some(dir_off.clone()),
            ..AudioEngineConfig::default()
        })
        .expect("engine");
        let mut mixer_off = engine_off.build_mixer(None).expect("mixer");
        mixer_off.render_block(&mut out, 480);
        drop(mixer_off);
        assert!(!dir_off.exists());

        // Enabled but without a path: no recording, no crash.
        let engine_no_path = AudioEngine::new(AudioEngineConfig {
            diagnostic_wav: true,
            diagnostic_path: None,
            ..AudioEngineConfig::default()
        })
        .expect("engine");
        let mixer_no_path = engine_no_path.build_mixer(None).expect("mixer");
        drop(mixer_no_path);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn master_volume_mute_and_clamp_shape_the_monitor_bus() {
        let (mut mixer, _registry, master_volume, master_muted, _sv, _sm, _sc) =
            mixer_with_signal(BusKind::Monitor, 0.5);

        // Unity: the 0.5 signal passes through once the 10 ms ramp settles.
        let _ = render_tail(&mut mixer);
        let unity = render_tail(&mut mixer);
        assert!((unity - 0.5).abs() < 1e-3, "unity tail {unity}");

        // Master volume 0.5 halves the output.
        master_volume.store(0.5, Ordering::Release);
        let _ = render_tail(&mut mixer);
        let half = render_tail(&mut mixer);
        assert!((half - 0.25).abs() < 1e-3, "half tail {half}");

        // A bogus volume above unity is clamped to 1.0, not amplified.
        master_volume.store(3.0, Ordering::Release);
        let _ = render_tail(&mut mixer);
        let clamped = render_tail(&mut mixer);
        assert!((clamped - 0.5).abs() < 1e-3, "clamped tail {clamped}");

        // Master mute ramps the bus to silence.
        master_muted.store(1, Ordering::Release);
        let _ = render_tail(&mut mixer);
        let muted = render_tail(&mut mixer);
        assert!(muted < 1e-3, "muted tail {muted}");
    }

    #[test]
    fn stream_volume_mute_and_clamp_shape_the_stream_bus() {
        use crate::mixer::STREAM_BLOCK_FRAMES;

        let (mut mixer, _registry, _mv, _mm, stream_volume, stream_muted, consumer) =
            mixer_with_signal(BusKind::Stream, 0.5);
        let consumer = consumer.expect("stream consumer");

        // Drain one block per render and return the tail sample of the queue.
        let mut render_and_pop = |mixer: &mut MonitorMixer| -> f32 {
            let mut out = vec![0.0_f32; BLOCK_SAMPLES];
            mixer.render_block(&mut out, 480);
            let mut block = vec![0.0_f32; STREAM_BLOCK_FRAMES * 2];
            assert_eq!(consumer.pop_interleaved(&mut block), STREAM_BLOCK_FRAMES);
            block[STREAM_BLOCK_FRAMES * 2 - 1].abs()
        };

        let _ = render_and_pop(&mut mixer);
        let unity = render_and_pop(&mut mixer);
        assert!((unity - 0.5).abs() < 1e-3, "stream unity tail {unity}");

        stream_volume.store(0.5, Ordering::Release);
        let _ = render_and_pop(&mut mixer);
        let half = render_and_pop(&mut mixer);
        assert!((half - 0.25).abs() < 1e-3, "stream half tail {half}");

        stream_volume.store(3.0, Ordering::Release);
        let _ = render_and_pop(&mut mixer);
        let clamped = render_and_pop(&mut mixer);
        assert!(
            (clamped - 0.5).abs() < 1e-3,
            "stream clamped tail {clamped}"
        );

        stream_muted.store(1, Ordering::Release);
        let _ = render_and_pop(&mut mixer);
        let muted = render_and_pop(&mut mixer);
        assert!(muted < 1e-3, "stream muted tail {muted}");
    }

    #[test]
    fn a_hot_block_is_clamped_to_full_scale() {
        use rm_dsp::types::DspConfig;

        // +12 dB of channel gain on a 0.5 signal gives ~2.0 linear at the
        // master pass; the final clamp must hold the output at 1.0. The config
        // map is passed to the mixer directly so the gain is applied.
        let mut cfg = DspConfig::default();
        cfg.gain_db = 12.0;

        let registry = Arc::new(SessionRegistry::new());
        let descriptor = crate::session::SessionDescriptor::from_com("guid-hot", 11, "Hot", "");
        let state = registry.insert(&descriptor, BusKind::Monitor);
        let hub = Arc::new(crate::mixer::CaptureHub::new());
        let producer = hub.register(state.session_id, 11, 4_096);
        producer.push_interleaved(&vec![0.5_f32; 8 * BLOCK_SAMPLES]);
        let dsp_configs = Arc::new(parking_lot::Mutex::new(std::collections::HashMap::new()));
        dsp_configs.lock().insert(state.session_id, cfg);
        let mut mixer = MonitorMixer::with_stream_state(
            Arc::clone(&registry),
            Arc::new(atomic_float::AtomicF32::new(1.0)),
            Arc::new(AtomicU32::new(0)),
            Arc::new(atomic_float::AtomicF32::new(1.0)),
            Arc::new(AtomicU32::new(0)),
            hub,
            None,
            dsp_configs,
            Arc::new(super::MasterMeters::default()),
        )
        .expect("mixer");

        let mut out = vec![0.0_f32; BLOCK_SAMPLES];
        for _ in 0..3 {
            mixer.render_block(&mut out, 480);
        }
        let tail = out[BLOCK_SAMPLES - 1].abs();
        assert!(
            (tail - 1.0).abs() < 1e-4,
            "hot block was not clamped: {tail}"
        );
        assert!(out.iter().all(|s| s.abs() <= 1.0 + 1e-6));
    }

    #[test]
    fn a_stream_block_does_not_reuse_the_previous_block() {
        use crate::mixer::STREAM_BLOCK_FRAMES;

        let (mut mixer, registry, _mv, _mm, _sv, _sm, consumer) =
            mixer_with_signal(BusKind::Stream, 0.5);
        let consumer = consumer.expect("stream consumer");
        let mut out = vec![0.0_f32; BLOCK_SAMPLES];
        mixer.render_block(&mut out, 480);
        let mut block = vec![0.0_f32; STREAM_BLOCK_FRAMES * 2];
        assert_eq!(consumer.pop_interleaved(&mut block), STREAM_BLOCK_FRAMES);
        assert!(block[STREAM_BLOCK_FRAMES * 2 - 1].abs() > 0.4);

        // Remove every session: the next Stream block must be fresh silence,
        // not the leftover contents of the previous block.
        for state in registry.snapshot() {
            registry.remove(state.session_id);
        }
        mixer.render_block(&mut out, 480);
        let mut silent = vec![1.0_f32; STREAM_BLOCK_FRAMES * 2];
        assert_eq!(consumer.pop_interleaved(&mut silent), STREAM_BLOCK_FRAMES);
        assert!(
            silent.iter().all(|s| *s == 0.0),
            "stale samples leaked into the next Stream block: {:?}",
            &silent[..4]
        );
    }

    #[test]
    fn exclusive_mode_suspends_every_other_channel_and_the_stream_bus() {
        use crate::exclusive::ExclusiveMode;
        use crate::mixer::{CaptureHub, StreamBlockQueue, STREAM_BLOCK_FRAMES};

        // Two healthy channels: one on each bus.
        let registry = Arc::new(SessionRegistry::new());
        let monitor_descriptor =
            crate::session::SessionDescriptor::from_com("guid-ex-m", 21, "Music", "");
        let stream_descriptor =
            crate::session::SessionDescriptor::from_com("guid-ex-s", 22, "Voice", "");
        let monitor_state = registry.insert(&monitor_descriptor, BusKind::Monitor);
        let stream_state = registry.insert(&stream_descriptor, BusKind::Stream);
        let hub = Arc::new(CaptureHub::new());
        let monitor_producer = hub.register(monitor_state.session_id, 21, 16_384);
        let stream_producer = hub.register(stream_state.session_id, 22, 16_384);
        monitor_producer.push_interleaved(&vec![0.5_f32; 8 * BLOCK_SAMPLES]);
        stream_producer.push_interleaved(&vec![0.25_f32; 8 * BLOCK_SAMPLES]);

        let (queue_producer, queue_consumer) = StreamBlockQueue::new().split();
        let exclusive = Arc::new(ExclusiveMode::new());
        let mut mixer = MonitorMixer::with_stream_state(
            Arc::clone(&registry),
            Arc::new(atomic_float::AtomicF32::new(1.0)),
            Arc::new(AtomicU32::new(0)),
            Arc::new(atomic_float::AtomicF32::new(1.0)),
            Arc::new(AtomicU32::new(0)),
            hub,
            Some(queue_producer),
            Arc::new(parking_lot::Mutex::new(std::collections::HashMap::new())),
            Arc::new(super::MasterMeters::default()),
        )
        .expect("mixer")
        .with_exclusive_mode(Arc::clone(&exclusive));

        // Pops every block queued so far and returns the tail of the last one.
        let mut last_stream_tail = |queue_consumer: &crate::mixer::CaptureConsumer| -> f32 {
            let mut block = vec![0.0_f32; STREAM_BLOCK_FRAMES * 2];
            let mut tail = 0.0_f32;
            while queue_consumer.available_frames() >= STREAM_BLOCK_FRAMES {
                assert_eq!(
                    queue_consumer.pop_interleaved(&mut block),
                    STREAM_BLOCK_FRAMES
                );
                tail = block[STREAM_BLOCK_FRAMES * 2 - 1].abs();
            }
            tail
        };
        let mut pump = |mixer: &mut MonitorMixer, out: &mut Vec<f32>, blocks: usize| -> f32 {
            for _ in 0..blocks {
                mixer.render_block(out, 480);
            }
            out[BLOCK_SAMPLES - 1].abs()
        };

        // Baseline: both channels sound on their buses.
        let mut out = vec![0.0_f32; BLOCK_SAMPLES];
        let baseline_monitor = pump(&mut mixer, &mut out, 2);
        assert!(
            (baseline_monitor - 0.5).abs() < 1e-3,
            "monitor baseline {baseline_monitor}"
        );
        let baseline_stream = last_stream_tail(&queue_consumer);
        assert!(
            (baseline_stream - 0.25).abs() < 1e-3,
            "stream baseline {baseline_stream}"
        );

        // Enter exclusive mode on the Stream-routed channel: it must play on
        // the Monitor Bus, the Monitor-routed channel must be silenced and the
        // Stream Bus block must be silent.
        assert!(exclusive.enter(stream_state.session_id, "Voice"));
        let tail = pump(&mut mixer, &mut out, 3);
        assert!((tail - 0.25).abs() < 1e-3, "exclusive monitor tail {tail}");
        let exclusive_stream = last_stream_tail(&queue_consumer);
        assert!(
            exclusive_stream == 0.0,
            "stream bus must be silent in exclusive mode, tail {exclusive_stream}"
        );
        // The suspended channel's meters drop to zero.
        assert_eq!(monitor_state.vu_peak_l.load(Ordering::Acquire), 0.0);
        assert_eq!(monitor_state.vu_peak_r.load(Ordering::Acquire), 0.0);
        // The owner's meters still move.
        assert!(stream_state.vu_peak_l.load(Ordering::Acquire) > 0.2);
        assert!(stream_state.clip_flag.load(Ordering::Acquire) == 0);

        // Leaving exclusive mode restores both buses on the next block.
        assert!(exclusive.leave());
        let restored_monitor = pump(&mut mixer, &mut out, 3);
        assert!(
            (restored_monitor - 0.5).abs() < 1e-3,
            "restored monitor {restored_monitor}"
        );
        let restored_stream = last_stream_tail(&queue_consumer);
        assert!(
            (restored_stream - 0.25).abs() < 1e-3,
            "restored stream {restored_stream}"
        );
    }

    #[test]
    fn exclusive_mode_pauses_the_soundboard() {
        use crate::exclusive::ExclusiveMode;
        use crate::soundboard::{encode_wav_pcm16, Soundboard, SoundboardPlayer};

        let registry = Arc::new(SessionRegistry::new());
        let descriptor = crate::session::SessionDescriptor::from_com("guid-ex-sb", 31, "Game", "");
        let state = registry.insert(&descriptor, BusKind::Monitor);
        let hub = Arc::new(crate::mixer::CaptureHub::new());
        let producer = hub.register(state.session_id, 31, 4_096);
        producer.push_interleaved(&vec![0.5_f32; 8 * BLOCK_SAMPLES]);

        let soundboard = Arc::new(Soundboard::new());
        let bytes = encode_wav_pcm16(&[0.5_f32; 8 * 480], 2);
        soundboard.register("beep", &bytes).expect("register clip");
        let player = SoundboardPlayer::new(Arc::clone(&soundboard));
        let exclusive = Arc::new(ExclusiveMode::new());

        let mut mixer = MonitorMixer::with_stream_state(
            Arc::clone(&registry),
            Arc::new(atomic_float::AtomicF32::new(1.0)),
            Arc::new(AtomicU32::new(0)),
            Arc::new(atomic_float::AtomicF32::new(1.0)),
            Arc::new(AtomicU32::new(0)),
            hub,
            None,
            Arc::new(parking_lot::Mutex::new(std::collections::HashMap::new())),
            Arc::new(super::MasterMeters::default()),
        )
        .expect("mixer")
        .with_soundboard(player)
        .with_exclusive_mode(Arc::clone(&exclusive));

        // With the owner active, a queued soundboard trigger must not sound.
        assert!(exclusive.toggle(state.session_id, "Game"));
        assert!(soundboard.trigger("beep", BusKind::Monitor, 1.0));
        let mut out = vec![0.0_f32; BLOCK_SAMPLES];
        for _ in 0..2 {
            mixer.render_block(&mut out, 480);
        }
        let tail = out[BLOCK_SAMPLES - 1].abs();
        // Only the owner's 0.5 channel is mixed; the 0.5 clip is paused.
        assert!(
            (tail - 0.5).abs() < 1e-3,
            "soundboard leaked through: {tail}"
        );
        assert_eq!(
            soundboard.active_voices(),
            0,
            "queued trigger consumed while paused?"
        );

        // Once exclusive mode ends, the queued clip is consumed and mixes on
        // top of the channel (0.5 + 0.5 = 1.0, clamped to full scale).
        assert!(exclusive.leave());
        assert!(soundboard.trigger("beep", BusKind::Monitor, 1.0));
        for _ in 0..2 {
            mixer.render_block(&mut out, 480);
        }
        let mixed = out[BLOCK_SAMPLES - 1].abs();
        assert!(
            (mixed - 1.0).abs() < 1e-3,
            "restored soundboard mix {mixed}"
        );
    }

    #[test]
    fn exclusive_suspension_clears_a_latched_clip_hold() {
        use crate::exclusive::ExclusiveMode;

        let registry = Arc::new(SessionRegistry::new());
        let owner = registry.insert(
            &crate::session::SessionDescriptor::from_com("guid-hold-owner", 61, "Game", ""),
            BusKind::Monitor,
        );
        let hot = registry.insert(
            &crate::session::SessionDescriptor::from_com("guid-hold-hot", 62, "Loud", ""),
            BusKind::Monitor,
        );
        let hub = Arc::new(crate::mixer::CaptureHub::new());
        let owner_producer = hub.register(owner.session_id, 61, 16_384);
        let hot_producer = hub.register(hot.session_id, 62, 16_384);
        owner_producer.push_interleaved(&vec![0.25_f32; 64 * BLOCK_SAMPLES]);
        // One clipping block followed by quiet blocks: the clip flag stays
        // latched by the 500 ms hold (50 blocks at 10 ms).
        hot_producer.push_interleaved(&vec![0.995_f32; BLOCK_SAMPLES]);
        for _ in 0..20 {
            hot_producer.push_interleaved(&vec![0.1_f32; BLOCK_SAMPLES]);
        }

        let exclusive = Arc::new(ExclusiveMode::new());
        let mut mixer = MonitorMixer::with_stream_state(
            Arc::clone(&registry),
            Arc::new(atomic_float::AtomicF32::new(1.0)),
            Arc::new(AtomicU32::new(0)),
            Arc::new(atomic_float::AtomicF32::new(1.0)),
            Arc::new(AtomicU32::new(0)),
            hub,
            None,
            Arc::new(parking_lot::Mutex::new(std::collections::HashMap::new())),
            Arc::new(super::MasterMeters::default()),
        )
        .expect("mixer")
        .with_exclusive_mode(Arc::clone(&exclusive));

        let mut out = vec![0.0_f32; BLOCK_SAMPLES];
        mixer.render_block(&mut out, 480);
        // The hot block latched the flag; the follow-up quiet block keeps it
        // via the hold window rather than the live peak.
        mixer.render_block(&mut out, 480);
        assert_eq!(
            hot.clip_flag.load(Ordering::Acquire),
            1,
            "clip flag should be held"
        );

        // Suspension zeroes the meters and drops the hold, so resuming with
        // quiet audio leaves the flag clear on the very first block.
        assert!(exclusive.enter(owner.session_id, "Game"));
        mixer.render_block(&mut out, 480);
        assert_eq!(
            hot.clip_flag.load(Ordering::Acquire),
            0,
            "suspension must clear the clip flag"
        );
        assert_eq!(hot.vu_peak_l.load(Ordering::Acquire), 0.0);

        assert!(exclusive.leave());
        mixer.render_block(&mut out, 480);
        assert_eq!(
            hot.clip_flag.load(Ordering::Acquire),
            0,
            "a stale clip hold survived exclusive suspension"
        );
    }

    #[test]
    fn suspended_channels_do_not_trigger_ducking_in_exclusive_mode() {
        use crate::exclusive::ExclusiveMode;
        use rm_dsp::types::DspConfig;

        // Channel A is a loud ducking trigger, channel B ducks while A sounds.
        let registry = Arc::new(SessionRegistry::new());
        let loud = registry.insert(
            &crate::session::SessionDescriptor::from_com("guid-duck-loud", 41, "Loud", ""),
            BusKind::Monitor,
        );
        let quiet = registry.insert(
            &crate::session::SessionDescriptor::from_com("guid-duck-quiet", 42, "Music", ""),
            BusKind::Monitor,
        );
        let hub = Arc::new(crate::mixer::CaptureHub::new());
        let loud_producer = hub.register(loud.session_id, 41, 16_384);
        let quiet_producer = hub.register(quiet.session_id, 42, 16_384);
        loud_producer.push_interleaved(&vec![0.8_f32; 64 * BLOCK_SAMPLES]);
        quiet_producer.push_interleaved(&vec![0.5_f32; 64 * BLOCK_SAMPLES]);

        let dsp_configs = Arc::new(parking_lot::Mutex::new(std::collections::HashMap::new()));
        let mut loud_cfg = DspConfig::default();
        loud_cfg.ducking_trigger = true;
        loud_cfg.ducking_threshold_db = -30.0;
        let mut quiet_cfg = DspConfig::default();
        quiet_cfg.ducking_target = true;
        quiet_cfg.ducking_reduction_db = -30.0;
        quiet_cfg.ducking_hold_ms = 200.0;
        quiet_cfg.ducking_attack_ms = 1.0;
        dsp_configs.lock().insert(loud.session_id, loud_cfg);
        dsp_configs.lock().insert(quiet.session_id, quiet_cfg);

        let exclusive = Arc::new(ExclusiveMode::new());
        let mut mixer = MonitorMixer::with_stream_state(
            Arc::clone(&registry),
            Arc::new(atomic_float::AtomicF32::new(1.0)),
            Arc::new(AtomicU32::new(0)),
            Arc::new(atomic_float::AtomicF32::new(1.0)),
            Arc::new(AtomicU32::new(0)),
            hub,
            None,
            dsp_configs,
            Arc::new(super::MasterMeters::default()),
        )
        .expect("mixer")
        .with_exclusive_mode(Arc::clone(&exclusive));

        let mut out = vec![0.0_f32; BLOCK_SAMPLES];
        let mut pump = |mixer: &mut MonitorMixer, blocks: usize| -> f32 {
            for _ in 0..blocks {
                mixer.render_block(&mut out, 480);
            }
            out[BLOCK_SAMPLES - 1].abs()
        };

        // Baseline: both channels are mixed (0.8 + 0.5), and the loud one
        // ducks the quiet one down to about 0.016 (-30 dB), so the tail sits
        // near 0.816 instead of clipping at 1.0.
        let ducked = pump(&mut mixer, 8);
        assert!(
            ducked > 0.7 && ducked < 0.9,
            "ducking did not engage: {ducked}"
        );

        // Exclusive mode on the quiet channel: the suspended loud channel must
        // not trigger ducking. The 200 ms hold from the baseline keeps the
        // target ducked for 20 blocks, so pump past it before asserting.
        assert!(exclusive.enter(quiet.session_id, "Music"));
        let isolated = pump(&mut mixer, 26);
        assert!(
            (isolated - 0.5).abs() < 1e-2,
            "suspended trigger still ducked the owner: {isolated}"
        );
        let _ = loud;
    }

    #[test]
    fn engine_handle_reaches_the_mixer_exclusive_mode() {
        use crate::exclusive::ExclusiveMode;
        use crate::mixer::CaptureHub;

        let engine = AudioEngine::new(AudioEngineConfig::default()).expect("engine");
        let mode = engine.exclusive_mode();
        // A single channel fed by a capture ring registered on the engine.
        let descriptor =
            crate::session::SessionDescriptor::from_com("guid-ex-handle", 51, "Spotify", "");
        let state = engine.registry().insert(&descriptor, BusKind::Monitor);
        let producer = engine.capture_hub().register(state.session_id, 51, 16_384);
        producer.push_interleaved(&vec![0.5_f32; 64 * BLOCK_SAMPLES]);

        let mut mixer = engine.build_mixer(None).expect("mixer");
        let mut out = vec![0.0_f32; BLOCK_SAMPLES];
        for _ in 0..2 {
            mixer.render_block(&mut out, 480);
        }
        // The channel passes through while the engine's own handle is inactive.
        assert!((out[BLOCK_SAMPLES - 1].abs() - 0.5).abs() < 1e-3);

        // Giving exclusive output to another session through the engine's own
        // handle suspends this channel: the mixer shares the handle, so it
        // observes the change without being rebuilt.
        assert!(mode.enter(crate::types::SessionId(9_999), "Game"));
        for _ in 0..3 {
            mixer.render_block(&mut out, 480);
        }
        assert!(
            out.iter().all(|s| s.abs() < 1e-4),
            "engine handle did not reach the mixer"
        );
        // The engine's own session is still the owner when it is named.
        assert!(mode.enter(state.session_id, "Spotify"));
        for _ in 0..3 {
            mixer.render_block(&mut out, 480);
        }
        assert!((out[BLOCK_SAMPLES - 1].abs() - 0.5).abs() < 1e-3);
        let _ = ExclusiveMode::new();
        let _ = CaptureHub::new();
    }

    #[cfg(feature = "clap-plugins")]
    #[test]
    fn engine_plugin_manager_reaches_the_mixer_channel_slot() {
        let engine = AudioEngine::new(AudioEngineConfig::default()).expect("engine");
        let manager = engine.plugin_manager();
        let descriptor =
            crate::session::SessionDescriptor::from_com("guid-plug-handle", 52, "Plugged", "");
        let state = engine.registry().insert(&descriptor, BusKind::Monitor);
        state.fader_volume.store(1.0, Ordering::Release);
        let producer = engine.capture_hub().register(state.session_id, 52, 16_384);
        producer.push_interleaved(&vec![0.5_f32; 64 * BLOCK_SAMPLES]);

        let mut mixer = engine.build_mixer(None).expect("mixer");
        let mut out = vec![0.0_f32; BLOCK_SAMPLES];
        for _ in 0..2 {
            mixer.render_block(&mut out, 480);
        }
        // No plugin selected: the channel renders dry and the slot is idle.
        assert!(!mixer.channel_plugin_active(state.session_id));
        assert!((out[BLOCK_SAMPLES - 1].abs() - 0.5).abs() < 1e-3);

        // Selecting a plugin through the engine's manager posts the load to
        // the channel's mailbox; the mixer drains it on its next block.
        manager
            .select(state.session_id, crate::plugins::NATIVE_GAIN_ID)
            .expect("select")
            .expect("descriptor");
        for _ in 0..2 {
            mixer.render_block(&mut out, 480);
        }
        assert!(mixer.channel_plugin_active(state.session_id));
        // The native gain-trim defaults to unity, so the level stays at 0.5.
        assert!((out[BLOCK_SAMPLES - 1].abs() - 0.5).abs() < 1e-3);

        // Bypassing through the manager stops the plugin on the same mailbox.
        assert!(manager.set_bypassed(state.session_id, true));
        mixer.render_block(&mut out, 480);
        assert!(!mixer.channel_plugin_active(state.session_id));

        // Clearing through the manager unloads it entirely.
        assert!(manager.set_bypassed(state.session_id, false));
        mixer.render_block(&mut out, 480);
        assert!(mixer.channel_plugin_active(state.session_id));
        assert!(manager.clear(state.session_id));
        mixer.render_block(&mut out, 480);
        assert!(!mixer.channel_plugin_active(state.session_id));

        // A mixer built without the manager and given one afterwards picks up
        // the slot on its next render (the processor already existed).
        let late_manager = Arc::new(crate::plugins::PluginManager::native());
        let mut late = MonitorMixer::new(
            Arc::clone(&engine.registry()),
            Arc::clone(&engine.master_volume()),
            Arc::clone(&engine.master_muted()),
        )
        .expect("late mixer")
        .with_plugin_manager(Arc::clone(&late_manager));
        let producer = engine.capture_hub().register(state.session_id, 53, 16_384);
        let _ = producer;
        let late_state =
            crate::session::SessionDescriptor::from_com("guid-plug-late", 53, "Late", "");
        let late_channel = engine.registry().insert(&late_state, BusKind::Monitor);
        let mut late_out = vec![0.0_f32; BLOCK_SAMPLES];
        // First render creates the processor (manager already attached).
        late.render_block(&mut late_out, 480);
        assert!(!late.channel_plugin_active(late_channel.session_id));
        late_manager
            .select(late_channel.session_id, crate::plugins::NATIVE_GAIN_ID)
            .expect("select")
            .expect("descriptor");
        late.render_block(&mut late_out, 480);
        assert!(late.channel_plugin_active(late_channel.session_id));

        // A channel with no plugin slot attached (built without the manager)
        // stays inactive.
        let bare = MonitorMixer::new(
            Arc::clone(&engine.registry()),
            Arc::clone(&engine.master_volume()),
            Arc::clone(&engine.master_muted()),
        )
        .expect("bare mixer");
        assert!(!bare.channel_plugin_active(state.session_id));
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

    #[test]
    fn default_device_change_restarts_the_render_client_unless_the_profile_pins_a_device() {
        // No pinned Monitor device: the engine re-opens the default endpoint.
        let engine = AudioEngine::new(AudioEngineConfig::default()).expect("engine");
        assert_eq!(engine.monitor_device(), "");
        assert!(!engine.render_restart_pending());

        assert!(engine.on_default_device_changed("speakers-b"));
        assert!(engine.render_restart_pending());
        // The Monitor Bus follows the system default, so no endpoint is stored.
        assert_eq!(engine.monitor_device(), "");
        // The same control is handed out to the mixer and to diagnostics.
        assert!(engine.output_control().restart_pending());

        // A profile that pins the Monitor Bus device wins over the system
        // default: nothing restarts.
        let mut config = AudioEngineConfig::default();
        config.monitor_device_id = "headset".to_owned();
        let pinned = AudioEngine::new(config).expect("engine");
        assert!(!pinned.on_default_device_changed("speakers-b"));
        assert!(!pinned.render_restart_pending());
        assert_eq!(pinned.monitor_device(), "headset");
    }

    #[test]
    fn set_monitor_device_switches_the_endpoint_and_restarts_once() {
        let engine = AudioEngine::new(AudioEngineConfig::default()).expect("engine");
        let before = engine.output_control().restart_generation();

        engine.set_monitor_device("headset");
        assert_eq!(engine.monitor_device(), "headset");
        assert!(engine.output_control().restart_generation() > before);
        // No render thread is running, so nothing has been re-opened yet.
        assert!(engine.render_restart_pending());
        assert_eq!(engine.render_client_open_count(), 0);

        // Selecting the endpoint that is already open is a no-op: no second
        // restart is requested and the number of opens does not move.
        let generation = engine.output_control().restart_generation();
        let opens = engine.render_client_open_count();
        engine.set_monitor_device("headset");
        assert_eq!(engine.output_control().restart_generation(), generation);
        assert_eq!(engine.render_client_open_count(), opens);

        // Back to the system default.
        engine.set_monitor_device("");
        assert_eq!(engine.monitor_device(), "");
        assert!(engine.render_restart_pending());
    }

    #[test]
    fn mixer_shares_the_engine_output_selection() {
        let engine = AudioEngine::new(AudioEngineConfig::default()).expect("engine");
        engine.set_monitor_device("headset");
        let mixer = engine.build_mixer(None).expect("mixer");
        assert_eq!(mixer.monitor_device_id(), "headset");
        // The mixer and the engine talk about the same restart control.
        assert!(Arc::ptr_eq(
            &mixer.output_control(),
            &engine.output_control()
        ));
        // A device change made through the engine handle is visible to the mix
        // that is already built: the selection is shared, not copied.
        engine.set_monitor_device("speakers");
        assert_eq!(mixer.monitor_device_id(), "speakers");
    }

    #[test]
    fn stream_device_can_be_set_before_and_after_start() {
        let mut config = AudioEngineConfig::default();
        config.stream_device_id = Some("  ".to_owned());
        let engine = AudioEngine::new(config).expect("engine");
        // Whitespace-only ids mean the virtual device.
        assert_eq!(engine.stream_device(), None);

        assert!(engine.set_stream_device(Some("stream-endpoint")));
        assert_eq!(engine.stream_device().as_deref(), Some("stream-endpoint"));
        assert!(!engine.set_stream_device(Some(" stream-endpoint ")));
        assert_eq!(engine.stream_device().as_deref(), Some("stream-endpoint"));

        // The stored device survives a start/stop cycle...
        engine.start().expect("start");
        engine.stop();
        assert_eq!(engine.stream_device().as_deref(), Some("stream-endpoint"));
        // ...and the engine can be started again.
        engine.start().expect("restart");
        assert!(engine.is_running());
        assert!(engine.set_stream_device(None));
        assert_eq!(engine.stream_device(), None);
        engine.stop();
        assert!(!engine.is_running());
    }

    #[test]
    fn stream_thread_gets_the_drift_resampler_only_with_a_separate_endpoint() {
        // Default configuration: the Stream Bus renders to the "RustMixer
        // Stream" virtual device, an endpoint of its own next to the default
        // Monitor endpoint, so its clock must be corrected.
        let engine = AudioEngine::new(AudioEngineConfig::default()).expect("engine");
        engine.start().expect("start");
        assert!(wait_until_drift_state(&engine, true));
        engine.stop();

        // Both buses pinned to the same endpoint: one clock, no correction.
        let mut config = AudioEngineConfig::default();
        config.monitor_device_id = "shared-endpoint".to_owned();
        config.stream_device_id = Some("shared-endpoint".to_owned());
        let shared = AudioEngine::new(config).expect("engine");
        shared.start().expect("start");
        assert!(wait_until_drift_state(&shared, false));
        shared.stop();

        // A dedicated Stream device makes the endpoints differ, which is the
        // §0.5/§1 condition for drift correction.
        let mut config = AudioEngineConfig::default();
        config.stream_device_id = Some("stream-endpoint".to_owned());
        let separate = AudioEngine::new(config).expect("engine");
        separate.start().expect("start");
        assert!(wait_until_drift_state(&separate, true));
        separate.stop();
    }

    #[test]
    fn monitor_device_change_redecides_stream_drift_correction_live() {
        let mut config = AudioEngineConfig::default();
        config.stream_device_id = Some("shared-endpoint".to_owned());
        let engine = AudioEngine::new(config).expect("engine");
        engine.start().expect("start");
        // The Monitor Bus is on the default endpoint, the Stream Bus elsewhere.
        assert!(wait_until_drift_state(&engine, true));

        // Pointing the Monitor Bus at the Stream endpoint leaves one clock:
        // the resampler is bypassed without restarting the Stream thread.
        let stream_thread_running = engine
            .stream_thread
            .lock()
            .as_ref()
            .map(|thread| thread.is_running());
        assert_eq!(stream_thread_running, Some(true));
        engine.set_monitor_device("shared-endpoint");
        assert!(wait_until_drift_state(&engine, false));
        assert!(!engine.stream_drift_corrected());

        // Moving the Monitor Bus elsewhere switches the correction back on.
        engine.set_monitor_device("headset");
        assert!(wait_until_drift_state(&engine, true));

        // The system default device changed as well: the Stream endpoint is
        // still a different one, so the correction stays on.
        assert!(engine.on_default_device_changed("speakers-b"));
        assert!(wait_until_drift_state(&engine, true));
        engine.stop();
    }

    #[test]
    fn stream_device_change_restarts_the_stream_thread_and_keeps_mixing() {
        let engine = AudioEngine::new(AudioEngineConfig::default()).expect("engine");
        let registry = engine.registry();
        let descriptor =
            crate::session::SessionDescriptor::from_com("guid-hot-stream", 53, "Game", "");
        let state = registry.insert(&descriptor, BusKind::Monitor);
        state.fader_volume.store(1.0, Ordering::Release);

        engine.start().expect("start");
        assert!(wait_until_drift_state(&engine, true));
        // On the virtual device the Stream Bus corrects its drift.
        assert!(engine.stream_drift_corrected());

        assert!(engine.set_stream_device(Some("usb-dac")));
        assert_eq!(engine.stream_device().as_deref(), Some("usb-dac"));
        assert!(engine.is_running());
        // The restarted thread still corrects drift against the Monitor
        // endpoint and the session is untouched by the switch.
        assert!(wait_until_drift_state(&engine, true));
        assert!(registry.get(state.session_id).is_some());
        assert!(engine
            .stream_thread
            .lock()
            .as_ref()
            .is_some_and(|thread| thread.is_running()));

        // The Monitor Bus stays up through all of it: the render loop was
        // never asked to restart by a Stream device change.
        assert!(!engine.render_restart_pending());
        engine.stop();
    }

    /// Polls [`AudioEngine::stream_drift_corrected`] for up to 2 s.
    ///
    /// The Stream thread records its state from its own thread, and a drift
    /// request is applied between two render blocks.
    fn wait_until_drift_state(engine: &AudioEngine, expected: bool) -> bool {
        for _ in 0..1_000 {
            if engine.stream_drift_corrected() == expected {
                return true;
            }
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        engine.stream_drift_corrected() == expected
    }
}
