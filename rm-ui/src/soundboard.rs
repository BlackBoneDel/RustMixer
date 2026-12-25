//! Soundboard bridge (Product 3, feature `soundboard`).
//!
//! Reads the user's clip folder (`%LOCALAPPDATA%\RustMixer\soundboard\*.wav`),
//! registers every clip with the engine's [`rm_audio::Soundboard`] handle and
//! forwards trigger/stop requests coming from the UI or the IPC pipe.
//!
//! The bridge keeps per-clip settings (bus and playback volume) in memory: a
//! clip defaults to the Monitor Bus at unity volume, and the user can retarget
//! it with `set_clip_bus` / `set_clip_volume`. Only file stems are used as
//! clip ids so the IPC protocol and the `TriggerSoundboard` command stay
//! readable (`airhorn` instead of `C:\...\airhorn.wav`).

use rm_audio::types::BusKind;
use rm_audio::{Soundboard, SoundboardClip};
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// Directory (relative to the RustMixer base path) that holds the WAV clips.
pub const SOUNDBOARD_DIR: &str = "soundboard";

/// Decoded clip ready to be registered with the engine.
#[derive(Debug, Clone)]
pub struct ClipFile {
    /// Clip id: the file stem without the `.wav` extension.
    pub id: String,
    /// Decoded 48 kHz stereo clip.
    pub clip: SoundboardClip,
    /// Full path the clip was read from.
    // §6.2 exception: read by the unit tests and by the Slint handlers,
    // which `cargo clippy` does not analyse.
    #[allow(dead_code)]
    pub path: PathBuf,
}

/// One clip known to the soundboard.
#[derive(Debug, Clone, PartialEq)]
pub struct SoundboardEntry {
    /// Clip id (file stem).
    pub id: String,
    /// Bus the clip is triggered on by default.
    pub bus: BusKind,
    /// Linear playback volume, 0.0..=1.0.
    pub volume: f32,
    /// Number of stereo frames in the decoded clip.
    pub frames: usize,
    /// Full path the clip was loaded from.
    pub path: PathBuf,
}

/// Soundboard state owned by the UI thread and shared with the IPC handler.
#[derive(Debug, Default)]
pub struct SoundboardBridge {
    /// Directory the clips are scanned from.
    dir: PathBuf,
    /// Clips currently loaded, sorted by id.
    entries: Vec<SoundboardEntry>,
    /// Engine handle (`None` until the engine is attached).
    handle: Option<Arc<Soundboard>>,
    /// Short status line describing the last soundboard action.
    status: String,
}

// §6.2 exception: several of these methods are called by the unit
// tests and by the Slint handlers only, which `cargo clippy` does not
// analyse (no `--all-targets`).
#[allow(dead_code)]
impl SoundboardBridge {
    /// Creates an empty bridge bound to `dir`.
    #[must_use]
    pub fn new(dir: PathBuf) -> Self {
        Self {
            dir,
            entries: Vec::new(),
            handle: None,
            status: String::new(),
        }
    }

    /// Creates a bridge rooted at `paths.base` and scans the clip folder.
    #[must_use]
    pub fn for_base_path(base: &Path) -> Self {
        let mut bridge = Self::new(base.join(SOUNDBOARD_DIR));
        let loaded = bridge.reload();
        if loaded > 0 {
            bridge.status = format!("{loaded} clip(s) loaded");
        }
        bridge
    }

    /// Returns the clip directory.
    #[must_use]
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Returns the loaded clips.
    #[must_use]
    pub fn entries(&self) -> &[SoundboardEntry] {
        &self.entries
    }

    /// Returns the last status line (empty before the first action).
    #[must_use]
    pub fn status(&self) -> &str {
        &self.status
    }

    /// Attaches the engine soundboard handle and registers the loaded clips.
    pub fn attach(&mut self, handle: Arc<Soundboard>) {
        self.handle = Some(handle);
        for entry in &self.entries {
            if let Some(clip) = read_clip_file(&entry.path) {
                self.register_clip(&clip);
            }
        }
    }

    /// Registers one decoded clip with the attached engine handle.
    fn register_clip(&self, clip: &ClipFile) {
        let Some(handle) = &self.handle else {
            return;
        };
        if let Err(error) = handle.register(&clip.id, &encode_clip(&clip.clip)) {
            tracing::warn!(%error, clip = clip.id, "soundboard clip rejected");
        }
    }

    /// Re-scans [`SoundboardBridge::dir`] for `.wav` clips.
    ///
    /// Clips that fail to decode (wrong sample rate, corrupt file, ...) are
    /// logged and skipped so one bad file cannot break the soundboard. Clips
    /// that disappeared from disk are dropped. Returns the number of clips
    /// currently loaded.
    pub fn reload(&mut self) -> usize {
        let mut entries: Vec<SoundboardEntry> = Vec::new();
        let previous: std::collections::HashMap<String, (BusKind, f32)> = self
            .entries
            .iter()
            .map(|entry| (entry.id.clone(), (entry.bus, entry.volume)))
            .collect();
        for path in list_wav_files(&self.dir) {
            let Some(clip) = read_clip_file(&path) else {
                continue;
            };
            let (bus, volume) = previous
                .get(&clip.id)
                .copied()
                .unwrap_or((BusKind::Monitor, 1.0));
            let id = clip.id.clone();
            let frames = clip.clip.frames();
            self.register_clip(&clip);
            entries.push(SoundboardEntry {
                id,
                bus,
                volume,
                frames,
                path,
            });
        }
        entries.sort_by(|a, b| a.id.cmp(&b.id));
        self.entries = entries;
        self.entries.len()
    }

    /// Retargets a clip to `bus`.
    ///
    /// Returns `false` when the clip is unknown.
    pub fn set_clip_bus(&mut self, clip_id: &str, bus: BusKind) -> bool {
        let Some(entry) = self.entries.iter_mut().find(|entry| entry.id == clip_id) else {
            return false;
        };
        entry.bus = bus;
        true
    }

    /// Sets the playback volume of a clip (clamped to `0.0..=1.0`).
    ///
    /// Returns `false` when the clip is unknown.
    pub fn set_clip_volume(&mut self, clip_id: &str, volume: f32) -> bool {
        if !volume.is_finite() {
            return false;
        }
        let Some(entry) = self.entries.iter_mut().find(|entry| entry.id == clip_id) else {
            return false;
        };
        entry.volume = volume.clamp(0.0, 1.0);
        true
    }

    /// Triggers `clip_id` on `bus` at `volume`.
    ///
    /// Returns `false` when no engine handle is attached, the clip is unknown,
    /// the engine queue is full or the volume is not finite.
    pub fn trigger_on(&mut self, clip_id: &str, bus: BusKind, volume: f32) -> bool {
        let Some(handle) = &self.handle else {
            self.status = "soundboard unavailable".to_owned();
            return false;
        };
        if !handle.contains(clip_id) {
            self.status = format!("unknown clip '{clip_id}'");
            return false;
        }
        if !handle.trigger(clip_id, bus, volume) {
            self.status = "soundboard queue full".to_owned();
            return false;
        }
        self.status = format!("playing '{clip_id}'");
        true
    }

    /// Triggers `clip_id` with its stored bus and volume.
    ///
    /// Returns `false` when the clip is unknown, the engine is not attached or
    /// the engine queue is full.
    pub fn trigger(&mut self, clip_id: &str) -> bool {
        let Some(entry) = self
            .entries
            .iter()
            .find(|entry| entry.id == clip_id)
            .cloned()
        else {
            self.status = format!("unknown clip '{clip_id}'");
            return false;
        };
        self.trigger_on(&entry.id, entry.bus, entry.volume)
    }

    /// Builds the Slint view-model of the clip strip (one button per clip).
    #[must_use]
    pub fn ui_model(&self) -> Vec<crate::ui::ClipModel> {
        self.entries
            .iter()
            .map(|entry| crate::ui::ClipModel {
                id: entry.id.as_str().into(),
                label: clip_label(&entry.id, entry.bus, entry.volume)
                    .as_str()
                    .into(),
                bus: crate::app::bus_label(entry.bus).into(),
            })
            .collect()
    }

    /// Stops every active soundboard voice.
    ///
    /// Returns `false` when no engine handle is attached or the queue is full.
    pub fn stop_all(&mut self) -> bool {
        let Some(handle) = &self.handle else {
            return false;
        };
        if handle.stop_all() {
            self.status = "soundboard stopped".to_owned();
            true
        } else {
            self.status = "soundboard queue full".to_owned();
            false
        }
    }
}

/// Formats the text of one clip button: `id` plus its bus and percentage.
#[must_use]
pub fn clip_label(clip_id: &str, bus: BusKind, volume: f32) -> String {
    let percent = crate::app::percent_text(volume);
    format!("{clip_id} [{} {percent}]", crate::app::bus_label(bus))
}

/// Lists the `.wav` files directly inside `dir`, sorted by file name.
///
/// A missing or unreadable directory yields an empty list.
#[must_use]
pub fn list_wav_files(dir: &Path) -> Vec<PathBuf> {
    let Ok(read_dir) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut files: Vec<PathBuf> = read_dir
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| path.is_file())
        .filter(|path| {
            path.extension()
                .and_then(|ext| ext.to_str())
                .is_some_and(|ext| ext.eq_ignore_ascii_case("wav"))
        })
        .collect();
    files.sort();
    files
}

/// Reads and decodes one WAV file. Returns `None` (and logs) on failure.
#[must_use]
pub fn read_clip_file(path: &Path) -> Option<ClipFile> {
    let bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) => {
            tracing::warn!(%error, path = %path.display(), "cannot read soundboard clip");
            return None;
        },
    };
    let id = path
        .file_stem()
        .and_then(|stem| stem.to_str())
        .map(str::to_owned)?;
    if id.is_empty() {
        return None;
    }
    match rm_audio::decode_wav(&bytes) {
        Ok(clip) => Some(ClipFile {
            id,
            clip,
            path: path.to_path_buf(),
        }),
        Err(error) => {
            tracing::warn!(%error, path = %path.display(), "soundboard clip rejected");
            None
        },
    }
}

/// Re-encodes a clip as 48 kHz 16-bit PCM so the engine can store it.
///
/// The file was already decoded into the internal format, so this is a lossless
/// round-trip up to 16-bit quantization; it exists because
/// [`Soundboard::register`] takes WAV bytes and the clip file on disk may be
/// 32-bit float.
#[must_use]
pub fn encode_clip(clip: &SoundboardClip) -> Vec<u8> {
    rm_audio::encode_wav_pcm16(&clip.samples, 2)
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
        clip_label, encode_clip, list_wav_files, read_clip_file, SoundboardBridge, SOUNDBOARD_DIR,
    };
    use rm_audio::types::BusKind;
    use rm_audio::{encode_wav_pcm16, Soundboard};
    use std::path::PathBuf;
    use std::sync::Arc;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "rm-ui-soundboard-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos())
        ));
        std::fs::create_dir_all(&dir).expect("temp dir");
        dir
    }

    fn write_clip(dir: &std::path::Path, name: &str) {
        let bytes = encode_wav_pcm16(&[0.5_f32; 400], 2);
        std::fs::write(dir.join(name), bytes).expect("write clip");
    }

    #[test]
    fn lists_and_decodes_wav_clips_sorted_by_name() {
        let dir = temp_dir("list");
        write_clip(&dir, "applause.wav");
        write_clip(&dir, "airhorn.WAV");
        std::fs::write(dir.join("notes.txt"), "not audio").expect("write txt");
        let files = list_wav_files(&dir);
        assert_eq!(files.len(), 2);
        assert!(files[0].ends_with("airhorn.WAV"));
        assert!(files[1].ends_with("applause.wav"));

        let clip = read_clip_file(&files[0]).expect("decoded clip");
        assert_eq!(clip.id, "airhorn");
        assert_eq!(clip.clip.frames(), 200);
        assert!(read_clip_file(&dir.join("missing.wav")).is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_bad_clip_is_skipped_while_good_clips_load() {
        let dir = temp_dir("skip-bad");
        write_clip(&dir, "good.wav");
        std::fs::write(dir.join("broken.wav"), b"not a wav").expect("write broken");
        let mut bridge = SoundboardBridge::new(dir.clone());
        assert_eq!(bridge.reload(), 1);
        assert_eq!(bridge.entries()[0].id, "good");
        // A missing directory is simply an empty soundboard, not an error.
        let mut missing = SoundboardBridge::new(dir.join("nope"));
        assert_eq!(missing.reload(), 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn bridge_loads_clips_retargets_and_triggers_through_the_engine_handle() {
        let base = temp_dir("bridge");
        let dir = base.join(SOUNDBOARD_DIR);
        std::fs::create_dir_all(&dir).expect("clip dir");
        write_clip(&dir, "airhorn.wav");
        write_clip(&dir, "applause.wav");

        let mut bridge = SoundboardBridge::for_base_path(&base);
        assert_eq!(bridge.entries().len(), 2);
        assert_eq!(bridge.status(), "2 clip(s) loaded");
        assert!(bridge.entries()[0].id == "airhorn");
        assert_eq!(bridge.entries()[0].bus, BusKind::Monitor);
        assert!((bridge.entries()[0].volume - 1.0).abs() < 1e-6);
        assert_eq!(bridge.entries()[0].frames, 200);
        assert!(bridge.dir().ends_with(SOUNDBOARD_DIR));

        // No engine attached yet: triggers are refused, not queued.
        assert!(!bridge.trigger("airhorn"));
        assert!(bridge.status().contains("unavailable"));
        assert!(!bridge.stop_all());

        let handle = Arc::new(Soundboard::new());
        let player_board = Arc::clone(&handle);
        let _player = rm_audio::SoundboardPlayer::new(player_board);
        bridge.attach(Arc::clone(&handle));
        assert!(handle.contains("airhorn"));
        assert!(handle.contains("applause"));

        assert_eq!(
            clip_label("airhorn", BusKind::Stream, 0.4),
            "airhorn [Stream 40%]"
        );
        assert_eq!(
            clip_label("beep", BusKind::Monitor, 1.0),
            "beep [Monitor 100%]"
        );

        // Retarget and trigger with the stored settings.
        assert!(bridge.set_clip_bus("airhorn", BusKind::Stream));
        assert!(bridge.set_clip_volume("airhorn", 0.5));
        assert!(!bridge.set_clip_bus("nope", BusKind::Stream));
        assert!(!bridge.set_clip_volume("nope", 0.5));
        assert!(!bridge.set_clip_volume("airhorn", f32::NAN));
        assert!(bridge.set_clip_volume("airhorn", 5.0));
        assert!((bridge.entries()[0].volume - 1.0).abs() < 1e-6);
        assert!(bridge.set_clip_volume("airhorn", 0.5));
        assert!(bridge.trigger("airhorn"));
        assert_eq!(bridge.status(), "playing 'airhorn'");
        assert!(bridge.entries()[0].bus == BusKind::Stream);

        // Explicit bus/volume override and stop_all.
        assert!(bridge.trigger_on("applause", BusKind::Monitor, 0.25));
        assert!(bridge.stop_all());
        assert_eq!(bridge.status(), "soundboard stopped");
        assert!(!bridge.trigger("missing"));
        assert!(bridge.status().contains("missing"));

        // A reload keeps the per-clip settings and picks up new files.
        write_clip(&dir, "drumroll.wav");
        assert_eq!(bridge.reload(), 3);
        let airhorn = bridge
            .entries()
            .iter()
            .find(|entry| entry.id == "airhorn")
            .expect("airhorn");
        assert_eq!(airhorn.bus, BusKind::Stream);
        assert!((airhorn.volume - 0.5).abs() < 1e-6);

        // Removing a clip from disk drops it on reload.
        std::fs::remove_file(dir.join("applause.wav")).expect("remove");
        assert_eq!(bridge.reload(), 2);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn circular_encode_decode_round_trips_a_clip() {
        let bytes = encode_wav_pcm16(&[0.25_f32, -0.25, 0.5, -0.5], 2);
        let clip = rm_audio::decode_wav(&bytes).expect("decode");
        let reencoded = encode_clip(&clip);
        let again = rm_audio::decode_wav(&reencoded).expect("decode again");
        assert_eq!(again.frames(), clip.frames());
        for (a, b) in again.samples.iter().zip(clip.samples.iter()) {
            assert!((a - b).abs() < 1e-3);
        }
    }
}
