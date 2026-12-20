// crates/rm-ipc/src/error.rs
//
// §11.8 resolution: the canonical document mandates `thiserror` for rm-ipc
// (§4.1) but did not define the error type. `IpcError` below is the minimal
// enum required by the named pipe server.

use thiserror::Error;

/// Errors raised by the `RustMixerControl` named pipe client and server.
#[derive(Debug, Error)]
pub enum IpcError {
    /// The pipe server could not be created (`CreateNamedPipeW`).
    #[error("Named pipe create failed: {reason}")]
    PipeCreate {
        /// Human-readable description of the OS error.
        reason: String,
    },

    /// A client could not connect to the pipe (`CreateFileW` / `WaitNamedPipeW`).
    #[error("Named pipe connect failed: {reason}")]
    PipeConnect {
        /// Human-readable description of the OS error.
        reason: String,
    },

    /// Reading a message from the pipe failed.
    #[error("Named pipe read failed: {reason}")]
    Read {
        /// Human-readable description of the OS error.
        reason: String,
    },

    /// Writing a message to the pipe failed.
    #[error("Named pipe write failed: {reason}")]
    Write {
        /// Human-readable description of the OS error.
        reason: String,
    },

    /// A message exceeded the maximum accepted size.
    #[error("IPC message too large: {size} bytes (maximum {max})")]
    MessageTooLarge {
        /// Size of the rejected message, in bytes.
        size: usize,
        /// Maximum accepted message size, in bytes.
        max: usize,
    },

    /// The received bytes were not valid UTF-8 / JSON for the protocol.
    #[error("IPC protocol error: {reason}")]
    Protocol {
        /// Description of the malformed message.
        reason: String,
    },

    /// The JSON payload could not be encoded or decoded.
    #[error("IPC JSON error: {0}")]
    Json(#[from] serde_json::Error),

    /// The internal channel to the UI thread was closed.
    #[error("IPC channel closed")]
    ChannelClosed,
}

impl IpcError {
    /// Builds an error variant from a Win32 error code, formatting it as
    /// `"<message> (error <code>)"`.
    ///
    /// `message` is a short description of the failed operation, e.g.
    /// `"CreateNamedPipeW"`.
    #[must_use]
    pub fn from_os_code(message: &str, code: u32) -> Self {
        let reason = format!("{message} (Win32 error {code})");
        match message {
            "WriteFile" => Self::Write { reason },
            "ReadFile" => Self::Read { reason },
            "CreateFileW" => Self::PipeConnect { reason },
            _ => Self::PipeCreate { reason },
        }
    }
}

#[cfg(test)]
// Test code relaxes the production lint policy for readability (§6.2 allows
// local `#[allow]` with a justification).
#[allow(
    clippy::missing_docs_in_private_items,
    clippy::unwrap_used,
    clippy::expect_used
)]
mod tests {
    use super::IpcError;

    #[test]
    fn os_codes_map_to_the_matching_variant() {
        assert!(matches!(
            IpcError::from_os_code("WriteFile", 109),
            IpcError::Write { .. }
        ));
        assert!(matches!(
            IpcError::from_os_code("ReadFile", 109),
            IpcError::Read { .. }
        ));
        assert!(matches!(
            IpcError::from_os_code("CreateFileW", 2),
            IpcError::PipeConnect { .. }
        ));
        assert!(matches!(
            IpcError::from_os_code("CreateNamedPipeW", 5),
            IpcError::PipeCreate { .. }
        ));
    }

    #[test]
    fn error_display_includes_the_win32_code() {
        let err = IpcError::from_os_code("CreateFileW", 2);
        let text = err.to_string();
        assert!(text.contains("CreateFileW"));
        assert!(text.contains("Win32 error 2"));
    }

    #[test]
    fn json_errors_convert_with_the_question_mark_operator() {
        fn parse() -> Result<(), IpcError> {
            let _: serde_json::Value = serde_json::from_str("{not json}")?;
            Ok(())
        }
        assert!(matches!(parse(), Err(IpcError::Json(_))));
    }
}
