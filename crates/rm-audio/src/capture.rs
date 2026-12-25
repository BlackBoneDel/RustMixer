//! Per-process capture workers (§0.5 thread #5, Product 2).
//!
//! One [`CaptureWorker`] runs per captured session. On Windows it activates a
//! process-loopback `IAudioClient` with `ActivateAudioInterfaceAsync`
//! ([`crate::wasapi::capture`]), initializes it in shared loopback mode,
//! requests MMCSS `"Audio"`, and drains the capture packets into the SPSC ring
//! shared with the mixer.
//!
//! Runtime gating (§11.11): process loopback requires Windows build 20348+.
//! When [`crate::types::WindowsCapabilities::supports_process_loopback`] is
//! false — or the feature is compiled out — the worker refuses to start and
//! reports [`AudioError::InsufficientWindowsBuild`].
//!
//! Fault policy (§4.5): a process that exits or whose capture client fails ends
//! the worker cleanly; capture errors are never fatal to the engine.

use crate::error::AudioError;
use crate::mixer::{CaptureProducer, DEFAULT_CAPTURE_RING_FRAMES};
use crate::types::SessionId;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;

/// How often the capture loop polls for packets when no data is ready, in ms.
pub const CAPTURE_POLL_MS: u64 = 5;

/// How often the capture loop checks its stop flag while idle, in ms.
pub const CAPTURE_IDLE_TICK_MS: u64 = 20;

/// Handle to one running capture worker (thread #5 of §0.5).
pub struct CaptureWorker {
    /// Session being captured.
    session_id: SessionId,
    /// Process identifier being captured.
    pid: u32,
    /// Stop flag: 0 = run, 1 = stop. Written with `Release`, read `Acquire`.
    stop: Arc<AtomicU32>,
    /// Join handle of the worker thread.
    handle: Option<std::thread::JoinHandle<()>>,
}

impl std::fmt::Debug for CaptureWorker {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CaptureWorker")
            .field("session_id", &self.session_id)
            .field("pid", &self.pid)
            .field("running", &self.is_running())
            .finish()
    }
}

impl CaptureWorker {
    /// Spawns a capture worker for `session_id`/`pid` writing into `producer`.
    ///
    /// The worker owns the producer half of the ring for its whole lifetime
    /// (§1 SPSC rule: the producer is used by exactly this thread).
    ///
    /// # Errors
    ///
    /// - [`AudioError::InsufficientWindowsBuild`] when process loopback is not
    ///   available on this host (non-Windows builds or Windows < 20348).
    /// - [`AudioError::Unexpected`] when the thread cannot be spawned.
    pub fn spawn(
        session_id: SessionId,
        pid: u32,
        producer: CaptureProducer,
    ) -> Result<Self, AudioError> {
        let caps = crate::system::detect_windows_capabilities();
        if !caps.supports_process_loopback() {
            return Err(AudioError::InsufficientWindowsBuild {
                actual: caps.build_number,
                required: crate::wasapi::capture::MIN_BUILD_PROCESS_LOOPBACK,
                feature: "process-loopback",
            });
        }
        if pid == 0 {
            return Err(AudioError::LoopbackActivation { pid, hresult: 0 });
        }

        let stop = Arc::new(AtomicU32::new(0));
        let stop_for_thread = Arc::clone(&stop);
        let handle = std::thread::Builder::new()
            .name(format!("rm-capture-{pid}"))
            .spawn(move || capture_thread_main(session_id, pid, producer, stop_for_thread))
            .map_err(|source| AudioError::Unexpected(format!("capture thread spawn: {source}")))?;

        Ok(Self {
            session_id,
            pid,
            stop,
            handle: Some(handle),
        })
    }

    /// Returns `true` while the worker thread is running.
    #[must_use]
    pub fn is_running(&self) -> bool {
        self.stop.load(Ordering::Acquire) == 0
    }

    /// Returns the session this worker captures.
    #[must_use]
    pub fn session_id(&self) -> SessionId {
        self.session_id
    }

    /// Returns the process this worker captures.
    #[must_use]
    pub fn pid(&self) -> u32 {
        self.pid
    }

    /// Asks the worker to stop and waits for it to finish.
    pub fn stop(mut self) {
        self.stop.store(1, Ordering::Release);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for CaptureWorker {
    fn drop(&mut self) {
        self.stop.store(1, Ordering::Release);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

/// Returns the default ring capacity used for a new capture worker.
#[must_use]
pub fn default_ring_capacity() -> usize {
    DEFAULT_CAPTURE_RING_FRAMES
}

// ==============================================================================
// CAPTURE CONTROLLER
// ==============================================================================

/// Owns the live [`CaptureWorker`]s and keeps the [`CaptureHub`] in sync with
/// the sessions that should be captured.
///
/// The UI thread (or any supervisor) calls [`CaptureController::sync`] with the
/// current session registry whenever sessions appear or disappear: workers are
/// started for new sessions and stopped for sessions that went away. When
/// process loopback is unavailable (non-Windows hosts or Windows < 20348) the
/// controller records the reason and never starts a worker, so the engine keeps
/// working with silent channels (degraded, never fatal — §4.5).
pub struct CaptureController {
    /// Shared capture hub the workers' rings are registered with.
    hub: Arc<crate::mixer::CaptureHub>,
    /// Ring capacity used for each new capture.
    ring_frames: usize,
    /// Live workers keyed by session id.
    workers: std::collections::HashMap<SessionId, CaptureWorker>,
    /// Last failure reason, for the UI status line.
    last_error: Option<String>,
}

impl std::fmt::Debug for CaptureController {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CaptureController")
            .field("active", &self.workers.len())
            .field("last_error", &self.last_error)
            .finish()
    }
}

impl CaptureController {
    /// Creates a controller publishing rings into `hub`.
    #[must_use]
    pub fn new(hub: Arc<crate::mixer::CaptureHub>, ring_frames: usize) -> Self {
        Self {
            hub,
            ring_frames: ring_frames.max(1),
            workers: std::collections::HashMap::new(),
            last_error: None,
        }
    }

    /// Returns the number of live capture workers.
    #[must_use]
    pub fn active_captures(&self) -> usize {
        self.workers.len()
    }

    /// Returns the last capture failure message, if any.
    #[must_use]
    pub fn last_error(&self) -> Option<&str> {
        self.last_error.as_deref()
    }

    /// Starts a capture worker for `session_id`/`pid` if one is not running.
    ///
    /// Returns `true` when a new worker was started. A worker that refuses to
    /// start (for example because the OS build is too old) leaves the session
    /// uncaptured and stores the reason in [`CaptureController::last_error`].
    pub fn start(&mut self, session_id: SessionId, pid: u32) -> bool {
        if self.workers.contains_key(&session_id) {
            return false;
        }
        let producer = self.hub.register(session_id, pid, self.ring_frames);
        match CaptureWorker::spawn(session_id, pid, producer) {
            Ok(worker) => {
                self.workers.insert(session_id, worker);
                self.last_error = None;
                true
            },
            Err(error) => {
                self.hub.unregister(session_id);
                self.last_error = Some(error.to_string());
                tracing::warn!(%error, ?session_id, pid, "capture worker did not start");
                false
            },
        }
    }

    /// Stops the capture worker of `session_id` and removes its ring.
    ///
    /// Returns `true` when a worker was running.
    pub fn stop(&mut self, session_id: SessionId) -> bool {
        self.hub.unregister(session_id);
        match self.workers.remove(&session_id) {
            Some(worker) => {
                worker.stop();
                true
            },
            None => false,
        }
    }

    /// Stops every capture worker.
    pub fn stop_all(&mut self) {
        let workers: Vec<CaptureWorker> = self.workers.drain().map(|(_, worker)| worker).collect();
        for worker in workers {
            worker.stop();
        }
    }

    /// Reconciles the live workers with `sessions` (`session_id`, `pid` pairs).
    ///
    /// Workers whose session disappeared are stopped; sessions that have no
    /// worker and a non-zero `pid` get one. Returns the number of workers
    /// started.
    pub fn sync(&mut self, sessions: &[(SessionId, u32)]) -> usize {
        let stale: Vec<SessionId> = self
            .workers
            .keys()
            .filter(|id| !sessions.iter().any(|(session, _)| session == *id))
            .copied()
            .collect();
        for id in stale {
            self.stop(id);
        }
        let mut started = 0_usize;
        for (session_id, pid) in sessions {
            if *pid == 0 || self.workers.contains_key(session_id) {
                continue;
            }
            if self.start(*session_id, *pid) {
                started += 1;
            }
        }
        started
    }
}

impl Drop for CaptureController {
    fn drop(&mut self) {
        self.stop_all();
    }
}

/// Body of a capture worker thread.
fn capture_thread_main(
    session_id: SessionId,
    pid: u32,
    producer: CaptureProducer,
    stop: Arc<AtomicU32>,
) {
    #[cfg(all(windows, feature = "process-loopback"))]
    {
        let mmcss = crate::wasapi::render::RenderClient::enter_mmcss_audio();
        match run_windows_capture(pid, &producer, &stop) {
            Ok(()) => tracing::debug!(?session_id, pid, "capture worker finished"),
            Err(error) => {
                tracing::warn!(%error, ?session_id, pid, "capture worker stopped with an error");
            },
        }
        crate::wasapi::render::RenderClient::leave_mmcss_audio(mmcss);
    }
    #[cfg(not(all(windows, feature = "process-loopback")))]
    {
        let _ = (&producer, pid);
        while stop.load(Ordering::Acquire) == 0 {
            std::thread::sleep(std::time::Duration::from_millis(CAPTURE_IDLE_TICK_MS));
        }
        tracing::debug!(?session_id, pid, "capture worker is a no-op on this host");
    }
}

/// Runs the process-loopback capture loop for `pid` on the calling thread.
///
/// Blocks until `stop` is set, pushing interleaved stereo frames into
/// `producer` as the capture endpoint delivers them (§0.5 thread #3).
///
/// # Errors
///
/// Returns [`AudioError`] when the loopback device cannot be activated or the
/// capture client cannot be initialised.
#[cfg(all(windows, feature = "process-loopback"))]
fn run_windows_capture(
    pid: u32,
    producer: &CaptureProducer,
    stop: &Arc<AtomicU32>,
) -> Result<(), AudioError> {
    use crate::wasapi::capture::{activate_process_loopback, drain_capture, ProcessLoopbackTarget};
    use windows::Win32::Media::Audio::{
        AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_LOOPBACK, WAVEFORMATEX,
    };
    use windows::Win32::Media::Multimedia::WAVE_FORMAT_IEEE_FLOAT;

    let client = activate_process_loopback(ProcessLoopbackTarget::new(pid))?;

    let format = WAVEFORMATEX {
        wFormatTag: WAVE_FORMAT_IEEE_FLOAT as u16,
        nChannels: crate::types::CHANNELS,
        nSamplesPerSec: crate::types::SAMPLE_RATE_HZ,
        nAvgBytesPerSec: crate::types::SAMPLE_RATE_HZ * u32::from(crate::types::CHANNELS) * 4,
        nBlockAlign: crate::types::CHANNELS * 4,
        wBitsPerSample: 32,
        cbSize: 0,
    };
    let buffer_duration: i64 = i64::from(crate::types::BUFFER_FRAMES) * 10_000_000
        / i64::from(crate::types::SAMPLE_RATE_HZ);
    // SAFETY: `client` is a live loopback client; `format` lives on this stack
    // frame for the whole call; shared loopback mode needs no periodicity.
    unsafe {
        client
            .Initialize(
                AUDCLNT_SHAREMODE_SHARED,
                AUDCLNT_STREAMFLAGS_LOOPBACK,
                buffer_duration,
                0,
                &format,
                None,
            )
            .map_err(|e| AudioError::FormatNotSupported(format!("HRESULT {:#010x}", e.code().0)))?;
    }
    // SAFETY: `client` is live and initialized.
    unsafe { client.Start() }.map_err(|e| AudioError::CaptureClient(e.code().0 as u32))?;

    let mut last_error: Option<AudioError> = None;
    while stop.load(Ordering::Acquire) == 0 {
        match drain_capture(&client, &mut |samples| {
            let _ = producer.push_interleaved(samples);
        }) {
            Ok(0) => std::thread::sleep(std::time::Duration::from_millis(CAPTURE_POLL_MS)),
            Ok(_) => {},
            Err(error) => {
                // The captured process probably exited; leave the loop cleanly.
                last_error = Some(error);
                break;
            },
        }
    }
    // SAFETY: `client` is live and was started above.
    let _ = unsafe { client.Stop() };
    let _ = &last_error;
    Ok(())
}

#[cfg(test)]
// Test code relaxes the production lint policy for readability (§6.2 allows
// local `#[allow]` with a justification); tests use `expect` / `unwrap`
// (§4.1 permits them under `#[cfg(test)]`).
#[allow(
    clippy::arithmetic_side_effects,
    clippy::expect_used,
    clippy::missing_docs_in_private_items,
    clippy::panic,
    clippy::unwrap_used
)]
mod tests {
    use super::{default_ring_capacity, CaptureWorker};
    use crate::error::AudioError;
    use crate::types::SessionId;

    #[test]
    fn default_ring_capacity_matches_the_mixer_default() {
        assert_eq!(
            default_ring_capacity(),
            crate::mixer::DEFAULT_CAPTURE_RING_FRAMES
        );
    }

    #[test]
    fn capture_controller_refuses_and_reports_on_unsupported_hosts() {
        use super::CaptureController;
        let hub = std::sync::Arc::new(crate::mixer::CaptureHub::new());
        let mut controller = CaptureController::new(hub, 64);
        let id = SessionId::from_guid_str("controller-test");
        if !crate::system::detect_windows_capabilities().supports_process_loopback() {
            assert!(!controller.start(id, 4321));
            assert_eq!(controller.active_captures(), 0);
            assert!(controller.last_error().is_some());
            assert!(!controller.stop(id));
            controller.stop_all();
        }
    }

    #[test]
    fn capture_controller_sync_stops_sessions_that_disappeared() {
        use super::CaptureController;
        let hub = std::sync::Arc::new(crate::mixer::CaptureHub::new());
        let mut controller = CaptureController::new(std::sync::Arc::clone(&hub), 64);
        // With no workers running, syncing an empty list is a no-op.
        assert_eq!(controller.sync(&[]), 0);
        assert_eq!(controller.active_captures(), 0);
        let id = SessionId::from_guid_str("sync-test");
        // A zero pid is never captured (system session): no worker, no ring.
        assert_eq!(controller.sync(&[(id, 0)]), 0);
        assert_eq!(controller.active_captures(), 0);
        assert!(hub.active_captures().is_empty());
        controller.stop_all();
    }

    #[test]
    fn sync_skips_zero_pid_even_when_other_sessions_start() {
        use super::CaptureController;
        let hub = std::sync::Arc::new(crate::mixer::CaptureHub::new());
        let mut controller = CaptureController::new(std::sync::Arc::clone(&hub), 64);
        let live = SessionId::from_guid_str("live");
        let system = SessionId::from_guid_str("system");
        if crate::system::detect_windows_capabilities().supports_process_loopback() {
            return; // covered on Windows hosts
        }
        // Unsupported host: no worker starts either way, but the zero-pid
        // session must not even register a capture ring.
        assert_eq!(controller.sync(&[(system, 0)]), 0);
        assert_eq!(controller.active_captures(), 0);
        // The zero-pid session must be skipped before any start attempt, so it
        // registers no ring and records no failure.
        assert!(
            controller.last_error().is_none(),
            "zero-pid session reached start()"
        );
        assert!(hub.active_captures().is_empty());

        // A real pid does reach start(), which fails on this host and records
        // the reason (the degraded path of §4.5).
        assert_eq!(controller.sync(&[(live, 4242)]), 0);
        assert!(controller.last_error().is_some());
        assert!(hub.active_captures().is_empty());
        controller.stop_all();
    }

    #[test]
    fn capture_worker_requires_process_loopback_support() {
        let id = SessionId::from_guid_str("capture-test");
        let (producer, _consumer) = crate::mixer::capture_ring(64);
        // On a non-Windows host (or a Windows build < 20348) spawn refuses.
        if !crate::system::detect_windows_capabilities().supports_process_loopback() {
            assert!(matches!(
                CaptureWorker::spawn(id, 1234, producer),
                Err(AudioError::InsufficientWindowsBuild { .. })
            ));
        }
    }
}
