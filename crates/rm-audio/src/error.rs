// crates/rm-audio/src/error.rs
use crate::types::SessionId;
use thiserror::Error;

/// Errors produced by the audio engine and its COM/WASAPI layers.
#[derive(Debug, Error)]
pub enum AudioError {
    // --- COM / Threading ---
    /// `CoInitializeEx` failed with the given HRESULT.
    #[error("COM initialization failed: HRESULT {0:#010x}")]
    ComInit(u32),

    /// Creating the `IMMDeviceEnumerator` failed with the given HRESULT.
    #[error("IMMDeviceEnumerator creation failed: HRESULT {0:#010x}")]
    EnumeratorCreate(u32),

    // --- Device ---
    /// The requested output endpoint does not exist.
    #[error("Audio device not found: {device_id}")]
    DeviceNotFound {
        /// IMMDevice ID that could not be resolved.
        device_id: String,
    },

    /// Activating `IAudioClient` on the endpoint failed with the given HRESULT.
    #[error("IAudioClient activation failed: HRESULT {0:#010x}")]
    AudioClientActivation(u32),

    /// The endpoint does not support the requested stream format.
    #[error("Audio stream format not supported: {0}")]
    FormatNotSupported(String),

    // --- Process Loopback ---
    /// `ActivateAudioInterfaceAsync` failed for the given process.
    #[error("Process loopback activation failed for PID {pid}: HRESULT {hresult:#010x}")]
    LoopbackActivation {
        /// Process identifier whose loopback activation failed.
        pid: u32,
        /// HRESULT returned by the activation.
        hresult: u32,
    },

    // --- Sessions ---
    /// Enumerating audio sessions failed with the given HRESULT.
    #[error("Session enumeration failed: HRESULT {0:#010x}")]
    SessionEnumeration(u32),

    /// `ISimpleAudioVolume` is not available for the given session.
    #[error("Volume control unavailable for session {0:?}")]
    VolumeControlUnavailable(SessionId),

    // --- Ring buffer ---
    /// The PCM ring buffer producer for the session was dropped.
    #[error("PCM ring buffer producer dropped for session {0:?}")]
    RingBufferClosed(SessionId),

    // --- OS capabilities ---
    /// The running Windows build is older than a feature requires.
    #[error(
        "Windows build {actual} does not meet minimum {required} required for feature '{feature}'"
    )]
    InsufficientWindowsBuild {
        /// Build number of the running OS.
        actual: u32,
        /// Minimum build number required by the feature.
        required: u32,
        /// Name of the feature that is unavailable.
        feature: &'static str,
    },

    // --- Render / Capture ---
    /// A WASAPI render client call failed with the given HRESULT.
    #[error("WASAPI render client error: HRESULT {0:#010x}")]
    RenderClient(u32),

    /// A WASAPI capture client call failed with the given HRESULT.
    #[error("WASAPI capture client error: HRESULT {0:#010x}")]
    CaptureClient(u32),

    // --- Soundboard (Product 3) ---
    /// A soundboard clip could not be decoded or registered.
    #[error("Soundboard error: {0}")]
    Soundboard(String),

    // --- Generic ---
    /// Any other unexpected audio failure.
    #[error("Unexpected audio error: {0}")]
    Unexpected(String),
}

impl AudioError {
    /// Wraps an HRESULT as a [`AudioError::Unexpected`] value.
    ///
    /// Convenience for call sites that have no more specific variant.
    #[must_use]
    pub fn unexpected_from_hresult(hresult: u32) -> Self {
        Self::Unexpected(format!("HRESULT {hresult:#010x}"))
    }
}
