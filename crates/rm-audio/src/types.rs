// crates/rm-audio/src/types.rs
//
// Public types that cross the rm-audio <-> rm-ui and rm-audio <-> rm-config
// boundaries. These are the ONLY types shared between crates. No other
// rm-audio internals are exported.

use atomic_float::AtomicF32;
use fnv::FnvHasher;
use rm_dsp::types::DspConfig;
use std::{
    hash::{Hash, Hasher},
    sync::{
        atomic::{AtomicU32, Ordering},
        Arc,
    },
};

// ==============================================================================
// SESSION IDENTIFIERS
// ==============================================================================

/// FNV-1a hash of `IAudioSessionControl2::GetSessionInstanceIdentifier()`.
///
/// Used in ALL hot paths. Never `String` in a hot path.
/// The `String` -> `SessionId` conversion happens ONCE when a session is first
/// detected, in the COM/MTA thread.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub struct SessionId(pub u64);

impl SessionId {
    /// Builds a `SessionId` from the GUID string returned by
    /// `GetSessionInstanceIdentifier()`. Called once per session, COM/MTA thread only.
    #[must_use]
    pub fn from_guid_str(guid: &str) -> Self {
        let mut hasher = FnvHasher::default();
        guid.hash(&mut hasher);
        Self(hasher.finish())
    }
}

/// The original GUID string from `GetSessionInstanceIdentifier()`.
/// Used ONLY for profile persistence (`rm-config`). Never in the audio hot path.
#[derive(Debug, Clone, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub struct SessionGuid(pub String);

// ==============================================================================
// CHANNEL REAL-TIME STATE
// Shared between rm-audio and rm-ui.
// ==============================================================================

/// Real-time state of one audio channel.
///
/// Atomic fields follow a strict ordering discipline:
///   - Cross-thread WRITES use `Ordering::Release`
///   - Cross-thread READS use `Ordering::Acquire`
///
/// Never use `Ordering::Relaxed` for cross-thread atomics. It is technically
/// incorrect per the Rust memory model, even though x86 TSO makes it work
/// in practice on x86 hardware.
#[derive(Debug, Clone)]
pub struct ChannelState {
    /// Session identifier hot-path key.
    pub session_id: SessionId,

    /// Original GUID for profile persistence only. Do not use in the audio path.
    pub session_guid: SessionGuid,

    /// Fader volume: 0.0..=1.0 linear.
    /// Written by UI thread (user moves fader), read by audio thread.
    /// UI writes: `Ordering::Release`. Audio reads: `Ordering::Acquire`.
    pub fader_volume: Arc<AtomicF32>,

    /// Mute state: 0 = unmuted, 1 = muted.
    /// `AtomicU32` (not `AtomicBool`) for guaranteed alignment on ARM/x86.
    pub muted: Arc<AtomicU32>,

    /// Left peak VU: linear 0.0..=1.0, updated by audio thread.
    /// Convert to dBFS in UI: `20.0 * val.log10()` (handle `val == 0.0` -> -inf dB).
    pub vu_peak_l: Arc<AtomicF32>,

    /// Right peak VU: linear 0.0..=1.0, updated by audio thread.
    pub vu_peak_r: Arc<AtomicF32>,

    /// Left RMS VU: 50 ms window, linear 0.0..=1.0, updated by audio thread.
    pub vu_rms_l: Arc<AtomicF32>,

    /// Right RMS VU: 50 ms window, linear 0.0..=1.0, updated by audio thread.
    pub vu_rms_r: Arc<AtomicF32>,

    /// Clip flag: 1 if peak >= -0.1 dBFS in the last 500 ms, 0 otherwise.
    pub clip_flag: Arc<AtomicU32>,

    /// Display name of the process (e.g. "Spotify", "Discord").
    /// Immutable after creation — no atomic needed.
    pub display_name: Arc<str>,

    /// PID of the process owning the session. Immutable after creation.
    pub pid: u32,

    /// Full path to the process executable, for icon extraction.
    /// Immutable after creation.
    pub exe_path: Arc<str>,

    /// Bus assignment.
    pub bus: BusKind,

    /// Visibility: 1 = visible in UI, 0 = hidden.
    /// Written only by UI thread via event. Read by UI thread.
    pub visible: Arc<AtomicU32>,
}

impl ChannelState {
    /// Creates the real-time state for a newly detected session.
    ///
    /// The fader starts at unity (`1.0`), unmuted, all meters at `0.0`, and the
    /// channel visible. A saved [`ChannelProfile`] is applied afterwards by the
    /// caller (see [`ChannelState::apply_profile`]).
    #[must_use]
    pub fn new(
        session_id: SessionId,
        session_guid: SessionGuid,
        pid: u32,
        display_name: impl Into<Arc<str>>,
        exe_path: impl Into<Arc<str>>,
        bus: BusKind,
    ) -> Self {
        Self {
            session_id,
            session_guid,
            fader_volume: Arc::new(AtomicF32::new(1.0)),
            muted: Arc::new(AtomicU32::new(0)),
            vu_peak_l: Arc::new(AtomicF32::new(0.0)),
            vu_peak_r: Arc::new(AtomicF32::new(0.0)),
            vu_rms_l: Arc::new(AtomicF32::new(0.0)),
            vu_rms_r: Arc::new(AtomicF32::new(0.0)),
            clip_flag: Arc::new(AtomicU32::new(0)),
            display_name: display_name.into(),
            pid,
            exe_path: exe_path.into(),
            bus,
            visible: Arc::new(AtomicU32::new(1)),
        }
    }

    /// Returns the current fader volume with `Acquire` ordering.
    /// Call from audio thread when reading the user-set volume.
    #[inline]
    #[must_use]
    pub fn read_fader(&self) -> f32 {
        self.fader_volume.load(Ordering::Acquire)
    }

    /// Sets the fader volume with `Release` ordering.
    /// Call from UI thread when the user moves the fader.
    #[inline]
    pub fn write_fader(&self, v: f32) {
        self.fader_volume
            .store(v.clamp(0.0, 1.0), Ordering::Release);
    }

    /// Returns true if this channel is muted. `Acquire` ordering.
    #[inline]
    #[must_use]
    pub fn is_muted(&self) -> bool {
        self.muted.load(Ordering::Acquire) != 0
    }

    /// Applies a persisted profile to the real-time atomics (`Release` writes).
    ///
    /// The bus is not stored in an atomic, so it is returned to the caller: the
    /// engine owns bus routing and must move the channel itself.
    pub fn apply_profile(&self, profile: &ChannelProfile) -> BusKind {
        self.write_fader(profile.fader_volume);
        self.muted
            .store(u32::from(profile.muted), Ordering::Release);
        self.visible
            .store(u32::from(profile.visible), Ordering::Release);
        profile.bus
    }
}

// ==============================================================================
// BUS KIND
// ==============================================================================

/// Identifies which output bus a channel belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub enum BusKind {
    /// Monitor Bus: output to the user's headphones/speakers.
    Monitor,
    /// Stream Bus: output to the virtual device "RustMixer Stream" (Product 2).
    /// Only active with feature `process-loopback`.
    Stream,
}

// ==============================================================================
// CHANNEL PROFILE
// Owned by rm-audio so that SessionEvent::AutoConfigured can carry it without
// creating a dependency cycle (see §11.1 and §11.2 of the canonical document).
// rm-config re-exports it for persistence.
// ==============================================================================

/// Persisted configuration for one known audio channel.
///
/// # Key design decisions
///   - Primary key: `session_guid` (SessionInstanceIdentifier GUID string).
///   - NOT PID (changes every launch), NOT exe name alone
///     (can't distinguish multiple instances of the same executable).
///   - Stored in `AppProfile::channels` as `HashMap<String, ChannelProfile>`
///     where the key is `session_guid.0`.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct ChannelProfile {
    /// Original GUID — primary key for this profile entry.
    pub session_guid: SessionGuid,

    /// User-defined display name. None = use the process's `display_name`.
    pub custom_name: Option<String>,

    /// Fader volume at save time: 0.0..=1.0 linear.
    pub fader_volume: f32,

    /// Mute state at save time.
    pub muted: bool,

    /// Bus assignment.
    pub bus: BusKind,

    /// Position order in the UI (0 = leftmost). User can drag to reorder.
    pub order: u32,

    /// Whether this channel is shown in the strip row (§3.3). A hidden
    /// channel keeps mixing; it is listed in the Settings panel instead.
    ///
    /// A profile written by v0.2.0 has no `visible` key; it loads as `true`
    /// so existing channels stay on screen.
    #[serde(default = "visible_by_default")]
    pub visible: bool,

    /// DSP configuration. Default: [`DspConfig::default()`] (all processors off).
    pub dsp: DspConfig,
}

/// Serde default of [`ChannelProfile::visible`]: channels are visible.
fn visible_by_default() -> bool {
    true
}

impl ChannelProfile {
    /// Builds a default profile for a previously unseen session.
    ///
    /// The channel starts on the Monitor Bus at unity gain, unmuted, visible,
    /// with all DSP processors off.
    #[must_use]
    pub fn for_session(session_guid: SessionGuid) -> Self {
        Self {
            session_guid,
            custom_name: None,
            fader_volume: 1.0,
            muted: false,
            bus: BusKind::Monitor,
            order: 0,
            visible: visible_by_default(),
            dsp: DspConfig::default(),
        }
    }
}

// ==============================================================================
// SESSION EVENTS
// Sent COM/MTA thread -> UI thread via crossbeam_channel::bounded(64) + try_send.
// If the channel is full: drop the event and log a warning.
// NEVER block the sending thread.
// ==============================================================================

/// Lifecycle event for an audio session.
/// Sent from the COM/MTA thread to the UI thread.
/// The audio thread NEVER sends events — it only updates `AtomicF32` fields.
#[derive(Debug, Clone)]
pub enum SessionEvent {
    /// A new audio session was detected.
    /// UI shows the channel in "pending" state with a non-intrusive notification.
    Appeared {
        /// Hot-path identifier of the session.
        id: SessionId,
        /// Original GUID string for profile lookup.
        guid: SessionGuid,
        /// Process identifier owning the session.
        pid: u32,
        /// Process display name shown in the UI.
        display_name: String,
        /// Full path to the process executable.
        exe_path: String,
    },

    /// A session ended (process closed or session went inactive).
    Disappeared {
        /// Hot-path identifier of the session that ended.
        id: SessionId,
    },

    /// A previously pending session was auto-configured from a saved profile.
    AutoConfigured {
        /// Hot-path identifier of the session.
        id: SessionId,
        /// Profile that was applied to the session.
        profile: ChannelProfile,
    },

    /// `obs64.exe` was detected on a bus — show the `! LOOP` badge in the UI.
    ObsLoopWarning {
        /// Hot-path identifier of the offending session.
        id: SessionId,
    },

    /// A non-fatal per-session error occurred (e.g. `ISimpleAudioVolume` failed).
    /// Channel stays visible but marked with error state.
    SessionError {
        /// Hot-path identifier of the session.
        id: SessionId,
        /// Human-readable description of the failure.
        message: String,
    },

    /// The watchdog detected a crash and restored all volumes to 1.0.
    CrashRecovered,

    /// The system default audio output device changed.
    DefaultDeviceChanged {
        /// IMMDevice ID of the new default render endpoint.
        new_device_id: String,
    },
}

// ==============================================================================
// AUDIO ENGINE CONFIGURATION
// Immutable after the engine starts. For hot changes (e.g. device change),
// send SessionEvent::DefaultDeviceChanged and the engine restarts the render client.
// ==============================================================================

/// Name of the single virtual audio device of the project (§0.10: "el único
/// virtual device permitido en todo el proyecto").
///
/// The Stream Bus renders to it whenever the profile does not name a Stream
/// endpoint (`AudioEngineConfig::stream_device_id == None`), and OBS captures
/// from it. Windows names the render endpoint after its friendly name, so the
/// Monitor Bus compares its own device id with this string to detect that both
/// buses share that endpoint.
pub const STREAM_VIRTUAL_DEVICE_NAME: &str = "RustMixer Stream";

/// Initial configuration passed to `AudioEngine::new()`.
/// All fields are immutable for the lifetime of the engine.
#[derive(Debug, Clone)]
pub struct AudioEngineConfig {
    /// Frames per WASAPI buffer. 480 = 10 ms at 48000 Hz. Must not be 0.
    pub buffer_frames: u32,

    /// Internal sample rate. Fixed at 48000 for all Products 1-3.
    pub sample_rate: u32,

    /// Internal channel count. Fixed at 2 (stereo interleaved).
    pub channels: u16,

    /// IMMDevice ID for the Monitor Bus output endpoint.
    /// Empty string = use the system default device.
    pub monitor_device_id: String,

    /// IMMDevice ID for the Stream Bus output endpoint.
    /// None = "RustMixer Stream" virtual device.
    /// Only used with feature `process-loopback`.
    pub stream_device_id: Option<String>,

    /// Size of the per-capture-session ring buffer in frames.
    /// Must be >> `buffer_frames` to absorb jitter.
    /// Recommended: 48000 (1 second of audio at 48000 Hz).
    pub capture_ring_frames: usize,

    /// Enable diagnostic WAV recording.
    /// false by default — user enables in Settings UI.
    /// Only active with feature `diagnostics`.
    pub diagnostic_wav: bool,

    /// Base path for diagnostic WAV files.
    /// None unless `diagnostic_wav = true`.
    pub diagnostic_path: Option<std::path::PathBuf>,
}

/// Sample rate of the internal audio format (§0.4).
pub const SAMPLE_RATE_HZ: u32 = 48_000;

/// Frames per internal buffer: 10 ms at 48 kHz (§0.4).
pub const BUFFER_FRAMES: u32 = 480;

/// Interleaved channels of the internal audio format (§0.4).
pub const CHANNELS: u16 = 2;

/// Recommended per-session capture ring size, in frames (1 second at 48 kHz).
pub const CAPTURE_RING_FRAMES: usize = 48_000;

impl Default for AudioEngineConfig {
    fn default() -> Self {
        Self {
            buffer_frames: BUFFER_FRAMES,
            sample_rate: SAMPLE_RATE_HZ,
            channels: CHANNELS,
            monitor_device_id: String::new(),
            stream_device_id: None,
            capture_ring_frames: CAPTURE_RING_FRAMES,
            diagnostic_wav: false,
            diagnostic_path: None,
        }
    }
}

// ==============================================================================
// WINDOWS CAPABILITIES
// Detected once at startup via RtlGetVersion. Stored in WindowsCapabilities in
// main.rs (OnceLock). Never re-detected after startup.
// ==============================================================================

/// Windows OS capabilities detected at runtime.
///
/// # Example
///
/// ```rust
/// use rm_audio::WindowsCapabilities;
/// use std::sync::OnceLock;
///
/// static WIN_CAPS: OnceLock<WindowsCapabilities> = OnceLock::new();
///
/// let caps = WindowsCapabilities {
///     build_number: 22_621,
///     major: 10,
///     minor: 0,
///     process_loopback_available: true,
/// };
/// let _ = WIN_CAPS.set(caps);
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct WindowsCapabilities {
    /// OS build number (e.g. 22621 for 22H2, 20348 for the minimum supported build).
    pub build_number: u32,

    /// true if `build_number >= MIN_BUILD_PROCESS_LOOPBACK`.
    pub process_loopback_available: bool,

    /// OS major version number (10 for Windows 10/11).
    pub major: u32,

    /// OS minor version number.
    pub minor: u32,
}

impl WindowsCapabilities {
    /// Minimum Windows build required for `ActivateAudioInterfaceAsync` process loopback.
    /// Windows 10 build 20348 — Windows Server 2022 / Windows 11 RTM base.
    pub const MIN_BUILD_PROCESS_LOOPBACK: u32 = 20348;

    /// Builds a capability record for the given OS version, deriving
    /// `process_loopback_available` from `build_number`.
    #[must_use]
    pub const fn from_version(major: u32, minor: u32, build_number: u32) -> Self {
        Self {
            build_number,
            process_loopback_available: build_number >= Self::MIN_BUILD_PROCESS_LOOPBACK,
            major,
            minor,
        }
    }

    /// Returns true if process loopback capture is available on this system.
    #[must_use]
    pub fn supports_process_loopback(&self) -> bool {
        self.build_number >= Self::MIN_BUILD_PROCESS_LOOPBACK
    }
}

#[cfg(test)]
// Test code relaxes the production lint policy for readability (§6.2 allows
// local `#[allow]` with a justification).
#[allow(
    clippy::arithmetic_side_effects,
    clippy::expect_used,
    clippy::missing_docs_in_private_items,
    clippy::panic,
    clippy::unwrap_used
)]
mod tests {
    use super::{BusKind, ChannelProfile, SessionGuid};

    #[test]
    fn for_session_starts_at_unity_on_the_monitor_bus() {
        let profile = ChannelProfile::for_session(SessionGuid("guid-1".to_owned()));
        assert_eq!(profile.fader_volume, 1.0);
        assert!(!profile.muted);
        assert_eq!(profile.bus, BusKind::Monitor);
        assert_eq!(profile.order, 0);
        assert!(profile.visible);
        assert!(profile.custom_name.is_none());
    }

    #[test]
    fn channel_state_new_starts_at_unity_unmuted_with_zero_meters() {
        let state = super::ChannelState::new(
            super::SessionId::from_guid_str("g1"),
            SessionGuid("g1".to_owned()),
            7,
            "App",
            "",
            BusKind::Monitor,
        );
        assert_eq!(
            state
                .fader_volume
                .load(std::sync::atomic::Ordering::Acquire),
            1.0
        );
        assert_eq!(state.muted.load(std::sync::atomic::Ordering::Acquire), 0);
        assert_eq!(
            state.clip_flag.load(std::sync::atomic::Ordering::Acquire),
            0
        );
        assert_eq!(
            state.vu_peak_l.load(std::sync::atomic::Ordering::Acquire),
            0.0
        );
        assert_eq!(
            state.vu_peak_r.load(std::sync::atomic::Ordering::Acquire),
            0.0
        );
        assert_eq!(state.visible.load(std::sync::atomic::Ordering::Acquire), 1);
    }
}
