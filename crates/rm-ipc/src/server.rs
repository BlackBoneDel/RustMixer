//! Named pipe server for `\\.\pipe\RustMixerControl` (§0.5 thread #6, §10 Step 6).
//!
//! Placeholder for the first commit. The server is degradable: if the pipe
//! cannot be created the application keeps running without IPC (§4.5).
//! The Win32 named pipe calls (`CreateNamedPipeW`, `ConnectNamedPipe`,
//! `ReadFile`, `WriteFile`) live in `windows::Win32::System::Pipes` and
//! `windows::Win32::Storage::FileSystem`.
//!
//! // TODO (rm-ipc): implement the named pipe server in Step 6 of §10.

/// Name of the control pipe, without the `\\.\pipe\` prefix.
pub const PIPE_NAME: &str = "RustMixerControl";

/// Fully qualified path of the control pipe.
pub const PIPE_PATH: &str = r"\\.\pipe\RustMixerControl";

/// Maximum size of one JSON message, in bytes.
pub const MAX_MESSAGE_BYTES: usize = 64 * 1024;
