//! WASAPI render client (`IAudioRenderClient`) for the Monitor Bus.
//!
//! Thread #3 of §0.5 runs this loop at MMCSS task `"Audio"` (never
//! `"Pro Audio"`). The loop owns one `IAudioClient` in shared mode, pulls
//! 480-frame stereo `f32` blocks from the mixer callback and writes them to the
//! endpoint.
//!
//! `unsafe` is authorised here for the `IAudioRenderClient` raw buffer (§6.3,
//! §11.9). Every block carries a `// SAFETY:` comment.
//!
//! On non-Windows hosts [`RenderClient`] is a compile-only stand-in whose
//! constructors fail with [`crate::error::AudioError::FormatNotSupported`].
//!
//! Fault policy (§9.2): a permanently failing `IAudioRenderClient` is retried
//! three times, one second apart; if it still fails the engine reports the
//! error to the UI and keeps delivering silence — it never crashes.

/// Number of transient render failures tolerated before the loop reports a
/// permanent failure (§9.2).
pub const MAX_RENDER_RETRIES: u32 = 3;

/// Delay between render retries: one second, in milliseconds (§9.2).
pub const RENDER_RETRY_DELAY_MS: u64 = 1_000;

/// Frames per render buffer: 480 = 10 ms at 48 kHz (§0.4).
pub const RENDER_BUFFER_FRAMES: u32 = crate::types::BUFFER_FRAMES;

/// Frame count of a render block as `usize`, saturating on 16-bit targets.
///
/// §6.2 exception: called by the mixer and the tests through the public
/// re-export; unused in this particular compilation unit.
#[allow(dead_code)]
#[must_use]
pub fn render_buffer_frames_usize() -> usize {
    usize::try_from(RENDER_BUFFER_FRAMES).unwrap_or(0)
}

/// Function that fills one block of interleaved stereo `f32` samples
/// (`(out, frames)`).
///
/// Used where the producer of the block is not a [`RenderSource`] value — the
/// Stream Bus loop, which polls its drift switch between two blocks.
pub type BlockFiller<'a> = dyn FnMut(&mut [f32], usize) + 'a;

/// Trait for the object that fills one interleaved stereo block of `f32`
/// samples on the audio thread.
///
/// Implemented by the engine (per-channel mix + master DSP chain). It runs on
/// thread #3 and must be allocation-free and lock-free.
pub trait RenderSource: Send {
    /// Fills `out` (length `2 * frames`, interleaved L/R) with the next block.
    ///
    /// Implementations overwrite every sample. Returning from this function
    /// must be wait-free; it is called from the real-time render loop.
    fn render_block(&mut self, out: &mut [f32], frames: usize);
}

/// Upper bound on a render loop iteration while waiting for buffer space.
pub const RENDER_SLEEP_MS: u32 = 5;

#[cfg(windows)]
mod windows_impl {
    //! Windows-only WASAPI render wrappers.

    use super::{RenderSource, MAX_RENDER_RETRIES, RENDER_BUFFER_FRAMES, RENDER_RETRY_DELAY_MS};
    use crate::error::AudioError;
    use crate::types::{BUFFER_FRAMES, CHANNELS, SAMPLE_RATE_HZ};
    use windows::Win32::Foundation::HANDLE;
    use windows::Win32::Media::Audio::{
        eConsole, eRender, IAudioClient, IAudioRenderClient, IMMDeviceEnumerator,
        MMDeviceEnumerator, AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
        WAVEFORMATEX,
    };
    use windows::Win32::Media::Multimedia::WAVE_FORMAT_IEEE_FLOAT;
    use windows::Win32::System::Com::{CoCreateInstance, CLSCTX_ALL};
    use windows::Win32::System::Threading::{
        AvRevertMmThreadCharacteristics, AvSetMmThreadCharacteristicsW,
    };
    use windows::Win32::System::Threading::{CreateEventW, WaitForSingleObject};

    /// Builds the canonical 48 kHz / stereo / f32 `WAVEFORMATEX` that
    /// RustMixer requests from WASAPI (`WAVE_FORMAT_IEEE_FLOAT`, 32-bit).
    ///
    /// The struct is placed on the stack and only borrowed for the
    /// `IAudioClient::Initialize` call, so no heap allocation is needed.
    #[must_use]
    pub fn stereo_f32_format() -> WAVEFORMATEX {
        let block_align = CHANNELS * 4; // 2 channels * 4 bytes per f32 sample
        let avg_bytes_per_sec = SAMPLE_RATE_HZ * u32::from(block_align);
        WAVEFORMATEX {
            wFormatTag: WAVE_FORMAT_IEEE_FLOAT as u16,
            nChannels: CHANNELS,
            nSamplesPerSec: SAMPLE_RATE_HZ,
            nAvgBytesPerSec: avg_bytes_per_sec,
            nBlockAlign: block_align,
            wBitsPerSample: 32,
            cbSize: 0,
        }
    }

    /// Raw `IAudioClient` + `IAudioRenderClient` pair in shared mode on the
    /// default render endpoint.
    ///
    /// Construction happens on the COM/MTA thread; `start`/`stop`/`render_once`
    /// are called from the audio thread after `IAudioClient::Start`.
    pub struct RenderClient {
        /// `IAudioClient` used for padding checks and Start/Stop.
        client: IAudioClient,
        /// Render client used to fill the endpoint buffer.
        render: IAudioRenderClient,
        /// Frames per endpoint buffer, queried from the device.
        buffer_frames: u32,
        /// Event signalled by WASAPI on each period when event-driven.
        event: HANDLE,
    }

    // The render client is only used by the audio thread that owns it; the COM
    // reference count makes the interface pointer safe to drop on another
    // thread, and no concurrent calls are made.
    unsafe impl Send for RenderClient {}

    impl RenderClient {
        /// Opens the default render endpoint in shared mode, event-driven,
        /// with a 480-frame buffer at 48 kHz stereo f32.
        ///
        /// # Errors
        ///
        /// - [`AudioError::EnumeratorCreate`] when the device enumerator fails.
        /// - [`AudioError::DeviceNotFound`] when there is no default render device.
        /// - [`AudioError::AudioClientActivation`] when `IAudioClient` cannot be
        ///   activated.
        /// - [`AudioError::FormatNotSupported`] when the device rejects the
        ///   canonical format.
        pub fn open_default() -> Result<Self, AudioError> {
            // SAFETY: `CoCreateInstance` takes a class id, an optional outer
            // object (`None`) and a context mask; it returns an owned COM
            // reference or an error. Nothing is dereferenced here, and the
            // enumerator is stored immediately so its lifetime is tied to the
            // stack frame.
            let enumerator: IMMDeviceEnumerator =
                unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) }
                    .map_err(|e| AudioError::EnumeratorCreate(e.code().0 as u32))?;

            // SAFETY: `enumerator` is a live COM object. The call returns an
            // owned `IMMDevice` reference that is dropped (released) when the
            // local goes out of scope on any error path below.
            let device =
                unsafe { enumerator.GetDefaultAudioEndpoint(eRender, eConsole) }.map_err(|e| {
                    AudioError::DeviceNotFound {
                        device_id: format!(
                            "default console render device (HRESULT {:#010x})",
                            e.code().0
                        ),
                    }
                })?;

            // SAFETY: `device` is live; `Activate` returns an owned
            // `IAudioClient` reference for the requested interface id.
            let client: IAudioClient = unsafe { device.Activate(CLSCTX_ALL, None) }
                .map_err(|e| AudioError::AudioClientActivation(e.code().0 as u32))?;

            // SAFETY: `client` is live. `Initialize` reads the format pointed
            // to by `format`, which lives on this stack frame for the whole
            // call; the buffer duration is 10 ms in 100 ns units and the
            // periodicity is 0 for a shared-mode event-driven stream.
            let format = stereo_f32_format();
            let buffer_duration = i64::from(BUFFER_FRAMES) * 10_000_000 / i64::from(SAMPLE_RATE_HZ);
            unsafe {
                client
                    .Initialize(
                        AUDCLNT_SHAREMODE_SHARED,
                        AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
                        buffer_duration,
                        0,
                        &format,
                        None,
                    )
                    .map_err(|e| {
                        AudioError::FormatNotSupported(format!("HRESULT {:#010x}", e.code().0))
                    })?;
            }

            // SAFETY: `client` is live and initialized. `GetBufferSize` returns
            // the endpoint buffer length in frames.
            let buffer_frames = unsafe { client.GetBufferSize() }
                .map_err(|e| AudioError::AudioClientActivation(e.code().0 as u32))?;

            // SAFETY: `client` is live and initialized. `GetService` performs a
            // QueryInterface for `IAudioRenderClient` and returns an owned
            // reference.
            let render: IAudioRenderClient = unsafe { client.GetService() }
                .map_err(|e| AudioError::RenderClient(e.code().0 as u32))?;

            // SAFETY: `CreateEventW` returns a new, unowned-by-COM HANDLE with
            // default security and auto-reset semantics. `None` name and
            // `false` initial state are valid. The handle is stored in the
            // struct and closed in `Drop`.
            let event = unsafe { CreateEventW(None, false, false, windows::core::PCWSTR::null()) }
                .map_err(|e| AudioError::RenderClient(e.code().0 as u32))?;

            // SAFETY: `client` is live and `event` is a valid event handle
            // created above. `SetEventHandle` records the handle inside WASAPI;
            // the handle stays alive until `RenderClient::drop`.
            unsafe { client.SetEventHandle(event) }
                .map_err(|e| AudioError::RenderClient(e.code().0 as u32))?;

            Ok(Self {
                client,
                render,
                buffer_frames,
                event,
            })
        }

        /// Opens a specific render endpoint by `IMMDevice` id in shared mode,
        /// using the same stream format and flags as [`RenderClient::open_default`].
        ///
        /// Used by the Stream Bus thread to target the `"RustMixer Stream"`
        /// virtual device or the user-selected `stream_device_id`.
        ///
        /// # Errors
        ///
        /// - [`AudioError::DeviceNotFound`] when the id does not resolve.
        /// - [`AudioError::AudioClientActivation`] when `IAudioClient` cannot be
        ///   activated.
        /// - [`AudioError::FormatNotSupported`] when the device rejects the
        ///   canonical format.
        /// - [`AudioError::RenderClient`] when the render service/event fails.
        pub fn open_device_by_id(device_id: &str) -> Result<Self, AudioError> {
            // SAFETY: `CoCreateInstance` has no pointer parameters that could
            // dangle; see `open_default`.
            let enumerator: IMMDeviceEnumerator =
                unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) }
                    .map_err(|e| AudioError::EnumeratorCreate(e.code().0 as u32))?;

            let wide_id = windows::core::HSTRING::from(device_id);
            // SAFETY: `enumerator` is live and the wide string is alive for the
            // whole call; the returned device is an owned reference.
            let device = unsafe { enumerator.GetDevice(&wide_id) }.map_err(|e| {
                AudioError::DeviceNotFound {
                    device_id: format!("{device_id} (HRESULT {:#010x})", e.code().0),
                }
            })?;

            // SAFETY: `device` is live; `Activate` returns an owned
            // `IAudioClient` for the requested interface id.
            let client: IAudioClient = unsafe { device.Activate(CLSCTX_ALL, None) }
                .map_err(|e| AudioError::AudioClientActivation(e.code().0 as u32))?;

            let format = stereo_f32_format();
            let buffer_duration = i64::from(BUFFER_FRAMES) * 10_000_000 / i64::from(SAMPLE_RATE_HZ);
            // SAFETY: `client` is live, `format` lives on this stack frame for
            // the whole call, shared mode event-driven with 10 ms buffers.
            unsafe {
                client
                    .Initialize(
                        AUDCLNT_SHAREMODE_SHARED,
                        AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
                        buffer_duration,
                        0,
                        &format,
                        None,
                    )
                    .map_err(|e| {
                        AudioError::FormatNotSupported(format!("HRESULT {:#010x}", e.code().0))
                    })?;
            }

            // SAFETY: `client` is live and initialized.
            let buffer_frames = unsafe { client.GetBufferSize() }
                .map_err(|e| AudioError::AudioClientActivation(e.code().0 as u32))?;

            // SAFETY: `client` is live; `GetService` returns an owned
            // `IAudioRenderClient`.
            let render: IAudioRenderClient = unsafe { client.GetService() }
                .map_err(|e| AudioError::RenderClient(e.code().0 as u32))?;

            // SAFETY: `CreateEventW` returns a new handle owned by this struct.
            let event = unsafe { CreateEventW(None, false, false, windows::core::PCWSTR::null()) }
                .map_err(|e| AudioError::RenderClient(e.code().0 as u32))?;

            // SAFETY: `client` is live and `event` is valid until `Drop`.
            unsafe { client.SetEventHandle(event) }
                .map_err(|e| AudioError::RenderClient(e.code().0 as u32))?;

            Ok(Self {
                client,
                render,
                buffer_frames,
                event,
            })
        }

        /// Requests MMCSS scheduling for the current thread at task `"Audio"`.
        ///
        /// Returns the MMCSS task handle, or `None` when MMCSS is unavailable
        /// (the loop still works, just without real-time priority).
        #[must_use]
        pub fn enter_mmcss_audio() -> Option<HANDLE> {
            let mut task_index: u32 = 0;
            // SAFETY: `AvSetMmThreadCharacteristicsW` takes a NUL-terminated
            // UTF-16 task name and a pointer to a `u32` that receives the task
            // index. The wide string literal is alive for the whole call and
            // `task_index` is a local of the exact expected type. The returned
            // handle is owned by the caller and reverted with
            // `AvRevertMmThreadCharacteristics`.
            let handle = unsafe {
                AvSetMmThreadCharacteristicsW(windows::core::w!("Audio"), &mut task_index)
            };
            if handle.is_ok() {
                handle.ok()
            } else {
                None
            }
        }

        /// Leaves MMCSS scheduling, releasing the handle from
        /// [`RenderClient::enter_mmcss_audio`].
        pub fn leave_mmcss_audio(handle: Option<HANDLE>) {
            if let Some(handle) = handle {
                // SAFETY: `handle` came from a successful
                // `AvSetMmThreadCharacteristicsW` call and has not been
                // reverted yet (ownership was moved into this function).
                unsafe {
                    let _ = AvRevertMmThreadCharacteristics(handle);
                }
            }
        }

        /// Starts the stream.
        ///
        /// # Errors
        ///
        /// Returns [`AudioError::RenderClient`] when `IAudioClient::Start` fails.
        pub fn start(&self) -> Result<(), AudioError> {
            // SAFETY: `self.client` is live and initialized.
            unsafe { self.client.Start() }.map_err(|e| AudioError::RenderClient(e.code().0 as u32))
        }

        /// Stops the stream.
        ///
        /// # Errors
        ///
        /// Returns [`AudioError::RenderClient`] when `IAudioClient::Stop` fails.
        pub fn stop(&self) -> Result<(), AudioError> {
            // SAFETY: `self.client` is live and initialized.
            unsafe { self.client.Stop() }.map_err(|e| AudioError::RenderClient(e.code().0 as u32))
        }

        /// Returns the endpoint buffer length in frames.
        ///
        /// §6.2 exception: part of the endpoint surface the tests exercise,
        /// which `cargo clippy` does not analyse.
        #[allow(dead_code)]
        #[must_use]
        pub fn buffer_frames(&self) -> u32 {
            self.buffer_frames
        }

        /// Fills and releases one endpoint buffer of at most `frames` frames.
        ///
        /// Returns the number of frames written, or an error when WASAPI
        /// reports one. Called only from the render loop thread.
        ///
        /// # Errors
        ///
        /// Returns [`AudioError::RenderClient`] for any failing WASAPI call.
        ///
        /// §6.2 exception: the render loop calls [`Self::render_once_with`]
        /// directly, so this convenience wrapper is exercised by the tests
        /// only and `cargo clippy` does not analyse test targets.
        #[allow(dead_code)]
        pub fn render_once(
            &self,
            source: &mut dyn RenderSource,
            frames: u32,
        ) -> Result<u32, AudioError> {
            self.render_once_with(&mut |out, count| source.render_block(out, count), frames)
        }

        /// Like [`RenderClient::render_once`], but the block producer is any
        /// function that fills `out` (see [`super::BlockFiller`]).
        ///
        /// # Errors
        ///
        /// Same as [`RenderClient::render_once`].
        pub fn render_once_with(
            &self,
            fill: &mut super::BlockFiller<'_>,
            frames: u32,
        ) -> Result<u32, AudioError> {
            if frames == 0 {
                return Ok(0);
            }
            // SAFETY: `self.render` is live. `GetBuffer(frames)` returns a
            // pointer to a contiguous endpoint buffer of `frames` stereo frames
            // that stays valid until the matching `ReleaseBuffer`; the pointer
            // is used only inside this function before `ReleaseBuffer` runs.
            let raw = unsafe { self.render.GetBuffer(frames) }
                .map_err(|e| AudioError::RenderClient(e.code().0 as u32))?;
            if raw.is_null() {
                return Err(AudioError::RenderClient(0x8000_4047)); // AUDCLNT_E_BUFFER_ERROR
            }

            let sample_count = usize::try_from(frames).unwrap_or(0).saturating_mul(2);
            // SAFETY: `raw` is non-null (checked above) and points to
            // `frames * 2 * size_of::<f32>()` writable bytes owned by WASAPI
            // for the duration of the call. `sample_count` is the exact sample
            // count for stereo f32 frames. The slice does not outlive the
            // borrow; `ReleaseBuffer` is called before returning on both paths.
            let buffer = unsafe { std::slice::from_raw_parts_mut(raw.cast::<f32>(), sample_count) };
            fill(buffer, usize::try_from(frames).unwrap_or(0));

            // SAFETY: `self.render` is live and `frames` is the same count
            // passed to `GetBuffer`. `AUDCLNT_BUFFERFLAGS` is 0 for a full
            // buffer write.
            if let Err(error) = unsafe { self.render.ReleaseBuffer(frames, 0) } {
                return Err(AudioError::RenderClient(error.code().0 as u32));
            }
            Ok(frames)
        }

        /// Waits for the next WASAPI buffer period, up to `timeout_ms`.
        #[must_use]
        pub fn wait_for_period(&self, timeout_ms: u32) -> bool {
            // SAFETY: `self.event` is a valid, live auto-reset event handle
            // created in `open_default` and closed in `Drop`.
            let result = unsafe { WaitForSingleObject(self.event, timeout_ms) };
            result == windows::Win32::Foundation::WAIT_OBJECT_0
        }

        /// Runs the render loop until `should_stop` returns `true`.
        ///
        /// Pulls blocks of up to `RENDER_BUFFER_FRAMES` frames from `source`,
        /// retrying transient failures up to [`MAX_RENDER_RETRIES`] times.
        ///
        /// # Errors
        ///
        /// Returns [`AudioError::RenderClient`] when the stream fails
        /// permanently or cannot be started.
        pub fn run(
            &self,
            source: &mut dyn RenderSource,
            should_stop: impl Fn() -> bool,
        ) -> Result<(), AudioError> {
            self.run_shared(std::sync::Mutex::new(source), should_stop)
        }

        /// Runs the render loop with the source behind a [`std::sync::Mutex`].
        ///
        /// Identical to [`RenderClient::run`], except that the caller keeps
        /// shared ownership of the source, so the same mix can be fed to a new
        /// render client after a device change (§3.1). The lock is taken once
        /// per 10 ms block and never contended (one render thread owns it).
        ///
        /// # Errors
        ///
        /// Same as [`RenderClient::run`].
        pub fn run_shared(
            &self,
            source: std::sync::Mutex<&mut dyn RenderSource>,
            should_stop: impl Fn() -> bool,
        ) -> Result<(), AudioError> {
            let mut source = source;
            let mut fill = |out: &mut [f32], frames: usize| match source.get_mut() {
                Ok(guard) => guard.render_block(out, frames),
                // A poisoned lock means a panic inside the mix; the render
                // loop keeps delivering silence instead of unwinding (§4.6).
                Err(poisoned) => poisoned.into_inner().render_block(out, frames),
            };
            self.run_with(&mut fill, should_stop)
        }

        /// Runs the render loop until `should_stop` returns `true`, filling
        /// every endpoint buffer through `fill`.
        ///
        /// Identical to [`RenderClient::run`], except that the caller supplies
        /// the block producer instead of a [`RenderSource`]. The Stream Bus
        /// thread uses it so it can apply a drift switch between two blocks.
        /// The filler is taken by `&mut` because a [`super::BlockFiller`] is an
        /// `FnMut` and calling it needs exclusive access.
        ///
        /// # Errors
        ///
        /// Same as [`RenderClient::run`].
        pub fn run_with(
            &self,
            fill: &mut super::BlockFiller<'_>,
            should_stop: impl Fn() -> bool,
        ) -> Result<(), AudioError> {
            self.start()?;
            let mut consecutive_failures: u32 = 0;
            while !should_stop() {
                // Wait for the endpoint to signal a free buffer period.
                let _ = self.wait_for_period(super::RENDER_SLEEP_MS);
                // SAFETY: `self.client` is live and started.
                let padding = match unsafe { self.client.GetCurrentPadding() } {
                    Ok(value) => value,
                    Err(error) => {
                        consecutive_failures = consecutive_failures.saturating_add(1);
                        if consecutive_failures > MAX_RENDER_RETRIES {
                            return Err(AudioError::RenderClient(error.code().0 as u32));
                        }
                        std::thread::sleep(std::time::Duration::from_millis(RENDER_RETRY_DELAY_MS));
                        continue;
                    },
                };
                let available = self.buffer_frames.saturating_sub(padding);
                let frames = available.min(RENDER_BUFFER_FRAMES);
                if frames == 0 {
                    continue;
                }
                let rendered = self.render_once_with(fill, frames);
                match rendered {
                    Ok(_) => consecutive_failures = 0,
                    Err(error) => {
                        consecutive_failures = consecutive_failures.saturating_add(1);
                        if consecutive_failures > MAX_RENDER_RETRIES {
                            return Err(error);
                        }
                        std::thread::sleep(std::time::Duration::from_millis(RENDER_RETRY_DELAY_MS));
                    },
                }
            }
            let _ = self.stop();
            Ok(())
        }
    }

    impl super::super::output::OutputEndpoint for RenderClient {
        fn render(
            &mut self,
            source: &mut dyn RenderSource,
            should_stop: &dyn Fn() -> bool,
        ) -> Result<(), AudioError> {
            self.run(source, should_stop)
        }
    }

    impl Drop for RenderClient {
        fn drop(&mut self) {
            // Stop is best-effort; a device that disappeared may reject it.
            // SAFETY: `self.client` is still live during `Drop`.
            let _ = unsafe { self.client.Stop() };
            // SAFETY: `self.event` is a valid HANDLE created by `CreateEventW`
            // and owned exclusively by this struct; it is closed exactly once.
            let _ = unsafe { windows::Win32::Foundation::CloseHandle(self.event) };
        }
    }
}

#[cfg(not(windows))]
pub use non_windows::RenderClient;
#[cfg(windows)]
pub use windows_impl::RenderClient;

/// The exact 48 kHz stereo f32 format requested from WASAPI, exposed on all
/// hosts for documentation and tests.
///
/// §6.2 exception: called by the tests only, which `cargo clippy` does not
/// analyse, so it looks unused.
#[allow(dead_code)]
#[must_use]
pub fn internal_format_description() -> &'static str {
    "48000 Hz, stereo, 32-bit float IEEE (shared mode, event-driven)"
}

#[cfg(not(windows))]
mod non_windows {
    //! Compile-only stand-in used on non-Windows hosts.

    use super::RenderSource;
    use crate::error::AudioError;

    /// Stub render client so `rm-audio` type-checks on non-Windows CI hosts.
    #[derive(Debug)]
    pub struct RenderClient;

    impl RenderClient {
        /// Always fails on non-Windows hosts.
        ///
        /// # Errors
        ///
        /// Always returns [`AudioError::FormatNotSupported`]; WASAPI is
        /// Windows-only.
        pub fn open_default() -> Result<Self, AudioError> {
            Err(AudioError::FormatNotSupported(
                "WASAPI render is only available on Windows".to_owned(),
            ))
        }

        /// Always fails on non-Windows hosts.
        ///
        /// # Errors
        ///
        /// Always returns [`AudioError::FormatNotSupported`]; WASAPI is
        /// Windows-only.
        pub fn open_device_by_id(_device_id: &str) -> Result<Self, AudioError> {
            Err(AudioError::FormatNotSupported(
                "WASAPI render is only available on Windows".to_owned(),
            ))
        }

        /// No-op stub.
        ///
        /// # Errors
        ///
        /// Never fails.
        pub fn start(&self) -> Result<(), AudioError> {
            Ok(())
        }

        /// No-op stub.
        ///
        /// # Errors
        ///
        /// Never fails.
        pub fn stop(&self) -> Result<(), AudioError> {
            Ok(())
        }

        /// Returns the endpoint buffer length in frames (always the spec value).
        #[must_use]
        pub fn buffer_frames(&self) -> u32 {
            super::RENDER_BUFFER_FRAMES
        }

        /// No-op stub that fills nothing.
        ///
        /// # Errors
        ///
        /// Never fails.
        pub fn render_once(
            &self,
            _source: &mut dyn RenderSource,
            _frames: u32,
        ) -> Result<u32, AudioError> {
            Ok(0)
        }

        /// Always reports no period.
        #[must_use]
        pub fn wait_for_period(&self, _timeout_ms: u32) -> bool {
            false
        }

        /// Stops immediately.
        ///
        /// # Errors
        ///
        /// Never fails.
        pub fn run(
            &self,
            _source: &mut dyn RenderSource,
            _should_stop: impl Fn() -> bool,
        ) -> Result<(), AudioError> {
            Ok(())
        }

        /// Stops immediately (compile-only host).
        ///
        /// # Errors
        ///
        /// Never fails.
        pub fn run_shared(
            &self,
            _source: std::sync::Mutex<&mut dyn RenderSource>,
            _should_stop: impl Fn() -> bool,
        ) -> Result<(), AudioError> {
            Ok(())
        }

        /// Stops immediately (compile-only host).
        ///
        /// # Errors
        ///
        /// Never fails.
        pub fn run_with(
            &self,
            _fill: &mut super::BlockFiller<'_>,
            _should_stop: impl Fn() -> bool,
        ) -> Result<(), AudioError> {
            Ok(())
        }
    }

    impl crate::wasapi::output::OutputEndpoint for RenderClient {
        /// Stops immediately (compile-only host).
        ///
        /// # Errors
        ///
        /// Never fails.
        fn render(
            &mut self,
            _source: &mut dyn RenderSource,
            _should_stop: &dyn Fn() -> bool,
        ) -> Result<(), AudioError> {
            Ok(())
        }
    }
}

/// `WAVE_FORMAT_EXTENSIBLE` helper: returns the 16-byte channel mask suffix
/// used for a stereo pair (front left + front right).
///
/// §6.2 exception: called by the tests and by the `WAVE_FORMAT_EXTENSIBLE`
/// path on the other build, so it is unused in this compilation.
#[allow(dead_code)]
#[must_use]
pub fn stereo_channel_mask() -> u32 {
    0x1 | 0x2
}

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
        internal_format_description, render_buffer_frames_usize, stereo_channel_mask, RenderClient,
        MAX_RENDER_RETRIES, RENDER_BUFFER_FRAMES, RENDER_RETRY_DELAY_MS,
    };

    #[test]
    fn render_buffer_is_480_frames() {
        assert_eq!(RENDER_BUFFER_FRAMES, 480);
        assert_eq!(render_buffer_frames_usize(), 480);
    }

    #[test]
    fn retry_policy_is_three_retries_one_second_apart() {
        assert_eq!(MAX_RENDER_RETRIES, 3);
        assert_eq!(RENDER_RETRY_DELAY_MS, 1_000);
    }

    #[test]
    fn stereo_mask_has_left_and_right_bits() {
        assert_eq!(stereo_channel_mask(), 0x3);
    }

    #[test]
    fn format_description_mentions_the_canonical_parameters() {
        let text = internal_format_description();
        assert!(text.contains("48000"));
        assert!(text.contains("stereo"));
        assert!(text.contains("float"));
    }

    #[test]
    fn the_render_client_stub_reports_that_wasapi_is_windows_only() {
        // On Linux/macOS CI the stub exists so the crate type-checks; every
        // constructor reports the platform limitation instead of panicking.
        let default = RenderClient::open_default();
        let named = RenderClient::open_device_by_id("device");
        #[cfg(not(windows))]
        {
            assert!(matches!(
                default,
                Err(crate::error::AudioError::FormatNotSupported(_))
            ));
            assert!(matches!(
                named,
                Err(crate::error::AudioError::FormatNotSupported(_))
            ));
            // The stand-in loop entry points return immediately without
            // touching any device.
            let mut client = RenderClient;
            let mut out = [0.0_f32; 4];
            let mut filled = 0_usize;
            let mut fill = |out: &mut [f32], frames: usize| {
                out.fill(0.5);
                filled += frames;
            };
            assert!(client.run_with(&mut fill, || true).is_ok());
            assert_eq!(filled, 0);
            assert!(client.start().is_ok());
            assert!(client.stop().is_ok());
            assert_eq!(client.buffer_frames(), RENDER_BUFFER_FRAMES);
            assert!(!client.wait_for_period(1));
        }
        #[cfg(windows)]
        {
            // On Windows the constructors talk to the real WASAPI stack; a CI
            // runner may or may not have a render endpoint, so only check that
            // neither call panics.
            let _ = default;
            let _ = named;
        }
    }

    #[test]
    fn run_with_accepts_a_block_filler_that_is_not_a_render_source() {
        // `run_with` exists so the Stream Bus loop can poll its drift switch
        // between blocks; the closure shape is part of the public surface.
        let mut blocks = 0_usize;
        let mut fill = |_out: &mut [f32], frames: usize| {
            blocks += frames;
        };
        #[cfg(not(windows))]
        {
            // The stand-in client is a unit struct with no device behind it, so
            // the call returns immediately without running the filler.
            let mut client = RenderClient;
            assert!(client.run_with(&mut fill, || true).is_ok());
            assert_eq!(blocks, 0);
        }
        #[cfg(windows)]
        {
            // On Windows `RenderClient` can only be built from a real endpoint,
            // which a CI runner may not have. Naming the filler's type against
            // the signature checks the coercion the same way the stub call does.
            let filler: &mut super::BlockFiller<'_> = &mut fill;
            let _ = filler;
            assert_eq!(blocks, 0);
        }
    }
}
