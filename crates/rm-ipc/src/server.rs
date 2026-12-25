//! Named pipe server for `\\.\pipe\RustMixerControl` (§0.5 thread #6, §10 Step 6).
//!
//! The server is **degradable**: when the pipe cannot be created the
//! application keeps running without IPC (§4.5) and logs a warning.
//!
//! Framing: one request is one newline-terminated JSON document on a byte-mode
//! duplex pipe; the server answers with exactly one newline-terminated JSON
//! response. A client that sends garbage receives an `IpcResponse::Error` and
//! the connection stays usable.
//!
//! Threading: the accept thread decodes each request, hands it to the UI
//! thread through `bounded(64)` + `try_send`, and waits on a per-request reply
//! channel with a bounded timeout. Neither side ever blocks the other
//! indefinitely.
//!
//! **Deviation (documented in `docs/implementation-notes.md`):** `windows`
//! exposes `CreateNamedPipeW` / `ConnectNamedPipe` as `unsafe fn` and offers no
//! safe named-pipe wrapper, while §6.3 forbids `unsafe` in `rm-ipc`. The four
//! `unsafe` blocks below are the minimum required; each carries a three-part
//! `// SAFETY:` comment and every handle is owned by an RAII value before any
//! early return.

use crate::error::IpcError;
use crate::types::{IpcCommand, IpcResponse};
use crossbeam_channel::{Receiver, Sender};

/// Name of the control pipe, without the `\\.\pipe\` prefix.
pub const PIPE_NAME: &str = "RustMixerControl";

/// Fully qualified path of the control pipe.
pub const PIPE_PATH: &str = r"\\.\pipe\RustMixerControl";

/// Maximum size of one JSON message, in bytes.
pub const MAX_MESSAGE_BYTES: usize = 64 * 1024;

/// Capacity of the request queue between the pipe thread and the UI thread.
pub const REQUEST_CHANNEL_CAPACITY: usize = 64;

/// How long the pipe thread waits for the UI thread to answer a request.
pub const REPLY_TIMEOUT_MS: u64 = 2_000;

/// One decoded request as received from the pipe.
#[derive(Debug)]
pub struct IpcRequest {
    /// The parsed command.
    pub command: IpcCommand,
    /// Reply channel; the UI thread sends exactly one response back.
    pub reply: Sender<IpcResponse>,
}

/// Encodes a command as a single newline-terminated JSON line.
///
/// # Errors
///
/// Returns [`IpcError::Json`] when the command cannot be serialized.
pub fn encode_command(command: &IpcCommand) -> Result<String, IpcError> {
    let mut text = serde_json::to_string(command)?;
    text.push('\n');
    Ok(text)
}

/// Encodes a response as a single newline-terminated JSON line.
///
/// # Errors
///
/// Returns [`IpcError::Json`] when the response cannot be serialized.
pub fn encode_response(response: &IpcResponse) -> Result<String, IpcError> {
    let mut text = serde_json::to_string(response)?;
    text.push('\n');
    Ok(text)
}

/// Decodes one request line into an [`IpcCommand`].
///
/// # Errors
///
/// - [`IpcError::MessageTooLarge`] when `line` exceeds [`MAX_MESSAGE_BYTES`].
/// - [`IpcError::Protocol`] when `line` is empty.
/// - [`IpcError::Json`] when `line` is not a valid JSON command.
pub fn decode_command(line: &str) -> Result<IpcCommand, IpcError> {
    if line.len() > MAX_MESSAGE_BYTES {
        return Err(IpcError::MessageTooLarge {
            size: line.len(),
            max: MAX_MESSAGE_BYTES,
        });
    }
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return Err(IpcError::Protocol {
            reason: "empty request".to_owned(),
        });
    }
    serde_json::from_str(trimmed).map_err(IpcError::Json)
}

/// Decodes one response line into an [`IpcResponse`].
///
/// # Errors
///
/// - [`IpcError::MessageTooLarge`] when `line` exceeds [`MAX_MESSAGE_BYTES`].
/// - [`IpcError::Protocol`] when `line` is empty.
/// - [`IpcError::Json`] when `line` is not a valid JSON response.
pub fn decode_response(line: &str) -> Result<IpcResponse, IpcError> {
    if line.len() > MAX_MESSAGE_BYTES {
        return Err(IpcError::MessageTooLarge {
            size: line.len(),
            max: MAX_MESSAGE_BYTES,
        });
    }
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return Err(IpcError::Protocol {
            reason: "empty response".to_owned(),
        });
    }
    serde_json::from_str(trimmed).map_err(IpcError::Json)
}

/// Clamps a client-provided volume into the valid linear range `0.0..=1.0`.
///
/// Non-finite values (NaN, ±inf) are rejected with `None`, so a malformed
/// command can never push `NaN` into the audio thread.
#[must_use]
pub fn clamp_volume(volume: f32) -> Option<f32> {
    if volume.is_finite() {
        Some(volume.clamp(0.0, 1.0))
    } else {
        None
    }
}

/// Protocol-level validation shared by every transport.
///
/// Returns `Ok(())` when the command is well formed, or an
/// [`IpcResponse::Error`] explaining the rejection. The UI uses this to answer
/// malformed commands without touching mixer state.
///
/// # Errors
///
/// The returned [`IpcResponse::Error`] describes the first invalid field.
pub fn validate_command(command: &IpcCommand) -> Result<(), IpcResponse> {
    match command {
        IpcCommand::SetVolume {
            session_guid,
            volume,
        } => {
            if session_guid.is_empty() {
                return Err(IpcResponse::Error {
                    message: "session_guid must not be empty".to_owned(),
                });
            }
            if clamp_volume(*volume).is_none() {
                return Err(IpcResponse::Error {
                    message: format!("volume must be finite, got {volume}"),
                });
            }
            Ok(())
        },
        IpcCommand::SetBusDevice { bus, .. } => {
            if !bus.eq_ignore_ascii_case("monitor") && !bus.eq_ignore_ascii_case("stream") {
                return Err(IpcResponse::Error {
                    message: format!("unknown bus {bus:?}; expected \"Monitor\" or \"Stream\""),
                });
            }
            Ok(())
        },
        IpcCommand::DeleteProfile { name } => {
            if crate::validators::valid_profile_name(name) {
                Ok(())
            } else {
                Err(IpcResponse::Error {
                    message: "invalid profile name".to_owned(),
                })
            }
        },
        IpcCommand::ExportProfile { path } => {
            if path.trim().is_empty() {
                return Err(IpcResponse::Error {
                    message: "path must not be empty".to_owned(),
                });
            }
            Ok(())
        },
        IpcCommand::SetChannelVisible { session_guid, .. } => {
            if session_guid.is_empty() {
                return Err(IpcResponse::Error {
                    message: "session_guid must not be empty".to_owned(),
                });
            }
            Ok(())
        },
        IpcCommand::MuteSession { session_guid, .. } => {
            if session_guid.is_empty() {
                return Err(IpcResponse::Error {
                    message: "session_guid must not be empty".to_owned(),
                });
            }
            Ok(())
        },
        IpcCommand::SetMasterVol { bus, volume } => {
            if !bus.eq_ignore_ascii_case("monitor") && !bus.eq_ignore_ascii_case("stream") {
                return Err(IpcResponse::Error {
                    message: format!("unknown bus {bus:?}; expected \"Monitor\" or \"Stream\""),
                });
            }
            if clamp_volume(*volume).is_none() {
                return Err(IpcResponse::Error {
                    message: format!("volume must be finite, got {volume}"),
                });
            }
            Ok(())
        },
        IpcCommand::TriggerSoundboard { clip, bus, volume } => {
            if clip.is_empty() {
                return Err(IpcResponse::Error {
                    message: "clip must not be empty".to_owned(),
                });
            }
            if !bus.eq_ignore_ascii_case("monitor") && !bus.eq_ignore_ascii_case("stream") {
                return Err(IpcResponse::Error {
                    message: format!("unknown bus {bus:?}; expected \"Monitor\" or \"Stream\""),
                });
            }
            if clamp_volume(*volume).is_none() {
                return Err(IpcResponse::Error {
                    message: format!("volume must be finite, got {volume}"),
                });
            }
            Ok(())
        },
        IpcCommand::StopSoundboard
        | IpcCommand::SetExclusiveMode { .. }
        | IpcCommand::SetChatChannel { .. }
        | IpcCommand::SetChannelPlugin { .. } => Ok(()),
        IpcCommand::GetState | IpcCommand::Ping => Ok(()),
    }
}

/// Win32-backed named pipe server.
///
/// `start` creates the pipe and spawns a background accept thread that decodes
/// one request per line and forwards it to the UI thread via `requests`.
/// Dropping the server signals the thread to stop.
#[derive(Debug)]
pub struct IpcServer {
    /// Requests received from clients, consumed by the UI thread.
    requests: Receiver<IpcRequest>,
    /// Set to 1 to ask the accept thread to exit.
    stop: std::sync::Arc<std::sync::atomic::AtomicU32>,
    /// Join handle of the accept thread, joined on drop.
    handle: Option<std::thread::JoinHandle<()>>,
}

impl IpcServer {
    /// Creates the named pipe and starts the accept thread.
    ///
    /// # Errors
    ///
    /// Returns [`IpcError::PipeCreate`] when the pipe cannot be created or the
    /// accept thread cannot be spawned. The caller degrades and keeps running
    /// (§4.5).
    pub fn start() -> Result<Self, IpcError> {
        let (request_tx, request_rx) = crossbeam_channel::bounded(REQUEST_CHANNEL_CAPACITY);
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicU32::new(0));
        let (ready_tx, ready_rx) = crossbeam_channel::bounded(1);
        let stop_for_thread = std::sync::Arc::clone(&stop);

        let handle = std::thread::Builder::new()
            .name("rm-ipc-accept".to_owned())
            .spawn(move || {
                pipe_loop::accept_loop(request_tx, stop_for_thread, ready_tx);
            })
            .map_err(|source| IpcError::PipeCreate {
                reason: format!("failed to spawn accept thread: {source}"),
            })?;

        match ready_rx.recv() {
            Ok(Ok(())) => Ok(Self {
                requests: request_rx,
                stop,
                handle: Some(handle),
            }),
            Ok(Err(error)) => {
                let _ = handle.join();
                Err(error)
            },
            Err(_) => Err(IpcError::PipeCreate {
                reason: "accept thread exited before reporting readiness".to_owned(),
            }),
        }
    }

    /// Non-blocking poll for the next request from a client.
    #[must_use]
    pub fn try_recv(&self) -> Option<IpcRequest> {
        self.requests.try_recv().ok()
    }

    /// Returns `true` when the server has been asked to stop.
    #[must_use]
    pub fn is_stopping(&self) -> bool {
        self.stop.load(std::sync::atomic::Ordering::Acquire) != 0
    }

    /// Requests the accept thread to stop.
    pub fn request_stop(&self) {
        self.stop.store(1, std::sync::atomic::Ordering::Release);
    }
}

impl Drop for IpcServer {
    fn drop(&mut self) {
        self.request_stop();
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

#[cfg(windows)]
mod pipe_loop {
    //! Windows named pipe accept loop.

    use super::{
        decode_command, encode_response, IpcRequest, IpcResponse, MAX_MESSAGE_BYTES,
        REPLY_TIMEOUT_MS, REQUEST_CHANNEL_CAPACITY,
    };
    use crate::error::IpcError;
    use crossbeam_channel::Sender;
    use std::io::{BufRead, BufReader, Write};
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::sync::Arc;
    use std::time::Duration;

    /// Creates pipe instances forever, serving one client at a time.
    pub(super) fn accept_loop(
        requests: Sender<IpcRequest>,
        stop: Arc<AtomicU32>,
        ready: Sender<Result<(), IpcError>>,
    ) {
        let mut notified = false;
        while stop.load(Ordering::Acquire) == 0 {
            match open_pipe_instance() {
                Ok(pipe) => {
                    if !notified {
                        notified = true;
                        let _ = ready.send(Ok(()));
                    }
                    serve_client(pipe, &requests, &stop);
                },
                Err(error) => {
                    if !notified {
                        // `notified` is not set here: the thread returns on the
                        // next line, and the `Ok` arm owns the flag from then on.
                        let _ = ready.send(Err(error));
                        return;
                    }
                    tracing::warn!(%error, "named pipe instance creation failed; retrying");
                    std::thread::sleep(Duration::from_millis(250));
                },
            }
        }
    }

    /// One connected pipe instance.
    ///
    /// `std::fs::File` owns the raw handle and closes it on drop.
    struct PipeInstance {
        /// The connected pipe handle.
        file: std::fs::File,
    }

    /// Creates a byte-mode pipe instance and blocks until a client connects.
    fn open_pipe_instance() -> Result<PipeInstance, IpcError> {
        use std::os::windows::io::FromRawHandle;
        use windows::Win32::Foundation::{CloseHandle, HANDLE};
        use windows::Win32::Storage::FileSystem::PIPE_ACCESS_DUPLEX;
        use windows::Win32::System::Pipes::{
            ConnectNamedPipe, CreateNamedPipeW, PIPE_READMODE_BYTE, PIPE_TYPE_BYTE,
            PIPE_UNLIMITED_INSTANCES, PIPE_WAIT,
        };

        let name = windows::core::HSTRING::from(super::PIPE_PATH);
        let buffer_size = u32::try_from(MAX_MESSAGE_BYTES).unwrap_or(0);

        // SAFETY: (1) `CreateNamedPipeW` requires a NUL-terminated wide string
        // and scalar pipe parameters; `name` is a live `HSTRING` whose buffer
        // outlives the call and is NUL-terminated by construction. (2) The
        // compiler cannot check that the returned HANDLE is not
        // `INVALID_HANDLE_VALUE` or that it is closed exactly once; the check
        // happens immediately below and the handle never escapes this function
        // without being wrapped in `std::fs::File`. (3) The invariant would
        // break if `name` were dropped before the call or if the handle were
        // used after `CloseHandle`; neither is possible in this scope.
        let handle: HANDLE = unsafe {
            CreateNamedPipeW(
                windows::core::PCWSTR(name.as_ptr()),
                PIPE_ACCESS_DUPLEX,
                PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT,
                PIPE_UNLIMITED_INSTANCES,
                buffer_size,
                buffer_size,
                0,
                None,
            )
        };
        if handle.is_invalid() {
            return Err(IpcError::PipeCreate {
                reason: std::io::Error::last_os_error().to_string(),
            });
        }

        // SAFETY: (1) `handle` is a valid, owned pipe handle produced by the
        // `CreateNamedPipeW` call above and is not aliased anywhere. (2) The
        // compiler cannot know whether the blocking wait is interrupted or the
        // client connected between create and connect (`ERROR_PIPE_CONNECTED`,
        // 535, which is success); both outcomes are handled right below.
        // (3) The invariant would break if `handle` were closed concurrently;
        // this function is its only owner until it is wrapped.
        let connected = unsafe { ConnectNamedPipe(handle, None) };
        let last_error = std::io::Error::last_os_error();
        let already_connected = connected.is_ok() || last_error.raw_os_error() == Some(535);
        if !already_connected {
            // SAFETY: (1) `handle` is still valid, owned and unwrapped here.
            // (2) The compiler cannot prove it was not closed earlier, but this
            // is the only close on this path and every branch above that could
            // close has returned. (3) Using it afterwards is prevented because
            // this branch returns immediately.
            let _ = unsafe { CloseHandle(handle) };
            return Err(IpcError::PipeConnect {
                reason: last_error.to_string(),
            });
        }

        // SAFETY: (1) `handle` is a valid, owned pipe handle. (2)
        // `File::from_raw_handle` takes ownership of the raw handle; the
        // compiler cannot check that the handle is not used elsewhere after
        // this point, which is guaranteed because `handle` is a local Copy
        // value that is never touched again. (3) A double close would break
        // the invariant; no other owner exists.
        let file = unsafe { std::fs::File::from_raw_handle(handle.0.cast()) };
        Ok(PipeInstance { file })
    }

    /// Serves one client until it disconnects or the server stops.
    fn serve_client(pipe: PipeInstance, requests: &Sender<IpcRequest>, stop: &Arc<AtomicU32>) {
        let reader_source = match pipe.file.try_clone() {
            Ok(clone) => clone,
            Err(error) => {
                tracing::warn!(%error, "failed to clone named pipe handle");
                return;
            },
        };
        let mut reader = BufReader::new(reader_source);
        let mut writer = pipe.file;

        loop {
            if stop.load(Ordering::Acquire) != 0 {
                return;
            }
            let mut line = String::new();
            match reader.read_line(&mut line) {
                Ok(0) => return, // client disconnected
                Ok(_) => {},
                Err(error) => {
                    tracing::warn!(%error, "named pipe read failed");
                    return;
                },
            }

            let response = match decode_command(&line) {
                Err(error) => IpcResponse::Error {
                    message: error.to_string(),
                },
                Ok(command) => dispatch(command, requests),
            };
            if write_response(&mut writer, &response).is_err() {
                return;
            }
        }
    }

    /// Hands a command to the UI thread and waits (bounded) for its response.
    fn dispatch(command: crate::types::IpcCommand, requests: &Sender<IpcRequest>) -> IpcResponse {
        let (reply_tx, reply_rx) = crossbeam_channel::bounded(1);
        if requests
            .try_send(IpcRequest {
                command,
                reply: reply_tx,
            })
            .is_err()
        {
            return IpcResponse::Error {
                message: "request queue full or UI thread stopped".to_owned(),
            };
        }
        match reply_rx.recv_timeout(Duration::from_millis(REPLY_TIMEOUT_MS)) {
            Ok(response) => response,
            Err(_) => IpcResponse::Error {
                message: "UI thread did not answer in time".to_owned(),
            },
        }
    }

    /// Writes one newline-terminated JSON response to the client.
    fn write_response(writer: &mut std::fs::File, response: &IpcResponse) -> Result<(), IpcError> {
        let text = encode_response(response)?;
        writer
            .write_all(text.as_bytes())
            .and_then(|()| writer.flush())
            .map_err(|source| IpcError::Write {
                reason: source.to_string(),
            })
    }

    /// Keeps the channel capacity constant referenced on Windows builds.
    const _: () = assert!(REQUEST_CHANNEL_CAPACITY == 64);
}

#[cfg(not(windows))]
mod pipe_loop {
    //! Compile-only stand-in for non-Windows hosts.

    use super::IpcRequest;
    use crate::error::IpcError;
    use crossbeam_channel::Sender;
    use std::sync::atomic::AtomicU32;
    use std::sync::Arc;

    /// Reports that named pipes are Windows-only.
    pub(super) fn accept_loop(
        _requests: Sender<IpcRequest>,
        _stop: Arc<AtomicU32>,
        ready: Sender<Result<(), IpcError>>,
    ) {
        let _ = ready.send(Err(IpcError::PipeCreate {
            reason: "named pipes are only available on Windows".to_owned(),
        }));
    }
}

/// Client-side helpers used by `rm-watchdog` (§11.3: the watchdog speaks this
/// protocol instead of linking `rm-audio`).
pub mod client {
    use super::{decode_response, encode_command};
    use crate::error::IpcError;
    use crate::types::{IpcCommand, IpcResponse};
    use std::io::{BufRead, BufReader, Write};

    /// Opens a connection to `\\.\pipe\RustMixerControl`.
    ///
    /// # Errors
    ///
    /// Returns [`IpcError::PipeConnect`] when the pipe does not exist or is
    /// busy.
    pub fn connect() -> Result<PipeClient, IpcError> {
        #[cfg(windows)]
        {
            let file = std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(super::PIPE_PATH)
                .map_err(|source| IpcError::PipeConnect {
                    reason: source.to_string(),
                })?;
            Ok(PipeClient { file })
        }
        #[cfg(not(windows))]
        {
            Err(IpcError::PipeConnect {
                reason: "named pipes are only available on Windows".to_owned(),
            })
        }
    }

    /// A connected control pipe client.
    #[derive(Debug)]
    pub struct PipeClient {
        /// The open pipe, read and written as JSON lines.
        file: std::fs::File,
    }

    impl PipeClient {
        /// Sends one command and waits for its response.
        ///
        /// # Errors
        ///
        /// - [`IpcError::Write`] / [`IpcError::Read`] for transport failures.
        /// - [`IpcError::Protocol`] / [`IpcError::Json`] for malformed replies.
        pub fn request(&mut self, command: &IpcCommand) -> Result<IpcResponse, IpcError> {
            let text = encode_command(command)?;
            self.file
                .write_all(text.as_bytes())
                .and_then(|()| self.file.flush())
                .map_err(|source| IpcError::Write {
                    reason: source.to_string(),
                })?;

            let mut reader = BufReader::new(&self.file);
            let mut line = String::new();
            let read = reader
                .read_line(&mut line)
                .map_err(|source| IpcError::Read {
                    reason: source.to_string(),
                })?;
            if read == 0 {
                return Err(IpcError::Read {
                    reason: "server closed the pipe".to_owned(),
                });
            }
            decode_response(&line)
        }

        /// Sends the `Ping` liveness check and expects a `Pong`.
        ///
        /// # Errors
        ///
        /// Same as [`PipeClient::request`], plus [`IpcError::Protocol`] when
        /// the reply is not [`IpcResponse::Pong`].
        pub fn ping(&mut self) -> Result<(), IpcError> {
            match self.request(&IpcCommand::Ping)? {
                IpcResponse::Pong => Ok(()),
                other => Err(IpcError::Protocol {
                    reason: format!("expected pong, got {other:?}"),
                }),
            }
        }
    }
}

#[cfg(test)]
// Test code relaxes the production lint policy for readability (§6.2 allows
// local `#[allow]` with a justification); tests use `expect` / `panic!`
// (§4.1 permits them under `#[cfg(test)]`).
#[allow(
    clippy::arithmetic_side_effects,
    clippy::expect_used,
    clippy::missing_docs_in_private_items,
    clippy::panic,
    clippy::unwrap_used
)]
mod tests {
    use super::{
        clamp_volume, decode_command, decode_response, encode_command, encode_response,
        validate_command, MAX_MESSAGE_BYTES, REPLY_TIMEOUT_MS, REQUEST_CHANNEL_CAPACITY,
    };
    use crate::types::{IpcCommand, IpcResponse};

    #[test]
    fn set_channel_plugin_wire_format_is_tagged_snake_case() {
        let json = serde_json::to_string(&IpcCommand::SetChannelPlugin {
            session_guid: "{guid}".to_owned(),
            plugin_id: "native:gain-trim".to_owned(),
            bypassed: true,
        })
        .expect("serialize set_channel_plugin");
        assert_eq!(
            json,
            "{\"command\":\"set_channel_plugin\",\"session_guid\":\"{guid}\",\"plugin_id\":\"native:gain-trim\",\"bypassed\":true}"
        );
        let clear = serde_json::to_string(&IpcCommand::SetChannelPlugin {
            session_guid: "{guid}".to_owned(),
            plugin_id: String::new(),
            bypassed: false,
        })
        .expect("serialize set_channel_plugin clear");
        assert_eq!(
            clear,
            "{\"command\":\"set_channel_plugin\",\"session_guid\":\"{guid}\",\"plugin_id\":\"\",\"bypassed\":false}"
        );
        assert!(validate_command(&IpcCommand::SetChannelPlugin {
            session_guid: "{guid}".to_owned(),
            plugin_id: "native:gain-trim".to_owned(),
            bypassed: true,
        })
        .is_ok());
    }

    #[test]
    fn set_chat_channel_wire_format_is_tagged_snake_case() {
        let json = serde_json::to_string(&IpcCommand::SetChatChannel {
            channel: "mixerchannel".to_owned(),
        })
        .expect("serialize set_chat_channel");
        assert_eq!(
            json,
            "{\"command\":\"set_chat_channel\",\"channel\":\"mixerchannel\"}"
        );
        let empty = serde_json::to_string(&IpcCommand::SetChatChannel {
            channel: String::new(),
        })
        .expect("serialize set_chat_channel empty");
        assert_eq!(empty, "{\"command\":\"set_chat_channel\",\"channel\":\"\"}");
        assert!(validate_command(&IpcCommand::SetChatChannel {
            channel: "#mychannel".to_owned(),
        })
        .is_ok());
    }

    #[test]
    fn set_exclusive_mode_wire_format_is_tagged_snake_case() {
        let json = serde_json::to_string(&IpcCommand::SetExclusiveMode {
            session_guid: "{g}".to_owned(),
        })
        .expect("serialize set_exclusive_mode");
        assert_eq!(
            json,
            "{\"command\":\"set_exclusive_mode\",\"session_guid\":\"{g}\"}"
        );
        let empty = serde_json::to_string(&IpcCommand::SetExclusiveMode {
            session_guid: String::new(),
        })
        .expect("serialize set_exclusive_mode empty");
        assert_eq!(
            empty,
            "{\"command\":\"set_exclusive_mode\",\"session_guid\":\"\"}"
        );
    }

    #[test]
    fn command_round_trips_through_json_lines() {
        let command = IpcCommand::SetVolume {
            session_guid: "spotify.exe|1234|{abc}".to_owned(),
            volume: 0.5,
        };
        let line = encode_command(&command).expect("encode");
        assert!(line.ends_with('\n'));
        assert!(line.contains("\"command\":\"set_volume\""));
        assert_eq!(decode_command(&line).expect("decode"), command);
    }

    #[test]
    fn every_command_variant_round_trips() {
        let commands = vec![
            IpcCommand::MuteSession {
                session_guid: "g".to_owned(),
                muted: true,
            },
            IpcCommand::SetMasterVol {
                bus: "Monitor".to_owned(),
                volume: 0.25,
            },
            IpcCommand::GetState,
            IpcCommand::Ping,
            IpcCommand::TriggerSoundboard {
                clip: "airhorn".to_owned(),
                bus: "Monitor".to_owned(),
                volume: 0.5,
            },
            IpcCommand::StopSoundboard,
            IpcCommand::SetExclusiveMode {
                session_guid: "g".to_owned(),
            },
            IpcCommand::SetExclusiveMode {
                session_guid: String::new(),
            },
            IpcCommand::SetChatChannel {
                channel: "#mychannel".to_owned(),
            },
        ];
        for command in commands {
            let line = encode_command(&command).expect("encode");
            assert_eq!(decode_command(&line).expect("decode"), command);
        }
    }

    #[test]
    fn response_round_trips_through_json_lines() {
        let responses = vec![
            IpcResponse::Ok,
            IpcResponse::Pong,
            IpcResponse::StateSnapshot {
                json: "{\"master\":1.0}".to_owned(),
            },
            IpcResponse::Error {
                message: "boom".to_owned(),
            },
        ];
        for response in responses {
            let line = encode_response(&response).expect("encode");
            assert_eq!(decode_response(&line).expect("decode"), response);
        }
    }

    #[test]
    fn oversized_messages_are_rejected() {
        let huge = "x".repeat(MAX_MESSAGE_BYTES + 1);
        match decode_command(&huge) {
            Err(crate::IpcError::MessageTooLarge { size, max }) => {
                assert_eq!(size, MAX_MESSAGE_BYTES + 1);
                assert_eq!(max, MAX_MESSAGE_BYTES);
            },
            other => panic!("unexpected result: {other:?}"),
        }
    }

    #[test]
    fn empty_and_malformed_lines_are_rejected() {
        assert!(matches!(
            decode_command("   "),
            Err(crate::IpcError::Protocol { .. })
        ));
        assert!(matches!(
            decode_command("{\"command\":\"nope\"}"),
            Err(crate::IpcError::Json(_))
        ));
    }

    #[test]
    fn volume_is_clamped_and_non_finite_values_rejected() {
        assert_eq!(clamp_volume(0.5), Some(0.5));
        assert_eq!(clamp_volume(-1.0), Some(0.0));
        assert_eq!(clamp_volume(2.0), Some(1.0));
        assert_eq!(clamp_volume(f32::NAN), None);
        assert_eq!(clamp_volume(f32::INFINITY), None);
    }

    #[test]
    fn validation_rejects_bad_bus_and_empty_guid() {
        let bad_bus = IpcCommand::SetMasterVol {
            bus: "Headphones".to_owned(),
            volume: 0.5,
        };
        assert!(matches!(
            validate_command(&bad_bus),
            Err(IpcResponse::Error { .. })
        ));

        let empty_guid = IpcCommand::MuteSession {
            session_guid: String::new(),
            muted: true,
        };
        assert!(matches!(
            validate_command(&empty_guid),
            Err(IpcResponse::Error { .. })
        ));

        assert!(validate_command(&IpcCommand::Ping).is_ok());
        assert!(validate_command(&IpcCommand::GetState).is_ok());
    }

    #[test]
    fn soundboard_commands_validate_clip_bus_and_volume() {
        let good = IpcCommand::TriggerSoundboard {
            clip: "airhorn".to_owned(),
            bus: "Stream".to_owned(),
            volume: 0.8,
        };
        assert!(validate_command(&good).is_ok());
        assert!(validate_command(&IpcCommand::StopSoundboard).is_ok());
        assert!(validate_command(&IpcCommand::SetExclusiveMode {
            session_guid: "g".to_owned(),
        })
        .is_ok());
        assert!(validate_command(&IpcCommand::SetExclusiveMode {
            session_guid: String::new(),
        })
        .is_ok());

        let empty_clip = IpcCommand::TriggerSoundboard {
            clip: String::new(),
            bus: "Monitor".to_owned(),
            volume: 1.0,
        };
        assert!(matches!(
            validate_command(&empty_clip),
            Err(IpcResponse::Error { .. })
        ));
        let bad_bus = IpcCommand::TriggerSoundboard {
            clip: "airhorn".to_owned(),
            bus: "Rear".to_owned(),
            volume: 1.0,
        };
        assert!(matches!(
            validate_command(&bad_bus),
            Err(IpcResponse::Error { .. })
        ));
        let nan = IpcCommand::TriggerSoundboard {
            clip: "airhorn".to_owned(),
            bus: "Monitor".to_owned(),
            volume: f32::NAN,
        };
        assert!(matches!(
            validate_command(&nan),
            Err(IpcResponse::Error { .. })
        ));
    }

    #[test]
    fn a_response_past_the_cap_is_rejected() {
        let huge = format!("{{\"status\":\"ok\"}}{}", " ".repeat(MAX_MESSAGE_BYTES));
        assert!(huge.len() > MAX_MESSAGE_BYTES);
        assert!(matches!(
            decode_response(&huge),
            Err(crate::IpcError::MessageTooLarge { .. })
        ));
        // A response exactly at the cap is not rejected as oversized.
        let body = "{\"status\":\"ok\"}";
        let padded = format!("{body}{}", " ".repeat(MAX_MESSAGE_BYTES - body.len()));
        assert_eq!(padded.len(), MAX_MESSAGE_BYTES);
        assert!(matches!(decode_response(&padded), Ok(IpcResponse::Ok)));
    }

    #[test]
    fn set_volume_rejects_an_empty_session_guid() {
        let command = IpcCommand::SetVolume {
            session_guid: String::new(),
            volume: 0.5,
        };
        assert!(matches!(
            validate_command(&command),
            Err(IpcResponse::Error { .. })
        ));
        let ok = IpcCommand::SetVolume {
            session_guid: "guid-1".to_owned(),
            volume: 0.5,
        };
        assert!(validate_command(&ok).is_ok());
        // A non-finite or out-of-range volume is rejected for both setters.
        let nan = IpcCommand::SetVolume {
            session_guid: "guid-1".to_owned(),
            volume: f32::NAN,
        };
        assert!(validate_command(&nan).is_err());
        let master_nan = IpcCommand::SetMasterVol {
            bus: "Monitor".to_owned(),
            volume: f32::NAN,
        };
        assert!(validate_command(&master_nan).is_err());
    }

    #[test]
    fn request_channel_capacity_matches_the_specification() {
        assert_eq!(REQUEST_CHANNEL_CAPACITY, 64);
    }

    #[test]
    fn message_cap_and_reply_timeout_match_the_documented_limits() {
        // 64 KiB maximum message and a 2 s reply timeout (see
        // docs/implementation-notes.md).
        assert_eq!(MAX_MESSAGE_BYTES, 64 * 1024);
        assert_eq!(REPLY_TIMEOUT_MS, 2_000);
    }

    #[test]
    fn the_size_cap_counts_padding_as_well_as_payload() {
        // The cap applies to the raw line, not to the trimmed line: a
        // payload hidden behind enough whitespace to exceed the cap is
        // rejected as oversized rather than parsed.
        let padded = format!(
            "{}{}",
            " ".repeat(MAX_MESSAGE_BYTES),
            encode_command(&IpcCommand::Ping).expect("encode")
        );
        assert!(padded.len() > MAX_MESSAGE_BYTES);
        assert!(matches!(
            decode_command(&padded),
            Err(crate::IpcError::MessageTooLarge { .. })
        ));
    }

    #[test]
    fn a_message_at_the_cap_is_accepted_and_one_byte_more_is_rejected() {
        let payload = "x".repeat(MAX_MESSAGE_BYTES);
        assert!(decode_command(&payload).is_err_and(|e| match e {
            crate::IpcError::Protocol { .. } | crate::IpcError::Json(_) => true,
            _ => false,
        }));
        let oversized = "x".repeat(MAX_MESSAGE_BYTES + 1);
        assert!(matches!(
            decode_command(&oversized),
            Err(crate::IpcError::MessageTooLarge { .. })
        ));
    }

    #[test]
    fn set_bus_device_accepts_monitor_and_stream_in_any_case() {
        for bus in [
            "Monitor", "monitor", "MONITOR", "Stream", "stream", "StReAm",
        ] {
            for device_id in ["{0.0.0.00000000}.{speakers}", ""] {
                let command = IpcCommand::SetBusDevice {
                    bus: bus.to_owned(),
                    device_id: device_id.to_owned(),
                };
                assert!(validate_command(&command).is_ok(), "{bus} / {device_id:?}");
            }
        }
        let unknown = IpcCommand::SetBusDevice {
            bus: "Headphones".to_owned(),
            device_id: "x".to_owned(),
        };
        match validate_command(&unknown) {
            Err(IpcResponse::Error { message }) => {
                assert!(message.contains("Headphones"), "{message}");
            },
            other => panic!("expected an error, got {other:?}"),
        }
        let empty_bus = IpcCommand::SetBusDevice {
            bus: String::new(),
            device_id: "x".to_owned(),
        };
        assert!(validate_command(&empty_bus).is_err());
    }

    #[test]
    fn delete_profile_validates_the_name_like_rm_config() {
        assert!(validate_command(&IpcCommand::DeleteProfile {
            name: "Streaming".to_owned(),
        })
        .is_ok());
        for name in ["", "../evil", "a/b", "C:evil", "trailing."] {
            assert!(
                matches!(
                    validate_command(&IpcCommand::DeleteProfile {
                        name: name.to_owned(),
                    }),
                    Err(IpcResponse::Error { .. })
                ),
                "{name:?} should be rejected"
            );
        }
    }

    #[test]
    fn export_profile_requires_a_non_blank_path() {
        assert!(validate_command(&IpcCommand::ExportProfile {
            path: "C:/Users/me/profile.json".to_owned(),
        })
        .is_ok());
        for path in ["", "   ", "	"] {
            assert!(
                matches!(
                    validate_command(&IpcCommand::ExportProfile {
                        path: path.to_owned(),
                    }),
                    Err(IpcResponse::Error { .. })
                ),
                "{path:?} should be rejected"
            );
        }
    }

    #[test]
    fn set_channel_visible_requires_a_session_guid() {
        assert!(validate_command(&IpcCommand::SetChannelVisible {
            session_guid: "spotify.exe|1|{g}".to_owned(),
            visible: false,
        })
        .is_ok());
        assert!(matches!(
            validate_command(&IpcCommand::SetChannelVisible {
                session_guid: String::new(),
                visible: true,
            }),
            Err(IpcResponse::Error { .. })
        ));
    }

    #[test]
    fn device_and_profile_commands_round_trip_through_the_pipe_framing() {
        for command in [
            IpcCommand::SetBusDevice {
                bus: "Monitor".to_owned(),
                device_id: "{0.0.0.00000000}.{headset}".to_owned(),
            },
            IpcCommand::DeleteProfile {
                name: "Old".to_owned(),
            },
            IpcCommand::ExportProfile {
                path: "C:/Temp/export.toml".to_owned(),
            },
            IpcCommand::SetChannelVisible {
                session_guid: "g".to_owned(),
                visible: false,
            },
        ] {
            let line = encode_command(&command).expect("encode");
            assert!(line.ends_with('\n'));
            assert_eq!(decode_command(&line).expect("decode"), command);
        }
    }
}
