//! RustMixer desktop application entry point (§0.5 thread #1 — UI thread, STA).
//!
//! Bootstraps the process: tracing, configuration paths, Windows capability
//! detection (`OnceLock<WindowsCapabilities>`, §0.3), the audio engine and the
//! Slint window. The Slint event loop runs on the main thread and never calls
//! WASAPI directly; every audio interaction goes through `rm-audio`.

// ============================================================================
// CLIPPY POLICY — canonical §6.2
// ============================================================================
#![deny(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    clippy::cast_precision_loss,
    clippy::arithmetic_side_effects,
    clippy::missing_docs_in_private_items,
    clippy::must_use_candidate,
    clippy::missing_errors_doc,
    clippy::missing_panics_doc,
)]
#![warn(
    clippy::todo,
    clippy::dbg_macro,
    clippy::print_stdout,
    clippy::print_stderr,
    clippy::pedantic,
    clippy::nursery,
)]
#![allow(
    clippy::module_name_repetitions,
    // §6.2 crate exception: Slint handlers can be long.
    clippy::too_many_lines,
)]

// Slint-generated code is not lint-clean; the lints are capped at warn level
// for the generated module only (the binary keeps the canonical deny policy).
#[allow(
    clippy::all,
    clippy::pedantic,
    clippy::nursery,
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    clippy::cast_precision_loss,
    clippy::missing_docs_in_private_items,
    clippy::must_use_candidate,
    clippy::missing_errors_doc,
    clippy::missing_panics_doc,
)]
mod ui {
    //! Re-export of the Rust API generated from `ui/main.slint`.

    slint::include_modules!();
}

mod app;
mod audio_bridge;
mod config_bridge;
mod dsp_editor;
mod hotkeys;

use crate::app::ChannelsRefresh;
use crate::ui::{MainWindow, TrayIcon};
use anyhow::Context;
use once_cell::sync::OnceLock;
use parking_lot::Mutex;
use rm_audio::types::{AudioEngineConfig, WindowsCapabilities};
use rm_audio::{detect_windows_capabilities, AudioEngine};
use std::sync::Arc;
use std::time::Duration;

/// Windows capabilities detected once at startup (§0.3).
static WIN_CAPS: OnceLock<WindowsCapabilities> = OnceLock::new();

/// How often the UI refresh timer runs, in milliseconds.
///
/// The audio thread updates `AtomicF32` meters without notifying the UI, so the
/// UI thread polls the shared state at 20 Hz (well below the 60 Hz redraw rate
/// and cheap enough to keep idle CPU under the §9.3 budget).
const UI_REFRESH_MS: u64 = 50;

fn main() -> anyhow::Result<()> {
    init_tracing()?;

    // §0.3: detect Windows capabilities once and keep them for the lifetime of
    // the process. The set() failure is only possible if main ran twice.
    let caps = *WIN_CAPS.get_or_init(detect_windows_capabilities);
    tracing::info!(
        build = caps.build_number,
        major = caps.major,
        minor = caps.minor,
        process_loopback = caps.process_loopback_available,
        "Windows capabilities detected"
    );

    // §11.11: `process-loopback` stays compiled in by default during Product 1
    // but is only enabled at runtime when the OS build supports it.
    let stream_bus_enabled = cfg!(feature = "process-loopback") && caps.supports_process_loopback();

    let paths = app::default_paths()?;
    let state = Arc::new(Mutex::new(
        app::AppState::new(paths, app::DEFAULT_PROFILE_NAME, stream_bus_enabled)
            .context("loading the active profile")?,
    ));

    // The engine validates the configuration on construction and is kept alive
    // for the whole run. Its master fader/mute handles are attached to the UI
    // state so user writes reach the audio thread through `Release`/`Acquire`
    // atomics (§0.5, §3.1).
    let engine = Arc::new(
        AudioEngine::new(AudioEngineConfig::default()).context("creating the audio engine")?,
    );
    tracing::debug!(config = ?engine.config(), "audio engine handle created");

    // Session event channel: `bounded(64)` + `try_send` (§3.1, §0.5). The COM
    // thread will emit on the sender; the UI drains the receiver on its timer.
    let (session_tx, session_rx) =
        crossbeam_channel::bounded(rm_audio::session::SESSION_EVENT_CHANNEL_CAPACITY);
    engine.set_session_event_sender(session_tx.clone());

    // Thread #2 of §0.5: COM/MTA session discovery on the default render
    // endpoint. Session discovery is degradable: when the thread cannot start
    // the mixer stays usable with the profile's channels only.
    let session_thread = match rm_audio::session::SessionThread::spawn(
        session_tx,
        engine.registry(),
    ) {
        Ok(thread) => Some(thread),
        Err(error) => {
            tracing::warn!(%error, "session discovery thread unavailable");
            None
        }
    };

    {
        let mut state_guard = state.lock();
        state_guard.attach_engine(
            engine.master_volume(),
            engine.master_muted(),
            engine.stream_volume(),
            engine.stream_muted(),
        );
        state_guard.attach_registry(engine.registry());
        state_guard.attach_meters(engine.master_meters());
        let dsp_engine = Arc::clone(&engine);
        state_guard.attach_dsp_sink(app::DspSink::new(move |id, config| {
            dsp_engine.set_channel_dsp_config(id, config);
        }));
    }

    // Starting the render loop is degradable (§9.2): a missing endpoint is
    // logged and the UI keeps running with silent output.
    if let Err(error) = engine.start() {
        tracing::warn!(%error, "audio engine did not start; continuing silently");
    }

    // §0.9 crash recovery: a leftover run marker means the previous process
    // died without a clean close. The watchdog restored the session volumes;
    // the UI reports `CrashRecovered` on the status line.
    let (watchdog_state, recovered_from_crash) = match rm_config::types::RustMixerPaths::from_env() {
        Ok(paths) => rm_audio::WatchdogState::begin(&paths.logs, std::process::id()),
        Err(_) => (rm_audio::WatchdogState::disabled(), false),
    };
    if recovered_from_crash {
        tracing::warn!("previous run did not close cleanly; reporting crash recovery");
        state.lock().apply_session_event(&rm_audio::types::SessionEvent::CrashRecovered);
    }

    let ui = MainWindow::new().context("creating the Slint main window")?;
    {
        let state = state.lock();
        state.sync_to_window(&ui);
    }
    app::wire_callbacks(&ui, Arc::clone(&state));

    // Product 2 capture controller (thread #5 supervisor): keeps one process
    // loopback worker per live session, gated on the Windows build (§11.11).
    let capture_controller = Arc::new(Mutex::new(rm_audio::CaptureController::new(
        engine.capture_hub(),
        rm_audio::mixer::DEFAULT_CAPTURE_RING_FRAMES,
    )));

    // Product 3 IPC surface: the named pipe server is optional and degradable
    // (§4.5). It is compiled only with the `ipc-api` feature, but the drain
    // hook is always compiled so the timer code stays uniform.
    #[cfg(feature = "ipc-api")]
    let ipc_server = match rm_ipc::server::IpcServer::start() {
        Ok(server) => {
            tracing::info!("IPC named pipe server started");
            Some(Arc::new(server))
        }
        Err(error) => {
            tracing::warn!(%error, "IPC named pipe unavailable; continuing without it");
            None
        }
    };

    // Periodic UI refresh (meters and level read-outs from the shared atomics).
    // `channels_dirty` lets the audio bridge request a channel-model rebuild
    // without the timer having to diff the whole list on every tick.
    let channels_dirty = Arc::new(Mutex::new(ChannelsRefresh::idle()));
    // Sessions whose DSP config has already been published to the engine.
    let synced_dsp = Arc::new(Mutex::new(std::collections::HashSet::<rm_audio::types::SessionId>::new()));
    let refresh_timer = slint::Timer::default();
    {
        let state = Arc::clone(&state);
        let ui_weak = ui.as_weak();
        let channels_dirty = Arc::clone(&channels_dirty);
        let capture_controller = Arc::clone(&capture_controller);
        let engine_registry = engine.registry();
        let engine_for_timer = Arc::clone(&engine);
        let synced_dsp = Arc::clone(&synced_dsp);
        #[cfg(feature = "ipc-api")]
        let ipc_server = ipc_server.clone();
        refresh_timer.start(
            slint::TimerMode::Repeated,
            Duration::from_millis(UI_REFRESH_MS),
            move || {
                let Some(ui) = ui_weak.upgrade() else {
                    return;
                };
                let mut refresh_channels = channels_dirty.lock().take();
                let mut state = state.lock();
                // Drain at most 16 session events per tick so a burst can never
                // stall the UI thread (§0.5: never block on the channel).
                for _ in 0..16 {
                    let Ok(event) = session_rx.try_recv() else {
                        break;
                    };
                    // A session auto-configured from a saved profile publishes
                    // that profile's DSP chain to the mixer.
                    if let rm_audio::types::SessionEvent::AutoConfigured { id, profile } = &event {
                        engine_for_timer.set_channel_dsp_config(*id, profile.dsp);
                        synced_dsp.lock().insert(*id);
                    }
                    // A brand-new session starts from its saved DSP chain (the
                    // editor's map is authoritative once the user edits it).
                    if let rm_audio::types::SessionEvent::Appeared { id, guid, .. } = &event {
                        let saved = state.dsp_config_for_guid(&guid.0);
                        engine_for_timer.set_channel_dsp_config(*id, saved);
                        synced_dsp.lock().insert(*id);
                    }
                    if state.apply_session_event(&event) {
                        refresh_channels = true;
                        channels_dirty.lock().mark_dirty();
                        ui.set_status_text(state.status_text.as_str().into());
                    }
                }
                // Reconcile process-loopback capture workers with the live
                // sessions (starts/stops threads on session appear/disappear).
                let sessions: Vec<(rm_audio::types::SessionId, u32)> = engine_registry
                    .snapshot()
                    .iter()
                    .map(|channel| (channel.session_id, channel.pid))
                    .collect();
                let started = capture_controller.lock().sync(&sessions);
                if started > 0 {
                    tracing::info!(started, "process-loopback capture workers started");
                }
                // Publish each newly seen session's DSP configuration once so
                // the mixer builds its chain from the profile (default now;
                // the DSP editor will publish edited configs on change).
                let fresh_ids: Vec<rm_audio::types::SessionId> = state
                    .channels
                    .iter()
                    .filter_map(|channel| channel.session_id)
                    .filter(|id| !synced_dsp.lock().contains(id))
                    .collect();
                for id in fresh_ids {
                    let saved = state
                        .channels
                        .iter()
                        .find(|channel| channel.session_id == Some(id))
                        .and_then(|channel| channel.session_guid.as_deref())
                        .map_or_else(rm_dsp::types::DspConfig::default, |guid| {
                            state.dsp_config_for_guid(guid)
                        });
                    engine_for_timer.set_channel_dsp_config(id, saved);
                    synced_dsp.lock().insert(id);
                }
                #[cfg(feature = "ipc-api")]
                if let Some(server) = &ipc_server {
                    while let Some(request) = server.try_recv() {
                        let response = handle_ipc_request(&mut state, request.command);
                        let _ = request.reply.send(response);
                    }
                }
                state.refresh_engine_meters();
                state.refresh_meters(&ui, refresh_channels);
            },
        );
    }

    // Step 9: system tray icon + menu. The tray shares the event loop with the
    // main window; failing to create it must not abort the application.
    let tray = match TrayIcon::new() {
        Ok(tray) => {
            let ui_weak = ui.as_weak();
            tray.on_show_window(move || {
                if let Some(ui) = ui_weak.upgrade() {
                    let _ = ui.show();
                }
            });
            let ui_weak = ui.as_weak();
            let state_for_tray = Arc::clone(&state);
            tray.on_quit_requested(move || {
                if let Err(error) = state_for_tray.lock().save_on_close() {
                    tracing::error!(%error, "failed to save profile from tray quit");
                }
                if let Some(ui) = ui_weak.upgrade() {
                    let _ = ui.hide();
                }
            });
            let ui_weak = ui.as_weak();
            let state_for_tray = Arc::clone(&state);
            tray.on_toggle_monitor_mute(move || {
                let mut state = state_for_tray.lock();
                if state.toggle_master_mute("Monitor") {
                    if let Some(ui) = ui_weak.upgrade() {
                        ui.set_master_monitor_muted(state.master_monitor_muted);
                    }
                }
            });
            tracing::info!("system tray icon created");
            Some(tray)
        }
        Err(error) => {
            tracing::warn!(%error, "system tray unavailable; continuing without it");
            None
        }
    };

    // Step 9: global hotkeys. Absent or invalid bindings are logged and skipped;
    // hotkeys are an optional feature and never block startup (§9.2).
    let hotkey_manager = match hotkeys::HotkeyManager::new(&state.lock().profile.hotkeys) {
        Ok(manager) => {
            tracing::info!(count = manager.len(), "global hotkeys registered");
            Some(manager)
        }
        Err(error) => {
            tracing::warn!(%error, "global hotkeys unavailable");
            None
        }
    };

    ui.run().context("running the Slint event loop")?;
    // Hotkey polling happens on the UI thread; `global-hotkey` requires the
    // Win32 message loop that Slint already runs here.
    let hotkey_timer = slint::Timer::default();
    if let Some(manager) = hotkey_manager {
        let state = Arc::clone(&state);
        let ui_weak = ui.as_weak();
        hotkey_timer.start(
            slint::TimerMode::Repeated,
            Duration::from_millis(UI_REFRESH_MS),
            move || {
                let Some(action) = manager.poll() else {
                    return;
                };
                let Some(ui) = ui_weak.upgrade() else {
                    return;
                };
                let mut state = state.lock();
                match action {
                    hotkeys::HotkeyAction::ToggleMonitorMute => {
                        if state.toggle_master_mute("Monitor") {
                            ui.set_master_monitor_muted(state.master_monitor_muted);
                        }
                    }
                    hotkeys::HotkeyAction::ToggleStreamMute => {
                        if state.toggle_master_mute("Stream") {
                            ui.set_master_stream_muted(state.master_stream_muted);
                        }
                    }
                    hotkeys::HotkeyAction::VolumeUpMonitor => {
                        let next = (state.master_monitor_vol + hotkeys::HOTKEY_VOLUME_STEP).clamp(0.0, 1.0);
                        if state.set_master_volume("Monitor", next) {
                            ui.set_master_monitor_volume(state.master_monitor_vol);
                            ui.set_master_monitor_volume_text(state.master_monitor_volume_text().as_str().into());
                        }
                    }
                    hotkeys::HotkeyAction::VolumeDownMonitor => {
                        let next = (state.master_monitor_vol - hotkeys::HOTKEY_VOLUME_STEP).clamp(0.0, 1.0);
                        if state.set_master_volume("Monitor", next) {
                            ui.set_master_monitor_volume(state.master_monitor_vol);
                            ui.set_master_monitor_volume_text(state.master_monitor_volume_text().as_str().into());
                        }
                    }
                    hotkeys::HotkeyAction::ToggleMiniMode => {
                        state.status_text = "mini mode toggled".to_owned();
                        ui.set_status_text(state.status_text.as_str().into());
                    }
                }
            },
        );
    }


    // Clean close (§0.9): keep the volumes as they are and persist the profile.
    if let Err(error) = state.lock().save_on_close() {
        tracing::error!(%error, "failed to save the profile on clean close");
    }
    drop(hotkey_timer);
    drop(refresh_timer);
    drop(tray);
    #[cfg(feature = "ipc-api")]
    if let Some(server) = &ipc_server {
        server.request_stop();
    }
    capture_controller.lock().stop_all();
    if let Some(thread) = session_thread {
        thread.stop();
    }
    engine.stop();
    // Clean shutdown: the next start must not report a crash recovery.
    watchdog_state.finish_clean();
    Ok(())
}

/// Applies one IPC command to the UI state and builds the response.
///
/// Compiled only with the `ipc-api` feature (Product 3 surface). The handler
/// never panics and never blocks: unknown session GUIDs and out-of-range
/// volumes become an `IpcResponse::Error`.
#[cfg(feature = "ipc-api")]
fn handle_ipc_request(
    state: &mut app::AppState,
    command: rm_ipc::types::IpcCommand,
) -> rm_ipc::types::IpcResponse {
    use rm_ipc::types::{IpcCommand, IpcResponse};
    match command {
        IpcCommand::Ping => IpcResponse::Pong,
        IpcCommand::GetState => IpcResponse::StateSnapshot {
            json: serde_json::json!({
                "master_monitor_vol": state.master_monitor_vol,
                "master_stream_vol": state.master_stream_vol,
                "channels": state.channels.iter().map(|c| serde_json::json!({
                    "session": c.session_guid,
                    "name": c.name,
                    "volume": c.volume,
                    "muted": c.muted,
                    "bus": app::bus_label(c.bus),
                })).collect::<Vec<_>>(),
            })
            .to_string(),
        },
        IpcCommand::SetMasterVol { bus, volume } => {
            let Some(volume) = rm_ipc::server::clamp_volume(volume) else {
                return IpcResponse::Error {
                    message: "volume must be finite".to_owned(),
                };
            };
            if state.set_master_volume(bus.as_str(), volume) {
                IpcResponse::Ok
            } else {
                IpcResponse::Error {
                    message: format!("unknown bus '{bus}'"),
                }
            }
        }
        IpcCommand::SetVolume {
            session_guid,
            volume,
        } => {
            let Some(volume) = rm_ipc::server::clamp_volume(volume) else {
                return IpcResponse::Error {
                    message: "volume must be finite".to_owned(),
                };
            };
            let Some(index) = state
                .channels
                .iter()
                .position(|c| c.session_guid.as_deref() == Some(session_guid.as_str()))
            else {
                return IpcResponse::Error {
                    message: format!("unknown session '{session_guid}'"),
                };
            };
            if state.set_channel_volume(index, volume) {
                IpcResponse::Ok
            } else {
                IpcResponse::Error {
                    message: "channel index rejected".to_owned(),
                }
            }
        }
        IpcCommand::MuteSession {
            session_guid,
            muted,
        } => {
            let Some(index) = state
                .channels
                .iter()
                .position(|c| c.session_guid.as_deref() == Some(session_guid.as_str()))
            else {
                return IpcResponse::Error {
                    message: format!("unknown session '{session_guid}'"),
                };
            };
            let Some(channel) = state.channels.get_mut(index) else {
                return IpcResponse::Error {
                    message: "channel index rejected".to_owned(),
                };
            };
            // Drive the same transition as the UI so the profile and the
            // engine atomics are updated together.
            let changed = channel.muted != muted;
            if changed {
                state.toggle_channel_mute(index);
            }
            IpcResponse::Ok
        }
    }
}

/// Initializes the global tracing subscriber.
///
/// When the `diagnostics` feature is enabled the subscriber writes the
/// structured JSON log described in §4.7 to `%LOCALAPPDATA%\RustMixer\logs\`;
/// otherwise logs go to stderr with the `RUSTMIXER_LOG` / `RUST_LOG` filter.
///
/// # Errors
///
/// Returns an error when the log directory cannot be created (diagnostics
/// builds only) or the subscriber fails to install.
fn init_tracing() -> anyhow::Result<()> {
    let filter = tracing_subscriber::EnvFilter::try_from_env("RUSTMIXER_LOG")
        .or_else(|_| tracing_subscriber::EnvFilter::try_from_default_env())
        .unwrap_or(tracing_subscriber::EnvFilter::new("info"));

    #[cfg(feature = "diagnostics")]
    {
        let paths = rm_config::types::RustMixerPaths::from_env().context("resolving log directory")?;
        std::fs::create_dir_all(&paths.logs)
            .with_context(|| format!("creating {}", paths.logs.display()))?;
        let file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(paths.logs.join("crash.log"))
            .context("opening crash.log")?;
        tracing_subscriber::fmt()
            .json()
            .with_env_filter(filter)
            .with_writer(std::sync::Mutex::new(file))
            .init();
        return Ok(());
    }

    #[cfg(not(feature = "diagnostics"))]
    {
        tracing_subscriber::fmt()
            .with_env_filter(filter)
            .with_ansi(false)
            .init();
        Ok(())
    }
}

#[cfg(all(test, feature = "ipc-api"))]
// Test code relaxes the production lint policy for readability (§6.2 allows
// local `#[allow]` with a justification).
#[allow(
    clippy::arithmetic_side_effects,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::missing_docs_in_private_items,
    clippy::panic,
    clippy::unwrap_used
)]
mod ipc_tests {
    use super::handle_ipc_request;
    use crate::app::AppState;
    use rm_config::types::{ChannelProfile, RustMixerPaths, SessionGuid};
    use rm_ipc::types::{IpcCommand, IpcResponse};

    fn state_with_channel(tag: &str) -> AppState {
        let root = std::env::temp_dir().join(format!(
            "rm-ui-ipc-test-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos())
        ));
        std::fs::create_dir_all(&root).expect("temp root");
        let mut state =
            AppState::new(RustMixerPaths::under(&root), "Default", true).expect("state");
        let profile = ChannelProfile::for_session(SessionGuid("g-1".to_owned()));
        state
            .channels
            .push(crate::app::ChannelViewModel::from_profile(&profile, "Spotify"));
        state.channels[0].session_guid = Some("g-1".to_owned());
        state.profile.channels.insert("g-1".to_owned(), profile);
        state
    }

    #[test]
    fn ping_answers_pong_and_get_state_reports_the_live_values() {
        let mut state = state_with_channel("ping");
        assert_eq!(handle_ipc_request(&mut state, IpcCommand::Ping), IpcResponse::Pong);

        state.set_master_volume("Monitor", 0.4);
        state.set_master_volume("Stream", 0.6);
        match handle_ipc_request(&mut state, IpcCommand::GetState) {
            IpcResponse::StateSnapshot { json } => {
                let value: serde_json::Value = serde_json::from_str(&json).expect("json");
                let monitor = value["master_monitor_vol"].as_f64().expect("monitor volume");
                let stream = value["master_stream_vol"].as_f64().expect("stream volume");
                assert!((monitor - 0.4).abs() < 1e-6, "monitor {monitor}");
                assert!((stream - 0.6).abs() < 1e-6, "stream {stream}");
                let channels = value["channels"].as_array().expect("channels array");
                assert_eq!(channels.len(), 1);
                assert_eq!(channels[0]["session"], "g-1");
                assert_eq!(channels[0]["bus"], "Monitor");
            }
            other => panic!("unexpected response: {other:?}"),
        }
    }

    #[test]
    fn set_master_vol_applies_to_the_requested_bus_only() {
        let mut state = state_with_channel("master");
        let command = IpcCommand::SetMasterVol {
            bus: "Stream".to_owned(),
            volume: 0.3,
        };
        assert_eq!(handle_ipc_request(&mut state, command), IpcResponse::Ok);
        assert!((state.master_stream_vol - 0.3).abs() < 1e-6);
        assert!((state.master_monitor_vol - 1.0).abs() < 1e-6);

        let bad = IpcCommand::SetMasterVol {
            bus: "Headphones".to_owned(),
            volume: 0.3,
        };
        assert!(matches!(
            handle_ipc_request(&mut state, bad),
            IpcResponse::Error { .. }
        ));
        let nan = IpcCommand::SetMasterVol {
            bus: "Monitor".to_owned(),
            volume: f32::NAN,
        };
        assert!(matches!(
            handle_ipc_request(&mut state, nan),
            IpcResponse::Error { .. }
        ));
    }

    #[test]
    fn set_volume_targets_the_matching_session_or_errors() {
        let mut state = state_with_channel("volume");
        let ok = IpcCommand::SetVolume {
            session_guid: "g-1".to_owned(),
            volume: 0.25,
        };
        assert_eq!(handle_ipc_request(&mut state, ok), IpcResponse::Ok);
        assert!((state.channels[0].volume - 0.25).abs() < 1e-6);

        let missing = IpcCommand::SetVolume {
            session_guid: "nope".to_owned(),
            volume: 0.25,
        };
        assert!(matches!(
            handle_ipc_request(&mut state, missing),
            IpcResponse::Error { .. }
        ));
        assert!((state.channels[0].volume - 0.25).abs() < 1e-6);

        // A second channel proves the command targets the session it names
        // instead of always hitting index 0.
        let second = ChannelProfile::for_session(SessionGuid("g-2".to_owned()));
        state
            .channels
            .push(crate::app::ChannelViewModel::from_profile(&second, "Discord"));
        state.channels[1].session_guid = Some("g-2".to_owned());
        state.profile.channels.insert("g-2".to_owned(), second);
        let target_second = IpcCommand::SetVolume {
            session_guid: "g-2".to_owned(),
            volume: 0.75,
        };
        assert_eq!(handle_ipc_request(&mut state, target_second), IpcResponse::Ok);
        assert!((state.channels[1].volume - 0.75).abs() < 1e-6);
        assert!((state.channels[0].volume - 0.25).abs() < 1e-6);
    }

    #[test]
    fn mute_session_applies_the_requested_mute_state() {
        let mut state = state_with_channel("mute");
        let mute = IpcCommand::MuteSession {
            session_guid: "g-1".to_owned(),
            muted: true,
        };
        assert_eq!(handle_ipc_request(&mut state, mute), IpcResponse::Ok);
        assert!(state.channels[0].muted);
        assert!(state.profile.channels["g-1"].muted);

        // Repeating the same command is a no-op, not a toggle back.
        let again = IpcCommand::MuteSession {
            session_guid: "g-1".to_owned(),
            muted: true,
        };
        assert_eq!(handle_ipc_request(&mut state, again), IpcResponse::Ok);
        assert!(state.channels[0].muted);

        let unmute = IpcCommand::MuteSession {
            session_guid: "g-1".to_owned(),
            muted: false,
        };
        assert_eq!(handle_ipc_request(&mut state, unmute), IpcResponse::Ok);
        assert!(!state.channels[0].muted);

        let missing = IpcCommand::MuteSession {
            session_guid: "nope".to_owned(),
            muted: true,
        };
        assert!(matches!(
            handle_ipc_request(&mut state, missing),
            IpcResponse::Error { .. }
        ));
    }
}

#[cfg(test)]
// Test code relaxes the production lint policy for readability (§6.2 allows
// local `#[allow]` with a justification).
#[allow(
    clippy::arithmetic_side_effects,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::missing_docs_in_private_items,
    clippy::panic,
    clippy::unwrap_used
)]
mod ui_tests {
    use crate::app::{AppState, ChannelViewModel, DEFAULT_PROFILE_NAME};
    use crate::ui::MainWindow;
    use parking_lot::Mutex;
    use rm_config::types::{ChannelProfile, RustMixerPaths, SessionGuid};
    use std::sync::Arc;

    fn temp_state(tag: &str) -> AppState {
        let root = std::env::temp_dir().join(format!(
            "rm-ui-wire-test-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos())
        ));
        std::fs::create_dir_all(&root).expect("temp root");
        let mut state =
            AppState::new(RustMixerPaths::under(&root), DEFAULT_PROFILE_NAME, true).expect("state");
        let profile = ChannelProfile::for_session(SessionGuid("g-1".to_owned()));
        let mut channel = ChannelViewModel::from_profile(&profile, "Spotify");
        channel.session_guid = Some("g-1".to_owned());
        state.channels.push(channel);
        state.profile.channels.insert("g-1".to_owned(), profile);
        state
    }

    #[test]
    fn dsp_panel_callbacks_drive_the_editor_through_the_window() {
        let state = Arc::new(Mutex::new(temp_state("dsp")));
        let ui = MainWindow::new().expect("window");
        crate::app::wire_callbacks(&ui, Arc::clone(&state));

        ui.invoke_channel_dsp_requested(0);
        assert!(ui.get_dsp_active());
        assert_eq!(ui.get_dsp_channel_name().as_str(), "Spotify");

        ui.invoke_dsp_stage_toggled("gate", true);
        ui.invoke_dsp_param_changed("gate_threshold_db", -40.0);
        ui.invoke_dsp_eq_band_changed(2, "freq_hz", 1500.0);
        {
            let state = state.lock();
            let draft = state.dsp_editor().expect("editor").draft();
            assert!(draft.gate_enabled);
            assert!((draft.gate_threshold_db + 40.0).abs() < 1e-6);
            assert!((draft.eq_bands[2].freq_hz - 1500.0).abs() < 1e-6);
        }
        let model = ui.get_dsp().expect("dsp model");
        assert!(model.dirty);

        ui.invoke_dsp_reset_requested();
        assert!(!ui.get_dsp().expect("dsp model").dirty);

        ui.invoke_dsp_stage_toggled("limiter", true);
        ui.invoke_dsp_commit_requested();
        assert!(!ui.get_dsp_active());
        {
            let state = state.lock();
            assert!(state.profile.channels["g-1"].dsp.limiter_enabled);
            assert!(state.dsp_editor().is_none());
            assert_eq!(state.status_text, "DSP applied");
        }
        assert_eq!(ui.get_status_text().as_str(), "DSP applied");

        ui.invoke_channel_dsp_requested(0);
        assert!(ui.get_dsp_active());
        ui.invoke_dsp_closed();
        assert!(!ui.get_dsp_active());
        assert!(state.lock().dsp_editor().is_none());

        // An out-of-range channel index is ignored.
        ui.invoke_channel_dsp_requested(7);
        assert!(!ui.get_dsp_active());
    }
}
