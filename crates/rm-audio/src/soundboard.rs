//! Soundboard (Product 3, feature `soundboard`).
//!
//! The soundboard plays short WAV clips mixed into the Monitor Bus and/or the
//! Stream Bus, alongside the per-session channels. It is split into two halves,
//! mirroring the capture ring and the session registry:
//!
//! * [`Soundboard`] is the shared, thread-safe handle owned by the engine and
//!   used by the UI thread (and the IPC thread) to register clips and queue
//!   triggers. Triggers travel through a `bounded(64)` channel with `try_send`
//!   so a UI burst can never block (§3.1); the audio thread drains it with
//!   `try_recv`.
//! * [`SoundboardPlayer`] lives on the render thread only. On every render
//!   block it converts queued triggers into voices and mixes the active voices
//!   into the bus blocks *before* the master gain, so the bus fader and mute
//!   also control the soundboard.
//!
//! Only the internal format (§0.4) is accepted by the decoder: 48 kHz, mono or
//! stereo, 16-bit PCM or 32-bit IEEE float RIFF/WAVE. Anything else is rejected
//! with [`AudioError::Soundboard`], so a malformed file can never corrupt the
//! mix. Resampling is deliberately out of scope: the user converts clips to
//! 48 kHz (the format the engine already runs at).

use crate::error::AudioError;
use crate::mixer::STEREO_CHANNELS;
use crate::types::{BusKind, SAMPLE_RATE_HZ};
use crossbeam_channel::{bounded, Receiver, Sender, TrySendError};
use parking_lot::Mutex;
use std::collections::HashMap;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;

/// Sample rate every soundboard clip must use (the engine's internal rate).
pub const SOUNDBOARD_SAMPLE_RATE_HZ: u32 = SAMPLE_RATE_HZ;

/// Longest clip the decoder accepts, in stereo frames (60 s at 48 kHz).
pub const MAX_CLIP_FRAMES: usize = SOUNDBOARD_SAMPLE_RATE_HZ as usize * 60;

/// Number of queued triggers the audio thread can absorb before new triggers
/// are rejected (never blocked on, §3.1).
pub const SOUNDBOARD_QUEUE_DEPTH: usize = 64;

/// Maximum number of voices mixed at the same time on the render thread.
pub const MAX_ACTIVE_VOICES: usize = 16;

/// A decoded soundboard clip in the internal format: 48 kHz stereo interleaved
/// `f32` frames.
#[derive(Debug, Clone, PartialEq)]
pub struct SoundboardClip {
    /// Display title (the file stem the clip was registered under).
    pub name: String,
    /// Interleaved stereo samples (`samples.len() == frames * 2`).
    pub samples: Vec<f32>,
}

impl SoundboardClip {
    /// Number of stereo frames in the clip.
    #[must_use]
    pub fn frames(&self) -> usize {
        self.samples.len() / STEREO_CHANNELS
    }
}

/// One queued soundboard command (UI/IPC thread -> render thread).
#[derive(Debug, Clone, PartialEq)]
enum Command {
    /// Start playing `clip` on `bus` at `volume`.
    Trigger {
        /// Clip identifier (file stem).
        clip: String,
        /// Target bus.
        bus: BusKind,
        /// Linear playback volume, clamped to `0.0..=1.0`.
        volume: f32,
    },
    /// Stop every active voice immediately.
    StopAll,
}

/// Shared soundboard handle: clip bank + trigger queue + voice counter.
///
/// Cheap to clone behind an `Arc`; every method is safe to call from any
/// thread. The audio thread is the only consumer of the trigger queue.
pub struct Soundboard {
    /// Registered clips keyed by id.
    clips: Mutex<HashMap<String, Arc<SoundboardClip>>>,
    /// Producer half of the bounded trigger queue.
    triggers: Sender<Command>,
    /// Consumer half, taken by [`SoundboardPlayer::new`].
    receiver: Mutex<Option<Receiver<Command>>>,
    /// Number of voices currently sounding (written by the render thread).
    active_voices: AtomicU32,
}

impl std::fmt::Debug for Soundboard {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Soundboard")
            .field("clips", &self.clips.lock().len())
            .field("active_voices", &self.active_voices.load(Ordering::Acquire))
            .finish()
    }
}

impl Default for Soundboard {
    fn default() -> Self {
        Self::new()
    }
}

impl Soundboard {
    /// Creates an empty soundboard with a fresh trigger queue.
    #[must_use]
    pub fn new() -> Self {
        let (triggers, receiver) = bounded(SOUNDBOARD_QUEUE_DEPTH);
        Self {
            clips: Mutex::new(HashMap::new()),
            triggers,
            receiver: Mutex::new(Some(receiver)),
            active_voices: AtomicU32::new(0),
        }
    }

    /// Decodes `bytes` and registers the clip under `clip_id`.
    ///
    /// A clip with the same id is replaced. Returns the decoded frame count.
    ///
    /// # Errors
    ///
    /// Returns [`AudioError::Soundboard`] when `clip_id` is empty or the WAV
    /// data is malformed, not 48 kHz, or longer than [`MAX_CLIP_FRAMES`].
    pub fn register(&self, clip_id: &str, bytes: &[u8]) -> Result<usize, AudioError> {
        if clip_id.is_empty() {
            return Err(AudioError::Soundboard(
                "clip id must not be empty".to_owned(),
            ));
        }
        let mut clip = decode_wav(bytes)?;
        clip.name = clip_id.to_owned();
        let frames = clip.frames();
        self.clips.lock().insert(clip_id.to_owned(), Arc::new(clip));
        Ok(frames)
    }

    /// Removes the clip registered under `clip_id`.
    ///
    /// Returns `true` when a clip was removed.
    pub fn remove(&self, clip_id: &str) -> bool {
        self.clips.lock().remove(clip_id).is_some()
    }

    /// Returns the registered clip identifiers, sorted.
    #[must_use]
    pub fn clips(&self) -> Vec<String> {
        let mut ids: Vec<String> = self.clips.lock().keys().cloned().collect();
        ids.sort();
        ids
    }

    /// Returns `true` when a clip is registered under `clip_id`.
    #[must_use]
    pub fn contains(&self, clip_id: &str) -> bool {
        self.clips.lock().contains_key(clip_id)
    }

    /// Queues a trigger for `clip_id` on `bus` at `volume` (clamped to
    /// `0.0..=1.0`).
    ///
    /// Never blocks: returns `false` when the clip is unknown, `volume` is not
    /// finite, or the bounded trigger queue is full.
    pub fn trigger(&self, clip_id: &str, bus: BusKind, volume: f32) -> bool {
        if !self.clips.lock().contains_key(clip_id) || !volume.is_finite() {
            return false;
        }
        let command = Command::Trigger {
            clip: clip_id.to_owned(),
            bus,
            volume: volume.clamp(0.0, 1.0),
        };
        match self.triggers.try_send(command) {
            Ok(()) => true,
            Err(TrySendError::Full(_) | TrySendError::Disconnected(_)) => false,
        }
    }

    /// Queues an immediate stop of every active voice.
    ///
    /// Returns `false` when the queue is full (never blocks).
    pub fn stop_all(&self) -> bool {
        self.triggers.try_send(Command::StopAll).is_ok()
    }

    /// Returns the number of voices currently sounding.
    #[must_use]
    pub fn active_voices(&self) -> usize {
        usize::try_from(self.active_voices.load(Ordering::Acquire)).unwrap_or(0)
    }

    /// Takes the trigger receiver for the render thread (returns `None` when
    /// already taken).
    fn take_receiver(&self) -> Option<Receiver<Command>> {
        self.receiver.lock().take()
    }

    /// Publishes the render thread's active voice count.
    fn set_active_voices(&self, count: usize) {
        let count = u32::try_from(count).unwrap_or(u32::MAX);
        self.active_voices.store(count, Ordering::Release);
    }

    /// Looks up a registered clip.
    fn clip(&self, clip_id: &str) -> Option<Arc<SoundboardClip>> {
        self.clips.lock().get(clip_id).cloned()
    }
}

/// One sounding clip on the render thread.
#[derive(Debug, Clone)]
struct Voice {
    /// Samples of the clip being played.
    clip: Arc<SoundboardClip>,
    /// Next stereo frame to mix.
    position: usize,
    /// Bus the voice is mixed into.
    bus: BusKind,
    /// Linear volume applied to every sample.
    volume: f32,
}

impl Voice {
    /// Returns `true` when the voice has no frames left.
    fn finished(&self) -> bool {
        self.position >= self.clip.frames()
    }

    /// Mixes up to `frames` frames of this voice into `monitor` or `stream`.
    fn mix_into(&mut self, monitor: &mut [f32], stream: &mut [f32], frames: usize) {
        let target: &mut [f32] = match self.bus {
            BusKind::Monitor => monitor,
            BusKind::Stream => stream,
        };
        let sample_count = frames.saturating_mul(STEREO_CHANNELS).min(target.len());
        let start = self.position.saturating_mul(STEREO_CHANNELS);
        let remaining = self.clip.samples.len().saturating_sub(start);
        let count = sample_count.min(remaining);
        let Some(source) = self.clip.samples.get(start..start.saturating_add(count)) else {
            self.position = self.clip.frames();
            return;
        };
        for (dst, src) in target.iter_mut().zip(source.iter()) {
            *dst += *src * self.volume;
        }
        self.position = self.position.saturating_add(count / STEREO_CHANNELS);
    }
}

/// Render-thread half of the soundboard: receives queued triggers and mixes
/// active voices into the bus blocks.
pub struct SoundboardPlayer {
    /// Shared soundboard handle (clip lookup + voice counter).
    soundboard: Arc<Soundboard>,
    /// Consumer half of the trigger queue (`None` if another player took it).
    receiver: Option<Receiver<Command>>,
    /// Voices currently sounding.
    voices: Vec<Voice>,
}

impl std::fmt::Debug for SoundboardPlayer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SoundboardPlayer")
            .field("voices", &self.voices.len())
            .finish()
    }
}

impl SoundboardPlayer {
    /// Creates a player bound to `soundboard`.
    ///
    /// Only one player may own the trigger queue; a second one simply gets no
    /// commands (it still mixes nothing).
    #[must_use]
    pub fn new(soundboard: Arc<Soundboard>) -> Self {
        let receiver = soundboard.take_receiver();
        Self {
            soundboard,
            receiver,
            voices: Vec::new(),
        }
    }

    /// Returns the number of active voices.
    #[must_use]
    pub fn active_voices(&self) -> usize {
        self.voices.len()
    }

    /// Drains up to [`SOUNDBOARD_QUEUE_DEPTH`] queued commands and updates the
    /// voice list (dropping finished voices).
    ///
    /// `frames` is the render block size; voices that finished during this
    /// block are removed before the next one.
    pub fn drain_commands(&mut self, frames: usize) {
        let _ = frames;
        let mut pending: Vec<Command> = Vec::new();
        if let Some(receiver) = &self.receiver {
            for _ in 0..SOUNDBOARD_QUEUE_DEPTH {
                let Ok(command) = receiver.try_recv() else {
                    break;
                };
                pending.push(command);
            }
        }
        for command in pending {
            match command {
                Command::StopAll => self.voices.clear(),
                Command::Trigger { clip, bus, volume } => {
                    self.start_voice(&clip, bus, volume);
                },
            }
        }
        self.voices.retain(|voice| !voice.finished());
        self.soundboard.set_active_voices(self.voices.len());
    }

    /// Starts one voice, replacing the oldest when [`MAX_ACTIVE_VOICES`] is
    /// already sounding.
    fn start_voice(&mut self, clip_id: &str, bus: BusKind, volume: f32) {
        let Some(clip) = self.soundboard.clip(clip_id) else {
            return;
        };
        if self.voices.len() >= MAX_ACTIVE_VOICES {
            self.voices.remove(0);
        }
        self.voices.push(Voice {
            clip,
            position: 0,
            bus,
            volume,
        });
    }

    /// Drains pending commands and mixes every active voice into the Monitor
    /// and Stream blocks (before the master gain).
    pub fn mix(&mut self, monitor: &mut [f32], stream: &mut [f32], frames: usize) {
        self.drain_commands(frames);
        for voice in &mut self.voices {
            voice.mix_into(monitor, stream, frames);
        }
        self.voices.retain(|voice| !voice.finished());
        self.soundboard.set_active_voices(self.voices.len());
    }
}

/// Decodes a 48 kHz mono/stereo 16-bit PCM or 32-bit float RIFF/WAVE buffer
/// into interleaved stereo `f32` samples at the internal format.
///
/// # Errors
///
/// Returns [`AudioError::Soundboard`] when the buffer is not a RIFF/WAVE file,
/// lacks a `fmt ` or `data` chunk, uses another format tag, bit depth, channel
/// count or sample rate, or exceeds [`MAX_CLIP_FRAMES`].
pub fn decode_wav(bytes: &[u8]) -> Result<SoundboardClip, AudioError> {
    if bytes.len() < 12 || &bytes[0..4] != b"RIFF" || &bytes[8..12] != b"WAVE" {
        return Err(AudioError::Soundboard("not a RIFF/WAVE file".to_owned()));
    }

    let mut format: Option<WavFormat> = None;
    let mut data: Option<&[u8]> = None;
    let mut offset = 12_usize;
    while offset.saturating_add(8) <= bytes.len() {
        let Some(header) = bytes.get(offset..offset.saturating_add(8)) else {
            break;
        };
        let Some(id) = header.get(0..4) else {
            break;
        };
        let Some(size_bytes) = header.get(4..8) else {
            break;
        };
        let Some(size_array) = <[u8; 4]>::try_from(size_bytes).ok() else {
            break;
        };
        let size = u32::from_le_bytes(size_array) as usize;
        let body_start = offset.saturating_add(8);
        let body_end = body_start.saturating_add(size).min(bytes.len());
        let body = bytes.get(body_start..body_end).unwrap_or(&[]);
        match id {
            b"fmt " => format = Some(parse_fmt(body)?),
            b"data" => data = Some(body),
            _ => {},
        }
        // Chunks are word-aligned: an odd size is followed by one pad byte.
        offset = body_start.saturating_add(size).saturating_add(size % 2);
        if size == 0 {
            offset = offset.max(body_start);
        }
        if body_end >= bytes.len() {
            break;
        }
    }

    let format = format.ok_or_else(|| AudioError::Soundboard("missing 'fmt ' chunk".to_owned()))?;
    let data = data.ok_or_else(|| AudioError::Soundboard("missing 'data' chunk".to_owned()))?;
    format.decode(data)
}

/// Parsed `fmt ` chunk of a WAV file.
#[derive(Debug, Clone, Copy)]
struct WavFormat {
    /// WAVE format tag (`1` = PCM, `3` = IEEE float).
    tag: u16,
    /// Channel count (`1` or `2`).
    channels: u16,
    /// Sample rate in Hz (must be 48 000).
    // §6.2 exception: parsed and range-checked for validation only; the
    // decoder always renders at 48 kHz, so the field is never read back.
    #[allow(dead_code)]
    sample_rate: u32,
    /// Bits per sample (`16` for PCM, `32` for float).
    bits: u16,
}

/// Parses the `fmt ` chunk body.
fn parse_fmt(body: &[u8]) -> Result<WavFormat, AudioError> {
    if body.len() < 16 {
        return Err(AudioError::Soundboard("truncated 'fmt ' chunk".to_owned()));
    }
    let tag = u16::from_le_bytes([body[0], body[1]]);
    let channels = u16::from_le_bytes([body[2], body[3]]);
    let sample_rate = u32::from_le_bytes([body[4], body[5], body[6], body[7]]);
    let bits = u16::from_le_bytes([body[14], body[15]]);
    if tag != 1 && tag != 3 {
        return Err(AudioError::Soundboard(format!(
            "unsupported WAV format tag {tag} (expected PCM or IEEE float)"
        )));
    }
    if channels != 1 && channels != 2 {
        return Err(AudioError::Soundboard(format!(
            "unsupported channel count {channels} (expected mono or stereo)"
        )));
    }
    if sample_rate != SOUNDBOARD_SAMPLE_RATE_HZ {
        return Err(AudioError::Soundboard(format!(
            "unsupported sample rate {sample_rate} Hz (expected {SOUNDBOARD_SAMPLE_RATE_HZ})"
        )));
    }
    let expected_bits = if tag == 1 { 16 } else { 32 };
    if bits != expected_bits {
        return Err(AudioError::Soundboard(format!(
            "unsupported bit depth {bits} for format tag {tag} (expected {expected_bits})"
        )));
    }
    Ok(WavFormat {
        tag,
        channels,
        sample_rate,
        bits,
    })
}

impl WavFormat {
    /// Decodes the `data` chunk into stereo `f32` frames.
    fn decode(self, data: &[u8]) -> Result<SoundboardClip, AudioError> {
        let bytes_per_sample = usize::from(self.bits / 8);
        let frame_bytes = bytes_per_sample
            .checked_mul(usize::from(self.channels))
            .ok_or_else(|| AudioError::Soundboard("frame size overflow".to_owned()))?;
        if frame_bytes == 0 {
            return Err(AudioError::Soundboard("zero frame size".to_owned()));
        }
        let frames = data.len() / frame_bytes;
        if frames > MAX_CLIP_FRAMES {
            return Err(AudioError::Soundboard(format!(
                "clip has {frames} frames (maximum {MAX_CLIP_FRAMES})"
            )));
        }
        let mut samples = Vec::with_capacity(frames.saturating_mul(STEREO_CHANNELS));
        for frame in data.chunks_exact(frame_bytes) {
            let left = self.sample_at(frame, 0);
            let right = if self.channels == 2 {
                self.sample_at(frame, 1)
            } else {
                left
            };
            samples.push(left);
            samples.push(right);
        }
        Ok(SoundboardClip {
            name: String::new(),
            samples,
        })
    }

    /// Decodes the `index`-th sample of one frame.
    fn sample_at(self, frame: &[u8], index: usize) -> f32 {
        let bytes_per_sample = usize::from(self.bits / 8);
        let start = index.saturating_mul(bytes_per_sample);
        let Some(slice) = frame.get(start..start.saturating_add(bytes_per_sample)) else {
            return 0.0;
        };
        let raw = if self.tag == 1 {
            f32::from(i16::from_le_bytes([slice[0], slice[1]])) / 32_768.0
        } else {
            f32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]])
        };
        if raw.is_finite() {
            raw.clamp(-1.0, 1.0)
        } else {
            0.0
        }
    }
}

/// Builds a 48 kHz stereo 16-bit PCM WAV buffer from linear `f32` samples
/// (mono or stereo interleaved). Exposed for tests and diagnostics; the UI
/// never writes clips.
#[must_use]
pub fn encode_wav_pcm16(samples: &[f32], channels: u16) -> Vec<u8> {
    let channels = channels.clamp(1, 2);
    let frames = samples.len() / usize::from(channels);
    let data_len = frames
        .saturating_mul(usize::from(channels))
        .saturating_mul(2);
    let mut out = Vec::with_capacity(44_usize.saturating_add(data_len));
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(
        &u32::try_from(36_usize.saturating_add(data_len))
            .unwrap_or(u32::MAX)
            .to_le_bytes(),
    );
    out.extend_from_slice(b"WAVE");
    out.extend_from_slice(b"fmt ");
    out.extend_from_slice(&16_u32.to_le_bytes());
    out.extend_from_slice(&1_u16.to_le_bytes());
    out.extend_from_slice(&channels.to_le_bytes());
    out.extend_from_slice(&SOUNDBOARD_SAMPLE_RATE_HZ.to_le_bytes());
    let byte_rate = SOUNDBOARD_SAMPLE_RATE_HZ
        .saturating_mul(u32::from(channels))
        .saturating_mul(2);
    out.extend_from_slice(&byte_rate.to_le_bytes());
    out.extend_from_slice(&(channels.saturating_mul(2)).to_le_bytes());
    out.extend_from_slice(&16_u16.to_le_bytes());
    out.extend_from_slice(b"data");
    out.extend_from_slice(&u32::try_from(data_len).unwrap_or(u32::MAX).to_le_bytes());
    for sample in samples {
        let clamped = sample.clamp(-1.0, 1.0);
        let scaled = (clamped * 32_767.0).round();
        let value = if scaled.is_finite() {
            #[allow(clippy::cast_possible_truncation)]
            let value = scaled as i16;
            value
        } else {
            0
        };
        out.extend_from_slice(&value.to_le_bytes());
    }
    out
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
        decode_wav, encode_wav_pcm16, Soundboard, SoundboardClip, SoundboardPlayer,
        MAX_ACTIVE_VOICES, MAX_CLIP_FRAMES, SOUNDBOARD_QUEUE_DEPTH, SOUNDBOARD_SAMPLE_RATE_HZ,
    };
    use crate::types::BusKind;
    use std::sync::Arc;

    /// Builds a WAV with the canonical header and the given raw data chunk.
    fn wav_bytes(tag: u16, channels: u16, rate: u32, bits: u16, data: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(b"RIFF");
        out.extend_from_slice(&(36_u32 + data.len() as u32).to_le_bytes());
        out.extend_from_slice(b"WAVE");
        out.extend_from_slice(b"fmt ");
        out.extend_from_slice(&16_u32.to_le_bytes());
        out.extend_from_slice(&tag.to_le_bytes());
        out.extend_from_slice(&channels.to_le_bytes());
        out.extend_from_slice(&rate.to_le_bytes());
        out.extend_from_slice(&(rate * u32::from(channels) * u32::from(bits / 8)).to_le_bytes());
        out.extend_from_slice(&(channels * (bits / 8)).to_le_bytes());
        out.extend_from_slice(&bits.to_le_bytes());
        out.extend_from_slice(b"data");
        out.extend_from_slice(&(data.len() as u32).to_le_bytes());
        out.extend_from_slice(data);
        out
    }

    #[test]
    fn decodes_16_bit_stereo_pcm_at_48k() {
        let samples = [0.5_f32, -0.5, 0.25, -0.25];
        let bytes = encode_wav_pcm16(&samples, 2);
        let clip = decode_wav(&bytes).expect("decode");
        assert_eq!(clip.frames(), 2);
        assert_eq!(clip.samples.len(), 4);
        assert!((clip.samples[0] - 0.5).abs() < 1e-3);
        assert!((clip.samples[1] + 0.5).abs() < 1e-3);
        assert!((clip.samples[2] - 0.25).abs() < 1e-3);
        assert!((clip.samples[3] + 0.25).abs() < 1e-3);
    }

    #[test]
    fn decodes_mono_pcm_by_duplicating_to_both_channels() {
        let samples = [0.5_f32, -0.25];
        let bytes = encode_wav_pcm16(&samples, 1);
        let clip = decode_wav(&bytes).expect("decode");
        assert_eq!(clip.frames(), 2);
        assert!((clip.samples[0] - clip.samples[1]).abs() < 1e-6);
        assert!((clip.samples[2] - clip.samples[3]).abs() < 1e-6);
        assert!((clip.samples[0] - 0.5).abs() < 1e-3);
        assert!((clip.samples[2] + 0.25).abs() < 1e-3);
    }

    #[test]
    fn decodes_32_bit_float_pcm_and_clamps_out_of_range_values() {
        let mut data = Vec::new();
        for sample in [0.75_f32, -0.75, 1.5, -2.0, f32::NAN, 0.0] {
            data.extend_from_slice(&sample.to_le_bytes());
        }
        let bytes = wav_bytes(3, 2, SOUNDBOARD_SAMPLE_RATE_HZ, 32, &data);
        let clip = decode_wav(&bytes).expect("decode");
        assert_eq!(clip.frames(), 3);
        assert!((clip.samples[0] - 0.75).abs() < 1e-6);
        assert!((clip.samples[1] + 0.75).abs() < 1e-6);
        assert_eq!(clip.samples[2], 1.0);
        assert_eq!(clip.samples[3], -1.0);
        assert_eq!(clip.samples[4], 0.0);
    }

    #[test]
    fn rejects_malformed_and_unsupported_wav_files() {
        assert!(matches!(
            decode_wav(b"not a wav"),
            Err(crate::AudioError::Soundboard(_))
        ));
        let mut wrong_rate = wav_bytes(1, 2, 44_100, 16, &[0_u8; 8]);
        assert!(decode_wav(&wrong_rate)
            .unwrap_err()
            .to_string()
            .contains("44100"));
        wrong_rate = wav_bytes(1, 2, 48_000, 16, &[0_u8; 8]);
        let mut bad_tag = wrong_rate.clone();
        bad_tag[20] = 2;
        bad_tag[21] = 0;
        assert!(decode_wav(&bad_tag).is_err());
        // An unknown format tag is rejected even when the bit depth would be
        // consistent with a float stream.
        let unknown_tag = wav_bytes(2, 2, 48_000, 32, &[0_u8; 8]);
        assert!(decode_wav(&unknown_tag)
            .expect_err("unknown tag")
            .to_string()
            .contains("format tag"));
        let mut bad_channels = wav_bytes(1, 6, 48_000, 16, &[0_u8; 12]);
        assert!(decode_wav(&bad_channels).is_err());
        bad_channels[22] = 1;
        bad_channels[23] = 0;
        assert!(decode_wav(&bad_channels).is_ok());
        let bad_bits = wav_bytes(1, 2, 48_000, 24, &[0_u8; 6]);
        assert!(decode_wav(&bad_bits).is_err());
        let truncated_fmt = b"RIFF\x24\x00\x00\x00WAVEfmt \x04\x00\x00\x00\x01\x00\x02\x00";
        assert!(decode_wav(truncated_fmt).is_err());
        // A RIFF/WAVE without a data chunk fails too.
        let mut no_data = wav_bytes(1, 2, 48_000, 16, &[]);
        let clip = decode_wav(&no_data).expect("empty data chunk is a valid empty clip");
        assert_eq!(clip.frames(), 0);
        no_data.truncate(36);
        assert!(decode_wav(&no_data).is_err());
    }

    #[test]
    fn rejects_clips_longer_than_the_60_second_cap() {
        // One frame past the cap: 48001 stereo frames = 192004 bytes.
        let frames = MAX_CLIP_FRAMES + 1;
        let mut data = vec![0_u8; frames * 4];
        data[0] = 1;
        let bytes = wav_bytes(1, 2, 48_000, 16, &data);
        let error = decode_wav(&bytes).expect_err("too long");
        assert!(error.to_string().contains("maximum"));
        assert_eq!(SOUNDBOARD_SAMPLE_RATE_HZ, 48_000);
        assert_eq!(MAX_CLIP_FRAMES, 2_880_000, "60 s at 48 kHz");
    }

    #[test]
    fn register_list_remove_and_lookup() {
        let sb = Soundboard::new();
        assert!(sb.clips().is_empty());
        let bytes = encode_wav_pcm16(&[0.5, 0.5, 0.5, 0.5], 2);
        assert_eq!(sb.register("airhorn", &bytes).expect("register"), 2);
        assert_eq!(sb.register("applause", &bytes).expect("register"), 2);
        assert_eq!(
            sb.clips(),
            vec!["airhorn".to_owned(), "applause".to_owned()]
        );
        assert!(sb.contains("airhorn"));
        assert!(!sb.contains("nope"));
        assert!(sb.remove("airhorn"));
        assert!(!sb.remove("airhorn"));
        assert_eq!(sb.clips(), vec!["applause".to_owned()]);

        assert!(matches!(
            sb.register("", &bytes),
            Err(crate::AudioError::Soundboard(_))
        ));
        assert!(matches!(
            sb.register("broken", b"xx"),
            Err(crate::AudioError::Soundboard(_))
        ));
        assert!(!sb.contains("broken"));
    }

    #[test]
    fn trigger_requires_a_known_clip_and_a_finite_volume() {
        let sb = Arc::new(Soundboard::new());
        let _player = SoundboardPlayer::new(Arc::clone(&sb));
        let bytes = encode_wav_pcm16(&[0.5, 0.5], 2);
        sb.register("airhorn", &bytes).expect("register");
        assert!(!sb.trigger("missing", BusKind::Monitor, 1.0));
        assert!(!sb.trigger("airhorn", BusKind::Monitor, f32::NAN));
        assert!(sb.trigger("airhorn", BusKind::Monitor, 1.0));
    }

    #[test]
    fn trigger_queue_is_bounded_and_never_blocks() {
        let sb = Soundboard::new();
        let bytes = encode_wav_pcm16(&[0.5, 0.5], 2);
        sb.register("airhorn", &bytes).expect("register");
        // No player consumes the queue: the first 64 triggers fit, the next
        // one must be rejected instead of blocking.
        assert_eq!(SOUNDBOARD_QUEUE_DEPTH, 64);
        for _ in 0..64 {
            assert!(sb.trigger("airhorn", BusKind::Monitor, 1.0));
        }
        assert!(!sb.trigger("airhorn", BusKind::Monitor, 1.0));
        assert!(!sb.stop_all());
    }

    #[test]
    fn player_mixes_a_triggered_clip_into_the_requested_bus_only() {
        let sb = Arc::new(Soundboard::new());
        let mut player = SoundboardPlayer::new(Arc::clone(&sb));
        // 3 stereo frames of a constant 0.5.
        let bytes = encode_wav_pcm16(&[0.5_f32; 6], 2);
        sb.register("beep", &bytes).expect("register");
        assert!(sb.trigger("beep", BusKind::Stream, 0.8));

        let mut monitor = vec![0.0_f32; 16];
        let mut stream = vec![0.0_f32; 16];
        player.mix(&mut monitor, &mut stream, 4);
        assert!(monitor.iter().all(|s| *s == 0.0), "monitor untouched");
        // 3 frames of 0.5 at volume 0.8 -> 0.4 on the first 6 stream samples.
        for sample in &stream[0..6] {
            assert!((sample - 0.4).abs() < 2e-3, "sample {sample}");
        }
        assert!(stream[6..].iter().all(|s| *s == 0.0));
        // The clip finished inside the first block.
        assert_eq!(sb.active_voices(), 0);
        assert_eq!(player.active_voices(), 0);

        // Second block: nothing left to play.
        let mut monitor = vec![0.0_f32; 16];
        let mut stream = vec![0.0_f32; 16];
        player.mix(&mut monitor, &mut stream, 4);
        assert!(stream.iter().all(|s| *s == 0.0));
    }

    #[test]
    fn player_spans_a_clip_across_blocks_and_reports_active_voices() {
        let sb = Arc::new(Soundboard::new());
        let mut player = SoundboardPlayer::new(Arc::clone(&sb));
        // 6 frames at 0.5 on the Monitor Bus.
        let bytes = encode_wav_pcm16(&[0.5_f32; 12], 2);
        sb.register("long", &bytes).expect("register");
        assert!(sb.trigger("long", BusKind::Monitor, 1.0));
        assert_eq!(sb.active_voices(), 0, "not mixed yet");

        let mut monitor = vec![0.0_f32; 8];
        let mut stream = vec![0.0_f32; 8];
        // Block 1: 4 frames -> 6 frames left (2 remaining).
        player.mix(&mut monitor, &mut stream, 4);
        assert_eq!(player.active_voices(), 1);
        assert_eq!(sb.active_voices(), 1);
        for sample in &monitor[0..8] {
            assert!((*sample - 0.5).abs() < 2e-3);
        }
        // Block 2: 2 more frames are mixed and the voice finishes.
        monitor.fill(0.0);
        player.mix(&mut monitor, &mut stream, 4);
        assert!((monitor[0] - 0.5).abs() < 2e-3);
        assert!((monitor[3] - 0.5).abs() < 2e-3);
        assert_eq!(monitor[4], 0.0);
        assert_eq!(player.active_voices(), 0);
        assert_eq!(sb.active_voices(), 0);
    }

    #[test]
    fn stop_all_silences_every_voice_and_volume_is_clamped() {
        let sb = Arc::new(Soundboard::new());
        let mut player = SoundboardPlayer::new(Arc::clone(&sb));
        let bytes = encode_wav_pcm16(&[0.5_f32; 200], 2);
        sb.register("loop", &bytes).expect("register");
        assert!(sb.trigger("loop", BusKind::Monitor, 10.0));
        let mut monitor = vec![0.0_f32; 8];
        let mut stream = vec![0.0_f32; 8];
        player.mix(&mut monitor, &mut stream, 4);
        // Volume 10.0 was clamped to 1.0, so the sample is 0.5, not 5.0.
        assert!((monitor[0] - 0.5).abs() < 2e-3);
        assert_eq!(player.active_voices(), 1);

        assert!(sb.stop_all());
        monitor.fill(0.0);
        player.mix(&mut monitor, &mut stream, 4);
        assert!(monitor.iter().all(|s| *s == 0.0), "stop_all cleared voices");
        assert_eq!(player.active_voices(), 0);
        assert_eq!(sb.active_voices(), 0);
    }

    #[test]
    fn active_voice_count_is_capped() {
        let sb = Arc::new(Soundboard::new());
        let mut player = SoundboardPlayer::new(Arc::clone(&sb));
        let bytes = encode_wav_pcm16(&[0.25_f32; 400], 2);
        sb.register("pad", &bytes).expect("register");
        for _ in 0..(MAX_ACTIVE_VOICES + 4) {
            assert!(sb.trigger("pad", BusKind::Monitor, 1.0));
            let mut monitor = vec![0.0_f32; 8];
            let mut stream = vec![0.0_f32; 8];
            player.mix(&mut monitor, &mut stream, 4);
        }
        assert_eq!(player.active_voices(), MAX_ACTIVE_VOICES);
        assert_eq!(sb.active_voices(), MAX_ACTIVE_VOICES);
    }

    #[test]
    fn a_second_player_gets_no_commands_and_clip_frames_match_samples() {
        let sb = Arc::new(Soundboard::new());
        // The first player owns the trigger queue; the second one never sees
        // a command while the first is alive.
        let _first = SoundboardPlayer::new(Arc::clone(&sb));
        let mut second = SoundboardPlayer::new(Arc::clone(&sb));
        let bytes = encode_wav_pcm16(&[0.5_f32; 10], 2);
        sb.register("beep", &bytes).expect("register");
        assert!(sb.trigger("beep", BusKind::Monitor, 1.0));
        let mut monitor = vec![0.0_f32; 8];
        let mut stream = vec![0.0_f32; 8];
        second.mix(&mut monitor, &mut stream, 4);
        assert!(monitor.iter().all(|s| *s == 0.0));
        assert_eq!(second.active_voices(), 0);

        let clip = SoundboardClip {
            name: "x".to_owned(),
            samples: vec![0.0; 6],
        };
        assert_eq!(clip.frames(), 3);
    }
}
