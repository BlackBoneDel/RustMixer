//! Diagnostic WAV recorder (`diagnostics` feature, §3.1 `AudioEngineConfig`).
//!
//! `AudioEngineConfig::diagnostic_wav` / `diagnostic_path` ask the engine to
//! write the Monitor and Stream bus output to 48 kHz / 16-bit PCM WAV files so
//! a bug report can include the exact audio the mixer produced. Recording is
//! **off by default** and only active when the `diagnostics` feature is
//! compiled in; without the feature the engine logs one warning and keeps
//! running.
//!
//! Real-time rules (§0.5): the audio thread never touches the filesystem. It
//! only appends samples to an in-memory chunk and hands the completed chunk to
//! a bounded channel (`try_send`); if the writer falls behind, the chunk is
//! dropped and the drop count grows. A dedicated writer thread (`rm-audio-diag`)
//! encodes each chunk with the same [`crate::soundboard::encode_wav_pcm16`]
//! encoder the soundboard uses and writes `monitor-000001.wav`,
//! `stream-000001.wav`, ... into the configured directory.

use crate::types::{CHANNELS, SAMPLE_RATE_HZ};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

/// File-name prefix of the Monitor Bus recording.
pub const MONITOR_PREFIX: &str = "monitor";

/// File-name prefix of the Stream Bus recording.
pub const STREAM_PREFIX: &str = "stream";

/// Samples per chunk: one second of stereo 48 kHz audio (`48 000 * 2`).
pub const CHUNK_SAMPLES: usize = (SAMPLE_RATE_HZ as usize) * (CHANNELS as usize);

/// Capacity of the chunk queue between the audio thread and the writer.
pub const CHUNK_QUEUE_CAPACITY: usize = 8;

/// Handles of one recording session; cheap to clone into the mixer.
pub struct DiagnosticRecorder {
    /// One recorder per bus: Monitor and Stream.
    monitor: BusRecorder,
    /// Stream Bus recorder.
    stream: BusRecorder,
    /// Enable flag shared with the engine so recording can be turned off at
    /// runtime without recreating the mixer.
    enabled: Arc<std::sync::atomic::AtomicU32>,
}

impl DiagnosticRecorder {
    /// Creates the recorder and its writer thread.
    ///
    /// # Errors
    ///
    /// Returns the I/O error when `directory` cannot be created or the writer
    /// thread cannot be spawned. The engine degrades to no recording and keeps
    /// running (§4.5).
    pub fn new(directory: &Path) -> Result<Self, std::io::Error> {
        std::fs::create_dir_all(directory)?;
        let monitor = BusRecorder::spawn(directory, MONITOR_PREFIX)?;
        let stream = BusRecorder::spawn(directory, STREAM_PREFIX)?;
        Ok(Self {
            monitor,
            stream,
            enabled: Arc::new(std::sync::atomic::AtomicU32::new(1)),
        })
    }

    /// Shared enable flag (1 = recording, 0 = paused).
    #[must_use]
    pub fn enabled_flag(&self) -> Arc<std::sync::atomic::AtomicU32> {
        Arc::clone(&self.enabled)
    }

    /// Records one Monitor Bus block (interleaved stereo `f32`).
    pub fn push_monitor(&mut self, block: &[f32]) {
        if self.enabled.load(Ordering::Acquire) != 0 {
            self.monitor.push(block);
        }
    }

    /// Records one Stream Bus block (interleaved stereo `f32`).
    pub fn push_stream(&mut self, block: &[f32]) {
        if self.enabled.load(Ordering::Acquire) != 0 {
            self.stream.push(block);
        }
    }

    /// Writes the partially filled chunks and stops the writer threads.
    pub fn finish(mut self) {
        self.monitor.finish();
        self.stream.finish();
    }

    /// Number of chunks dropped because the writer could not keep up.
    #[must_use]
    pub fn dropped_chunks(&self) -> u64 {
        self.monitor.dropped() + self.stream.dropped()
    }
}

/// Failure counter shared with the drop side.
#[derive(Debug, Default)]
struct DropCounter {
    /// Dropped chunks.
    dropped: AtomicU64,
}

/// One bus recorder: in-memory chunk accumulator plus a writer thread.
struct BusRecorder {
    /// Completed sample buffer for the current chunk.
    buffer: Vec<f32>,
    /// Queue to the writer thread.
    sender: Option<crossbeam_channel::Sender<Chunk>>,
    /// Join handle of the writer thread, taken once by [`BusRecorder::finish`].
    /// Behind a mutex so the recorder is `Sync` inside the mixer (§3.1: the
    /// engine shares the mix between render-client restarts); the render
    /// thread never takes it while recording.
    handle: std::sync::Mutex<Option<std::thread::JoinHandle<()>>>,
    /// Chunks dropped because the queue was full.
    dropped: Arc<DropCounter>,
    /// Samples dropped since the last chunk boundary (tail of a partial push).
    carry: Vec<f32>,
}

/// One encoded chunk travelling to the writer thread.
struct Chunk {
    /// Interleaved stereo samples of the chunk.
    samples: Vec<f32>,
    /// `true` when this is the final (partial) chunk.
    last: bool,
}

impl BusRecorder {
    /// Spawns the writer thread that owns all file I/O for one bus.
    fn spawn(directory: &Path, prefix: &'static str) -> Result<Self, std::io::Error> {
        let (sender, receiver) = crossbeam_channel::bounded::<Chunk>(CHUNK_QUEUE_CAPACITY);
        let dir = directory.to_path_buf();
        let handle = std::thread::Builder::new()
            .name(format!("rm-audio-diag-{prefix}"))
            .spawn(move || {
                let mut sequence: u64 = 0;
                while let Ok(chunk) = receiver.recv() {
                    if !chunk.samples.is_empty() {
                        sequence = sequence.saturating_add(1);
                        let path = dir.join(format!("{prefix}-{sequence:06}.wav"));
                        let bytes = crate::soundboard::encode_wav_pcm16(&chunk.samples, CHANNELS);
                        if let Err(error) = std::fs::write(&path, bytes) {
                            tracing::warn!(%error, path = %path.display(), "failed to write diagnostic WAV");
                        }
                    }
                    if chunk.last {
                        break;
                    }
                }
            })?;
        Ok(Self {
            buffer: Vec::with_capacity(CHUNK_SAMPLES),
            sender: Some(sender),
            handle: std::sync::Mutex::new(Some(handle)),
            dropped: Arc::new(DropCounter::default()),
            carry: Vec::new(),
        })
    }

    /// Appends samples to the current chunk, queueing it when full.
    fn push(&mut self, block: &[f32]) {
        // Keep the stereo frame intact: a block that ends mid-frame keeps the
        // leftover sample for the next push.
        let mut remaining = block;
        if !self.carry.is_empty() {
            let need = 2 - self.carry.len();
            let take = need.min(remaining.len());
            self.carry.extend_from_slice(&remaining[..take]);
            remaining = &remaining[take..];
            if self.carry.len() == 2 {
                let left = self.carry[0];
                let right = self.carry[1];
                self.buffer.push(left);
                self.buffer.push(right);
                self.carry.clear();
            }
        }
        let even = remaining.len() - (remaining.len() % 2);
        if even > 0 {
            self.buffer.extend_from_slice(&remaining[..even]);
        }
        if remaining.len() > even {
            self.carry.push(remaining[even]);
        }
        while self.buffer.len() >= CHUNK_SAMPLES {
            let samples: Vec<f32> = self.buffer.drain(..CHUNK_SAMPLES).collect();
            self.send_chunk(samples, false);
        }
    }

    /// Queues one chunk without ever blocking the audio thread.
    fn send_chunk(&mut self, samples: Vec<f32>, last: bool) {
        let Some(sender) = &self.sender else {
            return;
        };
        if sender.try_send(Chunk { samples, last }).is_err() {
            self.dropped.dropped.fetch_add(1, Ordering::AcqRel);
        }
    }

    /// Sends the partial chunk and joins the writer thread.
    ///
    /// An empty buffer sends only the stop marker: no empty WAV file is ever
    /// written for a bus that recorded nothing.
    fn finish(&mut self) {
        if !self.buffer.is_empty() {
            let samples = std::mem::take(&mut self.buffer);
            self.send_chunk(samples, true);
        } else {
            self.send_chunk(Vec::new(), true);
        }
        self.sender = None;
        let handle = self.handle.lock().ok().and_then(|mut slot| slot.take());
        if let Some(handle) = handle {
            let _ = handle.join();
        }
    }

    /// Number of chunks this recorder dropped.
    fn dropped(&self) -> u64 {
        self.dropped.dropped.load(Ordering::Acquire)
    }
}

impl Drop for BusRecorder {
    fn drop(&mut self) {
        self.finish();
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
    clippy::unwrap_used
)]
mod tests {
    use super::{
        DiagnosticRecorder, CHUNK_QUEUE_CAPACITY, CHUNK_SAMPLES, MONITOR_PREFIX, STREAM_PREFIX,
    };
    use std::path::PathBuf;
    use std::sync::atomic::Ordering;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "rm-audio-diag-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos())
        ));
        dir
    }

    #[test]
    fn constants_match_the_48k_stereo_format() {
        assert_eq!(CHUNK_SAMPLES, 96_000);
        assert_eq!(CHUNK_QUEUE_CAPACITY, 8);
        assert_eq!(MONITOR_PREFIX, "monitor");
        assert_eq!(STREAM_PREFIX, "stream");
    }

    #[test]
    fn a_short_recording_writes_one_wav_per_bus() {
        let dir = temp_dir("short");
        let mut recorder = DiagnosticRecorder::new(&dir).expect("recorder");
        // 480 stereo frames = 960 samples, below one chunk.
        let block = vec![0.25_f32; 960];
        recorder.push_monitor(&block);
        recorder.push_stream(&block);
        recorder.finish();

        let monitor = dir.join("monitor-000001.wav");
        let stream = dir.join("stream-000001.wav");
        assert!(monitor.exists(), "monitor wav written");
        assert!(stream.exists(), "stream wav written");
        let bytes = std::fs::read(&monitor).expect("read monitor wav");
        assert!(bytes.starts_with(b"RIFF"));
        // 44-byte header + 960 samples * 2 bytes.
        assert_eq!(bytes.len(), 44 + 960 * 2);
        let decoded = crate::soundboard::decode_wav(&bytes).expect("decode");
        assert_eq!(decoded.samples.len(), 960);
        assert!((decoded.samples[0] - 0.25).abs() < 1e-3);
        // Only one file per bus: no empty second chunk.
        let entries: Vec<String> = std::fs::read_dir(&dir)
            .expect("read dir")
            .filter_map(|entry| entry.ok())
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(entries.len(), 2, "unexpected files: {entries:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn long_recordings_split_into_numbered_chunks() {
        let dir = temp_dir("chunks");
        let mut recorder = DiagnosticRecorder::new(&dir).expect("recorder");
        // Push 1.5 chunks worth of samples: chunk 1 full, chunk 2 partial.
        let block = vec![0.5_f32; CHUNK_SAMPLES];
        recorder.push_monitor(&block);
        recorder.push_monitor(&block[..CHUNK_SAMPLES / 2]);
        recorder.finish();
        assert!(dir.join("monitor-000001.wav").exists());
        assert!(dir.join("monitor-000002.wav").exists());
        assert!(!dir.join("monitor-000003.wav").exists());
        let first = std::fs::metadata(dir.join("monitor-000001.wav"))
            .expect("meta")
            .len();
        assert_eq!(first as usize, 44 + CHUNK_SAMPLES * 2);
        let second = std::fs::metadata(dir.join("monitor-000002.wav"))
            .expect("meta")
            .len();
        assert_eq!(second as usize, 44 + (CHUNK_SAMPLES / 2) * 2);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn disabled_recorder_writes_nothing_and_odd_blocks_keep_frames_intact() {
        let dir = temp_dir("paused");
        let mut recorder = DiagnosticRecorder::new(&dir).expect("recorder");
        let flag = recorder.enabled_flag();
        flag.store(0, Ordering::Release);
        recorder.push_monitor(&[0.9_f32; 960]);
        recorder.push_stream(&[0.9_f32; 960]);
        // Re-enable and push an odd-length block: the carry sample must be
        // paired with the first sample of the next block.
        flag.store(1, Ordering::Release);
        recorder.push_monitor(&[0.25_f32, 0.5_f32, 0.75_f32]);
        recorder.push_monitor(&[1.0_f32]);
        assert_eq!(recorder.dropped_chunks(), 0);
        recorder.finish();
        assert!(dir.join("monitor-000001.wav").exists());
        let bytes = std::fs::read(dir.join("monitor-000001.wav")).expect("read");
        let decoded = crate::soundboard::decode_wav(&bytes).expect("decode");
        assert_eq!(decoded.samples.len(), 4);
        assert!((decoded.samples[0] - 0.25).abs() < 1e-3);
        assert!((decoded.samples[1] - 0.5).abs() < 1e-3);
        assert!((decoded.samples[2] - 0.75).abs() < 1e-3);
        assert!((decoded.samples[3] - 1.0).abs() < 1e-3);
        // The Stream bus was paused the whole time (one empty chunk).
        assert!(!dir.join("stream-000001.wav").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn creating_the_recorder_creates_missing_directories() {
        let base = temp_dir("nested");
        let dir = base.join("a").join("b");
        let recorder = DiagnosticRecorder::new(&dir).expect("recorder");
        assert!(dir.is_dir());
        recorder.finish();
        let _ = std::fs::remove_dir_all(&base);
    }
}
