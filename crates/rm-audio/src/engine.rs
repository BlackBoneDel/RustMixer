//! Audio engine: Monitor Bus render loop and per-channel mixing (Product 1).
//!
//! Placeholder for the first commit. `AudioEngine` is declared here so the
//! public re-export in `lib.rs` is stable; the render loop, ring-buffer
//! consumption and DSP master chain arrive in Steps 4-5 and 9 of §10.
//!
//! // TODO (rm-audio): implement the Monitor Bus render loop and DSP master chain in Step 5.

use crate::error::AudioError;
use crate::types::AudioEngineConfig;

/// Owner of the audio engine threads and the render buses.
///
/// The engine is constructed once by the UI thread; it must never be touched
/// from a real-time callback, and it never touches Slint.
#[derive(Debug)]
pub struct AudioEngine {
    /// Immutable configuration the engine was started with.
    config: AudioEngineConfig,
}

impl AudioEngine {
    /// Creates an engine handle with the given configuration.
    ///
    /// No thread is spawned yet: the render loop starts in a later step.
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

        Ok(Self { config })
    }

    /// Returns the configuration the engine was created with.
    #[must_use]
    pub fn config(&self) -> &AudioEngineConfig {
        &self.config
    }
}

#[cfg(test)]
// Test code relaxes the production lint policy for readability (§6.2 allows
// local `#[allow]` with a justification); tests use `expect` (§4.1 permits it
// under `#[cfg(test)]`).
#[allow(
    clippy::arithmetic_side_effects,
    clippy::expect_used,
    clippy::missing_docs_in_private_items,
    clippy::unwrap_used
)]
mod tests {
    use super::AudioEngine;
    use crate::error::AudioError;
    use crate::types::AudioEngineConfig;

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
}
