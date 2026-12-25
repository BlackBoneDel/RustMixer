//! Monitor Bus output loop: open → render → re-open on default-device change.
//!
//! §3.1 closes the engine configuration with: *"For hot changes (e.g. device
//! change), send `SessionEvent::DefaultDeviceChanged` and the engine restarts
//! the render client."* This module owns that restart:
//!
//! * [`crate::session`] reports the change (Windows notifies through
//!   `IMMNotificationClient::OnDefaultDeviceChanged`);
//! * the UI forwards it with [`crate::AudioEngine::on_default_device_changed`];
//! * the change is recorded in an [`OutputControl`], which the render loop
//!   checks once per 10 ms block;
//! * the render loop drops its `RenderClient`, opens a new one on the current
//!   endpoint and keeps feeding **the same mix** — nothing is rebuilt, so
//!   faders, DSP chains, capture rings, the soundboard and exclusive mode all
//!   survive the switch.
//!
//! The loop body is generic over [`OutputEndpoint`] so the restart policy —
//! including the "device is gone, keep retrying" case — is unit-tested on
//! every host, not only on Windows.

use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

/// How often the render loop checks for a device change or a stop request, in
/// milliseconds (one 10 ms render period).
// §6.2 exception: the loop polls on the endpoint event instead, so the constant
// documents the intended cadence and is read by the tests only.
#[allow(dead_code)]
pub const OUTPUT_POLL_MS: u64 = 10;

/// Delay before re-opening an endpoint that failed to open, in milliseconds.
///
/// Kept at the §9.2 retry cadence: three attempts one second apart per
/// device, then keep trying while the mixer runs — a missing endpoint must
/// never crash the application.
pub const REOPEN_RETRY_DELAY_MS: u64 = crate::wasapi::render::RENDER_RETRY_DELAY_MS;

/// Half of the generation counter's range (`u32::MAX / 2`, written out).
///
/// Used to decide "at or after" between two wrapped generation counters.
const HALF_GENERATION_RANGE: u32 = 2_147_483_647;

/// Shared control block between the engine handle (UI / COM threads) and the
/// Monitor Bus render thread.
///
/// Two atomics with `Release`/`Acquire` ordering (§3.1, §11.10): nothing here
/// blocks either side.
#[derive(Debug, Default)]
pub struct OutputControl {
    /// Bumped whenever the render client must be re-opened on the current
    /// endpoint (`SessionEvent::DefaultDeviceChanged`).
    restart_generation: AtomicU32,
    /// Bumped every time the render loop has opened an endpoint (the first
    /// time included), so callers can confirm a restart took effect.
    open_generation: AtomicU32,
    /// How many endpoints the loop has opened so far (diagnostics / tests).
    opens: AtomicU32,
}

impl OutputControl {
    /// Creates an idle control block.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Requests a restart of the render client on the current endpoint.
    ///
    /// Returns the new restart generation. The request is coalesced: several
    /// changes arriving before the loop notices cause one re-open.
    #[must_use]
    pub fn request_restart(&self) -> u32 {
        let next = self
            .restart_generation
            .load(Ordering::Acquire)
            .wrapping_add(1);
        self.restart_generation.store(next, Ordering::Release);
        next
    }

    /// Returns the restart generation requested so far.
    #[must_use]
    pub fn restart_generation(&self) -> u32 {
        self.restart_generation.load(Ordering::Acquire)
    }

    /// Returns `true` when the loop has not yet opened the endpoint asked for
    /// by the latest [`OutputControl::request_restart`].
    #[must_use]
    pub fn restart_pending(&self) -> bool {
        self.restart_generation() != self.open_generation.load(Ordering::Acquire)
    }

    /// Returns `true` once the loop has opened an endpoint at or after the
    /// restart generation `generation`.
    #[must_use]
    pub fn restart_completed(&self, generation: u32) -> bool {
        let opened = self.open_generation.load(Ordering::Acquire);
        // Signed modular distance: `opened` at or after `generation`, allowing
        // for counter wrap-around. `HALF_GENERATION_RANGE` is `u32::MAX / 2`
        // written out, so the comparison carries no arithmetic of its own.
        opened.wrapping_sub(generation) <= HALF_GENERATION_RANGE
    }

    /// Returns how many endpoints the loop has opened so far.
    #[must_use]
    pub fn open_count(&self) -> u32 {
        self.opens.load(Ordering::Acquire)
    }

    /// Records a successful open (render thread only).
    fn note_opened(&self, generation: u32) {
        self.open_generation.store(generation, Ordering::Release);
        let opens = self.opens.load(Ordering::Acquire).wrapping_add(1);
        self.opens.store(opens, Ordering::Release);
    }
}

/// One opened render endpoint: fills buffers from the mix until stopped.
///
/// `impl` for [`crate::wasapi::render::RenderClient`] (Windows) and for the
/// scripted endpoint of the tests.
pub trait OutputEndpoint {
    /// Renders blocks from `source` until `should_stop` returns `true`.
    ///
    /// `should_stop` is polled once per render period; returning `true` must
    /// make the call return promptly so the render client can be dropped and
    /// re-opened.
    ///
    /// # Errors
    ///
    /// Returns the error that ended the stream. A device change normally ends
    /// it with a WASAPI error; the loop re-opens either way.
    fn render(
        &mut self,
        source: &mut dyn crate::wasapi::render::RenderSource,
        should_stop: &dyn Fn() -> bool,
    ) -> Result<(), crate::error::AudioError>;
}

/// Opens the Monitor Bus endpoint requested by the configuration.
pub trait OutputOpener {
    /// Endpoint type produced by [`OutputOpener::open`].
    type Endpoint: OutputEndpoint;

    /// Opens the endpoint named by `device_id` (empty = system default).
    ///
    /// # Errors
    ///
    /// Returns the WASAPI error when the endpoint cannot be activated or
    /// rejects the internal format (§0.4).
    fn open(&self, device_id: &str) -> Result<Self::Endpoint, crate::error::AudioError>;
}

/// Opens the Windows render client for the Monitor Bus.
///
/// An empty `device_id` opens the current default render endpoint (the case
/// that follows `DefaultDeviceChanged`, §3.1); any other id opens that exact
/// endpoint.
#[derive(Debug, Default, Clone, Copy)]
pub struct WasapiOpener;

impl OutputOpener for WasapiOpener {
    type Endpoint = crate::wasapi::render::RenderClient;

    fn open(&self, device_id: &str) -> Result<Self::Endpoint, crate::error::AudioError> {
        if device_id.is_empty() {
            crate::wasapi::render::RenderClient::open_default()
        } else {
            crate::wasapi::render::RenderClient::open_device_by_id(device_id)
        }
    }
}

/// Runs the Monitor Bus render loop until `stop` is set.
///
/// The loop owns the mix and the endpoint lifecycle:
///
/// 1. opens the endpoint for the current `device_id` (empty = default) and
///    records the open in `control`;
/// 2. renders until the endpoint fails, a restart is requested through
///    `control` (§3.1 `DefaultDeviceChanged`), or `stop` is set;
/// 3. drops the endpoint and, unless stopped, goes back to 1.
///
/// A failed open is logged and retried every [`REOPEN_RETRY_DELAY_MS`] until
/// `stop` is set: the Monitor Bus goes silent but the application keeps
/// running (§4.5, §9.2).
pub fn run_output_loop<O: OutputOpener, S: crate::wasapi::render::RenderSource>(
    opener: &O,
    source: &mut S,
    device_id: &dyn Fn() -> String,
    control: &OutputControl,
    stop: &dyn Fn() -> bool,
    sleep: &dyn Fn(Duration),
) {
    loop {
        if stop() {
            return;
        }
        let generation = control.restart_generation();
        let wanted = device_id();
        let mut endpoint = match opener.open(&wanted) {
            Ok(endpoint) => endpoint,
            Err(error) => {
                tracing::error!(
                    %error,
                    device = if wanted.is_empty() { "<default>" } else { wanted.as_str() },
                    "cannot open the render endpoint; Monitor Bus is silent, retrying"
                );
                sleep(Duration::from_millis(REOPEN_RETRY_DELAY_MS));
                continue;
            },
        };
        control.note_opened(generation);

        // Poll once per render period: stop requests and device changes are
        // both observed within `OUTPUT_POLL_MS`.
        let should_stop = || stop() || control.restart_generation() != generation;
        if let Err(error) = endpoint.render(source, &should_stop) {
            if !stop() {
                tracing::warn!(%error, "render stream ended; re-opening the endpoint");
            }
        }
        // Dropping the endpoint releases the old device before the new open.
        drop(endpoint);

        if stop() {
            return;
        }
    }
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
    use super::{
        run_output_loop, OutputControl, OutputEndpoint, OutputOpener, WasapiOpener, OUTPUT_POLL_MS,
        REOPEN_RETRY_DELAY_MS,
    };
    use crate::error::AudioError;
    use crate::wasapi::render::RenderSource;
    use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    /// Mix stand-in counting how many blocks were rendered.
    #[derive(Default)]
    struct CountingSource {
        blocks: Arc<AtomicUsize>,
    }

    impl RenderSource for CountingSource {
        fn render_block(&mut self, out: &mut [f32], frames: usize) {
            for sample in out.iter_mut() {
                *sample = 0.25;
            }
            self.blocks.fetch_add(frames, Ordering::AcqRel);
        }
    }

    /// One scripted endpoint: renders `periods` periods, then fails or waits
    /// for `should_stop`, according to the script.
    #[derive(Clone, Copy)]
    enum Behaviour {
        /// Return an error immediately (device disappeared).
        FailNow,
        /// Render two periods, then return an error.
        FailAfter(u32),
        /// Render until `should_stop` (healthy device).
        RunUntilStopped,
    }

    struct ScriptedEndpoint {
        behaviour: Behaviour,
        rendered: Arc<AtomicUsize>,
    }

    impl OutputEndpoint for ScriptedEndpoint {
        fn render(
            &mut self,
            source: &mut dyn RenderSource,
            should_stop: &dyn Fn() -> bool,
        ) -> Result<(), AudioError> {
            let mut out = [0.0_f32; 4];
            match self.behaviour {
                Behaviour::FailNow => Err(AudioError::RenderClient(0x8889_0004)),
                Behaviour::FailAfter(periods) => {
                    for _ in 0..periods {
                        if should_stop() {
                            return Ok(());
                        }
                        source.render_block(&mut out, 2);
                        self.rendered.fetch_add(1, Ordering::AcqRel);
                    }
                    Err(AudioError::RenderClient(0x8889_0004))
                },
                Behaviour::RunUntilStopped => {
                    while !should_stop() {
                        source.render_block(&mut out, 2);
                        self.rendered.fetch_add(1, Ordering::AcqRel);
                    }
                    Ok(())
                },
            }
        }
    }

    /// Opener that plays a script and records every device it was asked for.
    #[derive(Clone)]
    struct ScriptedOpener {
        script: Arc<Mutex<Vec<Behaviour>>>,
        devices: Arc<Mutex<Vec<String>>>,
        rendered: Arc<AtomicUsize>,
        failures_left: Arc<AtomicU32>,
        on_open: Arc<dyn Fn(usize) + Send + Sync>,
    }

    impl ScriptedOpener {
        fn new(script: Vec<Behaviour>) -> Self {
            Self {
                script: Arc::new(Mutex::new(script)),
                devices: Arc::new(Mutex::new(Vec::new())),
                rendered: Arc::new(AtomicUsize::new(0)),
                failures_left: Arc::new(AtomicU32::new(0)),
                on_open: Arc::new(|_| {}),
            }
        }

        fn opened_devices(&self) -> Vec<String> {
            self.devices.lock().expect("devices").clone()
        }
    }

    impl OutputOpener for ScriptedOpener {
        type Endpoint = ScriptedEndpoint;

        fn open(&self, device_id: &str) -> Result<Self::Endpoint, AudioError> {
            let opened = {
                let mut devices = self.devices.lock().expect("devices");
                devices.push(device_id.to_owned());
                devices.len()
            };
            if self.failures_left.load(Ordering::Acquire) > 0 {
                self.failures_left.fetch_sub(1, Ordering::AcqRel);
                (self.on_open)(opened);
                return Err(AudioError::DeviceNotFound {
                    device_id: device_id.to_owned(),
                });
            }
            let behaviour = {
                let mut script = self.script.lock().expect("script");
                if script.is_empty() {
                    Behaviour::RunUntilStopped
                } else {
                    script.remove(0)
                }
            };
            (self.on_open)(opened);
            Ok(ScriptedEndpoint {
                behaviour,
                rendered: Arc::clone(&self.rendered),
            })
        }
    }

    fn no_sleep() -> impl Fn(Duration) {
        move |_| {}
    }

    #[test]
    fn output_control_tracks_requested_and_completed_restarts() {
        let control = OutputControl::new();
        assert_eq!(control.restart_generation(), 0);
        assert!(!control.restart_pending());
        assert!(control.restart_completed(0));
        assert_eq!(control.open_count(), 0);

        let generation = control.request_restart();
        assert_eq!(generation, 1);
        assert!(control.restart_pending());
        assert!(!control.restart_completed(1));
        assert!(control.restart_completed(0));

        // Two changes before the loop notices coalesce into one open.
        assert_eq!(control.request_restart(), 2);
        assert!(control.restart_pending());
        control.note_opened(2);
        assert!(!control.restart_pending());
        assert!(control.restart_completed(2));
        assert!(control.restart_completed(1));
        assert_eq!(control.open_count(), 1);
    }

    #[test]
    fn stop_before_the_first_open_returns_without_touching_the_device() {
        let opener = ScriptedOpener::new(vec![]);
        let mut source = CountingSource::default();
        let control = OutputControl::new();
        run_output_loop(
            &opener,
            &mut source,
            &String::new,
            &control,
            &|| true,
            &no_sleep(),
        );
        assert!(opener.opened_devices().is_empty());
        assert_eq!(source.blocks.load(Ordering::Acquire), 0);
        assert_eq!(control.open_count(), 0);
    }

    #[test]
    fn a_failing_stream_is_reopened_until_the_engine_stops() {
        let opener = ScriptedOpener::new(vec![
            Behaviour::FailNow,
            Behaviour::FailAfter(2),
            Behaviour::FailNow,
        ]);
        let mut source = CountingSource::default();
        let control = OutputControl::new();
        let stop_after = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&stop_after);
        let opener_for_hook = opener.clone();
        // Stop as soon as the fourth endpoint has been opened.
        let mut opener = opener;
        opener.on_open = Arc::new(move |opened| {
            counter.store(opened, Ordering::Release);
        });
        let stop_counter = Arc::clone(&stop_after);
        run_output_loop(
            &opener,
            &mut source,
            &String::new,
            &control,
            &move || stop_counter.load(Ordering::Acquire) >= 4,
            &no_sleep(),
        );
        // Every open asked for the default endpoint (empty id).
        assert_eq!(opener_for_hook.opened_devices().len(), 4);
        assert!(opener_for_hook
            .opened_devices()
            .iter()
            .all(String::is_empty));
        assert_eq!(control.open_count(), 4);
        // The two periods of the second endpoint reached the same mix.
        assert_eq!(source.blocks.load(Ordering::Acquire), 4);
    }

    #[test]
    fn a_failed_open_is_retried_until_it_succeeds() {
        let mut opener = ScriptedOpener::new(vec![Behaviour::FailAfter(1)]);
        opener.failures_left = Arc::new(AtomicU32::new(2));
        let opened = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&opened);
        opener.on_open = Arc::new(move |count| counter.store(count, Ordering::Release));
        let devices = Arc::clone(&opener.devices);
        let mut source = CountingSource::default();
        let control = OutputControl::new();
        let sleeps = Arc::new(AtomicUsize::new(0));
        let sleep_counter = Arc::clone(&sleeps);
        let stop_counter = Arc::clone(&opened);
        run_output_loop(
            &opener,
            &mut source,
            &|| "{0.0.0.00000000}.{speakers}".to_owned(),
            &control,
            &move || stop_counter.load(Ordering::Acquire) >= 4,
            &move |duration| {
                assert_eq!(duration, Duration::from_millis(REOPEN_RETRY_DELAY_MS));
                sleep_counter.fetch_add(1, Ordering::AcqRel);
            },
        );
        let asked = devices.lock().expect("devices").clone();
        assert_eq!(asked.len(), 4);
        assert!(asked.iter().all(|id| id == "{0.0.0.00000000}.{speakers}"));
        // Two failed opens → two waits; the third and fourth opened normally.
        assert_eq!(sleeps.load(Ordering::Acquire), 2);
        assert_eq!(control.open_count(), 2);
        assert_eq!(source.blocks.load(Ordering::Acquire), 2);
    }

    /// One endpoint that renders exactly one block and then returns.
    struct OneBlockEndpoint {
        blocks: Arc<AtomicUsize>,
    }

    impl OutputEndpoint for OneBlockEndpoint {
        fn render(
            &mut self,
            source: &mut dyn RenderSource,
            _should_stop: &dyn Fn() -> bool,
        ) -> Result<(), AudioError> {
            let mut out = [0.0_f32; 4];
            source.render_block(&mut out, 2);
            self.blocks.fetch_add(1, Ordering::AcqRel);
            Ok(())
        }
    }

    /// Opener for [`OneBlockEndpoint`] that records the restart generation
    /// seen at every open and runs `on_open` afterwards.
    #[derive(Clone)]
    struct OneBlockOpener {
        control: Arc<OutputControl>,
        generations: Arc<Mutex<Vec<u32>>>,
        blocks: Arc<AtomicUsize>,
        on_open: Arc<dyn Fn(usize) + Send + Sync>,
    }

    impl OutputOpener for OneBlockOpener {
        type Endpoint = OneBlockEndpoint;

        fn open(&self, _device_id: &str) -> Result<Self::Endpoint, AudioError> {
            let opened = {
                let mut generations = self.generations.lock().expect("generations");
                generations.push(self.control.restart_generation());
                generations.len()
            };
            (self.on_open)(opened);
            Ok(OneBlockEndpoint {
                blocks: Arc::clone(&self.blocks),
            })
        }
    }

    #[test]
    fn a_restart_request_reopens_the_client_and_keeps_the_same_mix() {
        let control = Arc::new(OutputControl::new());
        let opened = Arc::new(AtomicUsize::new(0));
        let opened_for_hook = Arc::clone(&opened);
        let control_for_hook = Arc::clone(&control);
        let opener = OneBlockOpener {
            control: Arc::clone(&control),
            generations: Arc::new(Mutex::new(Vec::new())),
            blocks: Arc::new(AtomicUsize::new(0)),
            on_open: Arc::new(move |count| {
                opened_for_hook.store(count, Ordering::Release);
                // Ask for a new device right after the first endpoint opened.
                if count == 1 {
                    control_for_hook.request_restart();
                }
            }),
        };
        let generations = Arc::clone(&opener.generations);
        let rendered = Arc::clone(&opener.blocks);
        let mut source = CountingSource::default();
        let blocks = Arc::clone(&source.blocks);
        // The engine stops once the endpoint for the new device is open.
        let stop_counter = Arc::clone(&opened);
        run_output_loop(
            &opener,
            &mut source,
            &String::new,
            &control,
            &move || stop_counter.load(Ordering::Acquire) >= 2,
            &no_sleep(),
        );
        // Two endpoints: the first on the original generation, the second on
        // the restarted one.
        assert_eq!(*generations.lock().expect("generations"), vec![0, 1]);
        assert_eq!(control.open_count(), 2);
        assert!(control.restart_completed(1));
        assert!(!control.restart_pending());
        // Both endpoints fed one and the same mix (nothing was rebuilt).
        assert_eq!(rendered.load(Ordering::Acquire), 2);
        assert_eq!(blocks.load(Ordering::Acquire), 4);
    }

    #[test]
    fn the_poll_and_retry_periods_follow_the_spec() {
        assert_eq!(OUTPUT_POLL_MS, 10);
        assert_eq!(REOPEN_RETRY_DELAY_MS, 1_000);
        assert_eq!(
            REOPEN_RETRY_DELAY_MS,
            crate::wasapi::render::RENDER_RETRY_DELAY_MS
        );
    }

    /// Records the delays the loop asks for and the device ids it opened.
    #[derive(Default)]
    struct SleepLog {
        total_ms: AtomicUsize,
        calls: AtomicUsize,
    }

    #[test]
    fn a_restart_requested_while_the_device_is_missing_is_served_by_the_next_open() {
        // The endpoint fails to open once, then opens and renders one period.
        // A restart requested while the open fails must not be lost: the loop
        // re-opens and the first successful open serves the new generation.
        let mut opener = ScriptedOpener::new(vec![Behaviour::FailAfter(1)]);
        opener.failures_left = Arc::new(AtomicU32::new(1));
        let opened = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&opened);
        let control = Arc::new(OutputControl::new());
        let control_for_hook = Arc::clone(&control);
        opener.on_open = Arc::new(move |count| {
            counter.store(count, Ordering::Release);
            if count == 1 {
                // The default device changed while the first endpoint failed.
                control_for_hook.request_restart();
            }
        });
        let devices = Arc::clone(&opener.devices);
        let mut source = CountingSource::default();
        let stop_counter = Arc::clone(&opened);
        let control_for_loop = Arc::clone(&control);
        run_output_loop(
            &opener,
            &mut source,
            &String::new,
            &control_for_loop,
            &move || stop_counter.load(Ordering::Acquire) >= 3,
            &no_sleep(),
        );
        assert_eq!(devices.lock().expect("devices").len(), 3);
        // One open failed, two succeeded.
        assert_eq!(control.open_count(), 2);
        // The successful opens served the generation requested in between.
        assert!(!control.restart_pending());
        assert_eq!(control.restart_generation(), 1);
        assert!(control.restart_completed(1));
    }

    #[test]
    fn the_endpoint_id_is_read_again_for_every_reopen() {
        // The device can change between two opens (`set_monitor_device`); the
        // loop must ask the closure every time instead of caching the id.
        let opener = ScriptedOpener::new(vec![
            Behaviour::FailNow,
            Behaviour::FailNow,
            Behaviour::FailNow,
        ]);
        let devices = Arc::clone(&opener.devices);
        let asked = Arc::new(AtomicUsize::new(0));
        let asked_for_id = Arc::clone(&asked);
        let control = OutputControl::new();
        let mut source = CountingSource::default();
        let asked_for_stop = Arc::clone(&asked);
        run_output_loop(
            &opener,
            &mut source,
            &move || {
                let nth = asked_for_id.fetch_add(1, Ordering::AcqRel);
                format!("device-{nth}")
            },
            &control,
            &move || asked_for_stop.load(Ordering::Acquire) >= 3,
            &no_sleep(),
        );
        let ids = devices.lock().expect("devices").clone();
        assert_eq!(
            ids,
            vec![
                "device-0".to_owned(),
                "device-1".to_owned(),
                "device-2".to_owned()
            ]
        );
    }

    #[test]
    fn a_failed_open_waits_the_documented_delay_before_the_next_attempt() {
        let mut opener = ScriptedOpener::new(vec![Behaviour::FailNow]);
        opener.failures_left = Arc::new(AtomicU32::new(3));
        let opened = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&opened);
        opener.on_open = Arc::new(move |count| counter.store(count, Ordering::Release));
        let log = Arc::new(SleepLog::default());
        let log_for_sleep = Arc::clone(&log);
        let stop_counter = Arc::clone(&opened);
        let mut source = CountingSource::default();
        let control = OutputControl::new();
        run_output_loop(
            &opener,
            &mut source,
            &String::new,
            &control,
            &move || stop_counter.load(Ordering::Acquire) >= 4,
            &move |duration| {
                log_for_sleep.total_ms.fetch_add(
                    usize::try_from(duration.as_millis()).unwrap_or(0),
                    Ordering::AcqRel,
                );
                log_for_sleep.calls.fetch_add(1, Ordering::AcqRel);
            },
        );
        // Three failed opens, one successful one: three waits of one second.
        assert_eq!(log.calls.load(Ordering::Acquire), 3);
        assert_eq!(
            log.total_ms.load(Ordering::Acquire),
            3 * usize::try_from(REOPEN_RETRY_DELAY_MS).unwrap_or(0)
        );
        assert_eq!(control.open_count(), 1);
    }

    #[test]
    fn the_wasapi_opener_asks_for_the_default_or_the_named_endpoint() {
        // On non-Windows hosts the real opener always fails; the important part
        // is that it fails with a device error instead of panicking, for both
        // the default endpoint (empty id) and a named one.
        let default = super::WasapiOpener.open("");
        let named = super::WasapiOpener.open("{0.0.0.00000000}.{speakers}");
        #[cfg(windows)]
        {
            // A machine without that exact endpoint reports it as missing; the
            // default one may or may not exist in a CI runner.
            let _ = default;
            assert!(named.is_err());
        }
        #[cfg(not(windows))]
        {
            assert!(default.is_err());
            assert!(named.is_err());
        }
    }
}
