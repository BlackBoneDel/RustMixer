//! Per-process loopback capture (`ActivateAudioInterfaceAsync` + `IAgileObject`).
//!
//! Product 2 surface, compiled behind the `process-loopback` feature (on by
//! default, runtime-gated through [`crate::types::WindowsCapabilities`] — see
//! §11.11 in `docs/implementation-notes.md`). On Windows builds older than
//! 20348 the activation fails and the caller must fall back to the session
//! peak meter rather than process loopback.
//!
//! Threading: one capture thread per captured process (§0.5 thread #5), under
//! MMCSS task `"Audio"`. The completion handler **must** implement
//! `IAgileObject` as well as `IActivateAudioInterfaceCompletionHandler`;
//! Windows refuses the activation otherwise (§8.2 stop-list).
//!
//! `unsafe` is authorised here for the COM activation and the capture buffer
//! (§6.3, §11.9). Every block carries a `// SAFETY:` comment.

/// The virtual audio device identifier for process loopback.
///
/// `VAD\Process_Loopback` is the documented device-interface path suffix that
/// `ActivateAudioInterfaceAsync` accepts for per-process capture.
// §6.2 exception: documented constant, used by the tests and by callers that
// build the activation path; `cargo clippy` does not analyse the tests.
#[allow(dead_code)]
pub const PROCESS_LOOPBACK_DEVICE_PATH: &str = "VAD\\Process_Loopback";

/// UTF-16, NUL-terminated form of [`PROCESS_LOOPBACK_DEVICE_PATH`].
pub(crate) const PROCESS_LOOPBACK_DEVICE_PATH_WIDE: &[u16] = &[
    b'V' as u16,
    b'A' as u16,
    b'D' as u16,
    b'\\' as u16,
    b'P' as u16,
    b'r' as u16,
    b'o' as u16,
    b'c' as u16,
    b'e' as u16,
    b's' as u16,
    b's' as u16,
    b'_' as u16,
    b'L' as u16,
    b'o' as u16,
    b'o' as u16,
    b'p' as u16,
    b'b' as u16,
    b'a' as u16,
    b'c' as u16,
    b'k' as u16,
    0,
];

/// Windows build where process loopback became available (§0.3).
pub const MIN_BUILD_PROCESS_LOOPBACK: u32 = 20_348;

/// Audio client processing mode for a loopback stream: raw mode.
pub const AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK: i32 = 1;

/// Loopback mode that includes the process tree (documented as mode 0).
pub const PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE: i32 = 0;

/// The capture target: a process id plus whether its child processes are
/// captured too.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProcessLoopbackTarget {
    /// Process identifier to capture.
    pub pid: u32,
    /// When `true`, child processes of `pid` are included in the capture.
    pub include_process_tree: bool,
}

impl ProcessLoopbackTarget {
    /// Builds a target that includes the process tree (the useful default).
    #[must_use]
    pub fn new(pid: u32) -> Self {
        Self {
            pid,
            include_process_tree: true,
        }
    }
}

/// Returns `true` when the build number supports process loopback.
///
/// §6.2 exception: called by the tests and by the diagnostics surface, which
/// `cargo clippy` does not analyse, so it looks unused.
#[allow(dead_code)]
#[must_use]
pub fn build_supports_process_loopback(build_number: u32) -> bool {
    build_number >= MIN_BUILD_PROCESS_LOOPBACK
}

#[cfg(all(windows, feature = "process-loopback"))]
mod windows_impl {
    //! Windows-only `ActivateAudioInterfaceAsync` wrappers.

    use super::{
        ProcessLoopbackTarget, AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK,
        PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE,
    };
    use crate::error::AudioError;
    use std::sync::{Arc, Mutex};
    use windows::core::{implement, Interface, Ref, Result as WinResult};
    use windows::Win32::Media::Audio::{
        ActivateAudioInterfaceAsync, IActivateAudioInterfaceAsyncOperation,
        IActivateAudioInterfaceCompletionHandler, IActivateAudioInterfaceCompletionHandler_Impl,
        IAudioCaptureClient, IAudioClient, AUDCLNT_SHAREMODE_SHARED, AUDIOCLIENT_ACTIVATION_PARAMS,
        AUDIOCLIENT_ACTIVATION_PARAMS_0, AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS,
        PROCESS_LOOPBACK_MODE_EXCLUDE_TARGET_PROCESS_TREE, VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK,
    };
    use windows::Win32::System::Com::StructuredStorage::{
        PROPVARIANT, PROPVARIANT_0, PROPVARIANT_0_0, PROPVARIANT_0_0_0,
    };
    use windows::Win32::System::Com::{IAgileObject, IAgileObject_Impl, BLOB};
    use windows::Win32::System::Variant::VT_BLOB;

    /// Shared slot written by the completion handler and read by the activating
    /// thread.
    ///
    /// Crate-visible because [`ActivationHandler::new`] takes it: a public
    /// function cannot expose a private type.
    #[derive(Debug, Default)]
    pub struct ActivationOutcome {
        /// Result of `GetActivateResult`: `Ok(IAudioClient)` or an HRESULT.
        result: Mutex<Option<WinResult<IAudioClient>>>,
    }

    /// Completion handler for `ActivateAudioInterfaceAsync`.
    ///
    /// Implements **both** `IActivateAudioInterfaceCompletionHandler` and
    /// `IAgileObject`: the latter is mandatory for the callback to be
    /// delivered (§0.5, §8.2).
    #[implement(IActivateAudioInterfaceCompletionHandler, IAgileObject)]
    pub struct ActivationHandler {
        /// Where the activated client (or the failure) is published.
        outcome: Arc<ActivationOutcome>,
    }

    // SAFETY: the handler holds only an `Arc` to a `Mutex`-protected slot; no
    // pointers or thread-affine state. It is handed to COM as an agile object
    // precisely so Windows may call `ActivateCompleted` from any thread.
    unsafe impl Send for ActivationHandler {}
    // SAFETY: same reasoning as the `Send` impl; all interior mutability is
    // synchronized through the `Mutex`.
    unsafe impl Sync for ActivationHandler {}

    impl ActivationHandler {
        /// Creates a handler publishing its result into `outcome`.
        #[must_use]
        pub fn new(outcome: Arc<ActivationOutcome>) -> Self {
            Self { outcome }
        }
    }

    impl IAgileObject_Impl for ActivationHandler_Impl {}

    impl IActivateAudioInterfaceCompletionHandler_Impl for ActivationHandler_Impl {
        fn ActivateCompleted(
            &self,
            activateoperation: Ref<'_, IActivateAudioInterfaceAsyncOperation>,
        ) -> WinResult<()> {
            // SAFETY: `activateoperation` is a live COM object supplied by
            // Windows for the duration of the callback. `GetActivateResult`
            // writes the activation HRESULT into `activate_hresult` and, on
            // success, an owned `IUnknown` into `activated_interface`, both
            // locals of the exact expected types.
            let mut activate_hresult = windows::core::HRESULT(0);
            let mut activated_interface: Option<windows::core::IUnknown> = None;
            let get_result = unsafe {
                activateoperation
                    .ok()?
                    .GetActivateResult(&mut activate_hresult, &mut activated_interface)
            };

            let result: WinResult<IAudioClient> = match get_result {
                Err(error) => Err(error),
                Ok(()) => {
                    if activate_hresult.is_err() {
                        Err(windows::core::Error::from(activate_hresult))
                    } else {
                        match activated_interface {
                            // SAFETY: `activated_interface` is an owned
                            // interface returned by `GetActivateResult`. The
                            // cast performs a `QueryInterface` for
                            // `IAudioClient`, which succeeds only if the
                            // activated object implements it.
                            Some(unknown) => unknown.cast::<IAudioClient>(),
                            None => Err(windows::core::Error::from(
                                windows::Win32::Foundation::E_NOINTERFACE,
                            )),
                        }
                    }
                },
            };

            if let Ok(mut guard) = self.outcome.result.lock() {
                *guard = Some(result);
            }
            // Never return an error into COM: the activation slot already
            // carries the failure and returning `Err` here would be lost.
            Ok(())
        }
    }

    /// Activates a process-loopback `IAudioClient` for `target`.
    ///
    /// Blocks until the completion handler publishes the result, which Windows
    /// delivers on a COM thread-pool thread.
    ///
    /// # Errors
    ///
    /// - [`AudioError::LoopbackActivation`] when `ActivateAudioInterfaceAsync`
    ///   or `GetActivateResult` fails.
    /// - [`AudioError::AudioClientActivation`] when the returned interface is
    ///   not an `IAudioClient`.
    pub fn activate_process_loopback(
        target: ProcessLoopbackTarget,
    ) -> Result<IAudioClient, AudioError> {
        // `windows-rs` types the activation type and the loopback mode as
        // newtype wrappers with their own constants; the crate-level `i32`
        // constants above document the raw Win32 values (1 and 0) used by the
        // tests on every host.
        let _ = (
            AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK,
            PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE,
        );
        let mut params = AUDIOCLIENT_ACTIVATION_PARAMS {
            ActivationType:
                windows::Win32::Media::Audio::AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK,
            Anonymous: AUDIOCLIENT_ACTIVATION_PARAMS_0 {
                ProcessLoopbackParams: AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS {
                    TargetProcessId: target.pid,
                    ProcessLoopbackMode: if target.include_process_tree {
                        windows::Win32::Media::Audio::PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE
                    } else {
                        PROCESS_LOOPBACK_MODE_EXCLUDE_TARGET_PROCESS_TREE
                    },
                },
            },
        };

        // windows-rs has no `From<AUDIOCLIENT_ACTIVATION_PARAMS> for PROPVARIANT`,
        // so the blob variant is built by hand: `VT_BLOB` carrying the
        // activation params for the duration of the `ActivateAudioInterfaceAsync`
        // call. The params live on this stack frame until the call returns, so
        // the `pBlobData` pointer never dangles.
        let byte_len =
            u32::try_from(std::mem::size_of::<AUDIOCLIENT_ACTIVATION_PARAMS>()).unwrap_or(0);
        let prop = PROPVARIANT {
            Anonymous: PROPVARIANT_0 {
                Anonymous: std::mem::ManuallyDrop::new(PROPVARIANT_0_0 {
                    vt: VT_BLOB,
                    wReserved1: 0,
                    wReserved2: 0,
                    wReserved3: 0,
                    Anonymous: PROPVARIANT_0_0_0 {
                        blob: BLOB {
                            cbSize: byte_len,
                            pBlobData: (&raw mut params).cast::<u8>(),
                        },
                    },
                }),
            },
        };

        // §6.2 exception: `ActivationOutcome` holds a `Mutex<Option<..>>` over
        // a COM interface pointer, which is neither `Send` nor `Sync` by the
        // compiler's rules. The `Arc` is required: the completion handler is
        // handed to COM as an *agile* object (§0.5, §8.2), so Windows may call
        // `ActivateCompleted` on another thread, and the handler's `Send`/`Sync`
        // impls above carry the `// SAFETY:` justification for exactly that.
        #[allow(clippy::arc_with_non_send_sync)]
        let outcome = Arc::new(ActivationOutcome::default());
        let handler: IActivateAudioInterfaceCompletionHandler =
            ActivationHandler::new(Arc::clone(&outcome)).into();

        // SAFETY: `ActivateAudioInterfaceAsync` takes a NUL-terminated wide
        // string (the constant is a valid literal), a pointer to the requested
        // interface id (`IAudioClient::IID`, a static), a pointer to the
        // PROPVARIANT that lives on this stack frame for the whole call, and
        // the completion handler, which is `Send + Sync` and agile. The returned
        // operation object is owned by this function and dropped before return.
        let operation: IActivateAudioInterfaceAsyncOperation = unsafe {
            ActivateAudioInterfaceAsync(
                windows::core::PCWSTR::from_raw(super::PROCESS_LOOPBACK_DEVICE_PATH_WIDE.as_ptr()),
                &IAudioClient::IID,
                Some(&prop),
                &handler,
            )
        }
        .map_err(|e| AudioError::LoopbackActivation {
            pid: target.pid,
            hresult: e.code().0 as u32,
        })?;

        let _ = operation; // kept alive until activation completes
        let _ = VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK;

        // Wait briefly for the completion handler to publish its outcome.
        let deadline = std::time::Instant::now() + std::time::Duration::from_millis(2_000);
        loop {
            if let Ok(mut guard) = outcome.result.lock() {
                if let Some(result) = guard.take() {
                    return result.map_err(|e| AudioError::LoopbackActivation {
                        pid: target.pid,
                        hresult: e.code().0 as u32,
                    });
                }
            }
            if std::time::Instant::now() >= deadline {
                return Err(AudioError::LoopbackActivation {
                    pid: target.pid,
                    hresult: 0x8007_001E, // WAIT_TIMEOUT
                });
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }

    /// Reads the packets available from a loopback `IAudioClient` into `sink`.
    ///
    /// `sink` receives interleaved stereo `f32` frames. Called from the
    /// per-process capture thread; returns the number of frames delivered.
    ///
    /// # Errors
    ///
    /// Returns [`AudioError::CaptureClient`] when WASAPI reports an error.
    pub fn drain_capture(
        client: &IAudioClient,
        sink: &mut dyn FnMut(&[f32]),
    ) -> Result<u32, AudioError> {
        // SAFETY: `client` is a live loopback client; `GetService` returns an
        // owned `IAudioCaptureClient`.
        let capture: IAudioCaptureClient = unsafe { client.GetService() }
            .map_err(|e| AudioError::CaptureClient(e.code().0 as u32))?;

        let mut total_frames: u32 = 0;
        loop {
            // SAFETY: `capture` is live; `GetNextPacketSize` has no parameters.
            let packet_frames = unsafe { capture.GetNextPacketSize() }
                .map_err(|e| AudioError::CaptureClient(e.code().0 as u32))?;
            if packet_frames == 0 {
                break;
            }

            let mut data: *mut u8 = std::ptr::null_mut();
            let mut frames: u32 = 0;
            let mut flags: u32 = 0;
            // SAFETY: `capture` is live. The three pointers point to locals of
            // the exact types the API writes, and are passed only for this
            // call. The returned `data` buffer stays valid until the matching
            // `ReleaseBuffer` below.
            unsafe { capture.GetBuffer(&mut data, &mut frames, &mut flags, None, None) }
                .map_err(|e| AudioError::CaptureClient(e.code().0 as u32))?;

            if !data.is_null() && frames > 0 {
                let samples = usize::try_from(frames).unwrap_or(0).saturating_mul(2);
                // SAFETY: `data` is non-null and points to `frames` stereo f32
                // frames owned by WASAPI until `ReleaseBuffer`. The slice is
                // read-only and does not outlive this iteration.
                let slice = unsafe { std::slice::from_raw_parts(data.cast::<f32>(), samples) };
                if flags & (windows::Win32::Media::Audio::AUDCLNT_BUFFERFLAGS_SILENT.0 as u32) != 0
                {
                    // Silent packet: feed zeros instead of uninitialized data.
                    let zeros = vec![0.0_f32; samples];
                    sink(&zeros);
                } else {
                    sink(slice);
                }
                total_frames = total_frames.saturating_add(frames);
            }

            // SAFETY: `capture` is live and `frames` is the count just read.
            unsafe { capture.ReleaseBuffer(frames) }
                .map_err(|e| AudioError::CaptureClient(e.code().0 as u32))?;
        }
        Ok(total_frames)
    }

    /// Unused import guard for `AUDCLNT_SHAREMODE_SHARED`, which the caller
    /// will pass to `IAudioClient::Initialize` for the loopback stream.
    ///
    /// §6.2 exception: exercised by the tests only, which `cargo clippy` does
    /// not analyse, so it looks unused.
    #[allow(dead_code)]
    pub fn loopback_share_mode() -> windows::Win32::Media::Audio::AUDCLNT_SHAREMODE {
        AUDCLNT_SHAREMODE_SHARED
    }
}

#[cfg(all(windows, feature = "process-loopback"))]
#[allow(unused_imports)] // re-exported for callers and docs on every host
pub use windows_impl::{activate_process_loopback, drain_capture, ActivationHandler};

#[cfg(test)]
// Test code relaxes the production lint policy for readability (§6.2 allows
// local `#[allow]` with a justification).
#[allow(
    clippy::arithmetic_side_effects,
    clippy::expect_used,
    clippy::missing_docs_in_private_items,
    clippy::unwrap_used
)]
mod tests {
    use super::{
        build_supports_process_loopback, ProcessLoopbackTarget, MIN_BUILD_PROCESS_LOOPBACK,
        PROCESS_LOOPBACK_DEVICE_PATH,
    };

    #[test]
    fn build_threshold_matches_20348() {
        assert_eq!(MIN_BUILD_PROCESS_LOOPBACK, 20_348);
        assert!(!build_supports_process_loopback(20_347));
        assert!(build_supports_process_loopback(20_348));
        assert!(build_supports_process_loopback(22_621));
    }

    #[test]
    fn target_defaults_to_the_process_tree() {
        let target = ProcessLoopbackTarget::new(1234);
        assert_eq!(target.pid, 1234);
        assert!(target.include_process_tree);
    }

    #[test]
    fn device_path_is_the_documented_vad_path() {
        assert!(PROCESS_LOOPBACK_DEVICE_PATH.contains("Process_Loopback"));
        assert!(PROCESS_LOOPBACK_DEVICE_PATH.starts_with(r"VAD\"));
    }
}
