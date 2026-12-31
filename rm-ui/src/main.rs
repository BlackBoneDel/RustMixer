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
    clippy::missing_panics_doc
)]
#![warn(
    clippy::todo,
    clippy::dbg_macro,
    clippy::print_stdout,
    clippy::print_stderr
)]
// §6.2 policy note (deviation 50 in docs/implementation-notes.md): the canonical
// document asks for `cargo clippy --workspace --all-features -- -D warnings`,
// so the lints denied above are the ones the project enforces and nothing else.
// `clippy::pedantic` and `clippy::nursery` used to be enabled here as warnings;
// with `-D warnings` in the CI every one of them became a hard error — hundreds
// of stylistic findings such as `missing_const_for_fn`, `suboptimal_flops` or
// `cast_precision_loss` on the DSP path — which cannot be satisfied without
// changing numeric behaviour. They are therefore no longer enabled. The default
// `clippy::all` groups still run and are enforced by the CI.
#![allow(
    clippy::module_name_repetitions,
    // §6.2 crate exception: Slint handlers can be long.
    clippy::too_many_lines,
    // §6.2 crate exception: the view layer adds and subtracts small indices —
    // the next plugin in a list, the 1-based band number shown in a label.
    // The operands are bounded by the model lengths, which the tests cover.
    clippy::arithmetic_side_effects,
)]

// Slint-generated code is not lint-clean; the lints are capped at warn level
// for the generated module only (the binary keeps the canonical deny policy).
#[allow(
    clippy::all,
    clippy::pedantic,
    clippy::nursery,
    // The generated code Slint emits for the window API contains `todo!()`
    // stubs and printing; it is not ours to lint.
    clippy::todo,
    clippy::dbg_macro,
    clippy::print_stdout,
    clippy::print_stderr,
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

    // Expands to the generated window API and re-exports every `export struct`
    // of `ui/models.slint` (ChannelModel, HiddenChannelModel, SettingsLabels,
    // ...) into this module, so they are used as `crate::ui::<Type>` on every
    // host. The Linux verification stub mirrors that with
    // `pub use $crate::stub_generated::*`.
    slint::include_modules!();
}

mod app;
mod audio_bridge;
mod beta_report;
#[cfg(feature = "chat")]
mod chat;
mod cli;
mod config_bridge;
mod dsp_editor;
mod hotkeys;
mod i18n;
mod settings;
mod single_instance;
#[cfg(feature = "soundboard")]
mod soundboard;
mod theme;
mod updater;
mod watchdog_launcher;
mod window_guard;

#[cfg(test)]
mod test_platform;

use crate::app::ChannelsRefresh;
use crate::ui::{MainWindow, TrayIcon};
use anyhow::Context;
use parking_lot::Mutex;
use rm_audio::types::WindowsCapabilities;
use rm_audio::{detect_windows_capabilities, AudioEngine};
use slint::ComponentHandle;
use std::sync::Arc;
use std::sync::OnceLock;
use std::time::Duration;

/// Windows capabilities detected once at startup (§0.3).
static WIN_CAPS: OnceLock<WindowsCapabilities> = OnceLock::new();

/// How often the UI refresh timer runs, in milliseconds.
///
/// The audio thread updates `AtomicF32` meters without notifying the UI, so the
/// UI thread polls the shared state at 20 Hz (well below the 60 Hz redraw rate
/// and cheap enough to keep idle CPU under the §9.3 budget).
const UI_REFRESH_MS: u64 = 50;

/// Process entry point. The binary is a GUI-subsystem executable (no
/// console), so a startup error returned from `run_app` would otherwise be
/// completely silent — the process would just not open. Fatal errors are
/// therefore recorded in `logs/startup.log` and shown in a message box.
fn main() {
    if let Err(error) = run_app() {
        let message = format!("{error:#}");
        startup_checkpoint(&format!("FATAL {message}"));
        show_startup_error(&message);
        std::process::exit(1);
    }
}

/// Builds and runs the application (engine, window, event loop, clean
/// shutdown); `main` wraps it so a fatal error here is visible to the user.
fn run_app() -> anyhow::Result<()> {
    startup_checkpoint("process entered");
    init_tracing()?;
    startup_checkpoint("tracing initialised");

    // §0.11 command line: `--minimized` is what the Windows startup entry
    // passes; the autostart flags are a maintenance entry point and exit
    // before any window or audio thread is created.
    let options = cli::parse_env_args();
    let exe_path = std::env::current_exe()
        .map(|path| path.to_string_lossy().into_owned())
        .unwrap_or_default();
    if cli::apply_autostart_action(options.autostart, &exe_path)
        .context("updating the Windows startup entry")?
    {
        return Ok(());
    }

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

    startup_checkpoint("windows capabilities detected");

    // §11.11: `process-loopback` stays compiled in by default during Product 1
    // but is only enabled at runtime when the OS build supports it. §0.7: the
    // portable `.zip` ships no `RustMixer Stream` virtual device, so
    // `--portable` / `RUSTMIXER_PORTABLE` always disables the Stream Bus.
    let stream_bus_enabled = cli::stream_bus_available(
        cfg!(feature = "process-loopback") && caps.supports_process_loopback(),
        options.portable,
    );
    if options.portable {
        tracing::info!("portable mode: Stream Bus disabled (§0.7)");
    }

    // Beta Test headless mode (`--beta-report[=PATH]` /
    // `RUSTMIXER_BETA_REPORT`): write the Markdown report and exit before any
    // window, single-instance mutex or audio thread exists, so a beta tester
    // can produce it from a terminal or a shortcut even while the app is
    // already running — and even when the app cannot open its window at all
    // (the report embeds the `startup.log` tail, see `beta_report`).
    if options.beta_report.is_some() {
        let paths = app::default_paths()?;
        let state = Arc::new(Mutex::new(
            app::AppState::new(paths, app::DEFAULT_PROFILE_NAME, stream_bus_enabled)
                .context("loading the active profile")?,
        ));
        startup_checkpoint("profile loaded (headless beta)");
        let mut context = {
            let guard = state.lock();
            guard.beta_context()
        };
        context.portable = options.portable;
        let destination = options
            .beta_report
            .clone()
            .flatten()
            .map(std::path::PathBuf::from);
        let written = crate::beta_report::write_beta_report(&context, destination.as_deref())
            .map_err(|error| anyhow::anyhow!("{error}"))?;
        tracing::info!(path = %written.display(), "Beta Test report written");
        return Ok(());
    }

    // Single instance (§0.11 startup experience): a second launch reveals
    // the running instance (tray-minimized apps are otherwise impossible to
    // reopen by double-clicking) instead of competing with it. The mutex
    // call never blocks, so it is safe to take before the window exists.
    let _single_instance = match crate::single_instance::acquire() {
        Some(guard) => guard,
        None => {
            startup_checkpoint("second instance: existing window activated, exiting");
            return Ok(());
        },
    };

    // Show the window NOW — before the profile/state, the audio engine, the
    // soundboard scan or any thread exists. A native window becomes visible
    // synchronously in `show()` (it does not wait for the event loop), so
    // even if a later startup step blocks forever — a wedged audio service
    // is the historical culprit — the user sees the app, can close it, and
    // `startup.log` pinpoints the exact step it stopped at. The window is
    // populated by `sync_to_window` below once the state exists (§0.6).
    if !options.minimized {
        // Visibility watchdog (deviations 55-56): spawned BEFORE the window
        // is created, so even a main thread blocked inside native window
        // creation is covered — it forces the window back to the screen
        // when hidden, or relaunches once with software rendering when
        // creation wedges (see `window_guard`).
        crate::window_guard::spawn_visibility_watchdog();
    }

    startup_checkpoint("creating main window");
    let ui = MainWindow::new().context("creating the Slint main window")?;
    startup_checkpoint("main window object created");
    if !options.minimized {
        startup_checkpoint("showing main window");
        match ui.show() {
            Ok(()) => startup_checkpoint("main window shown"),
            Err(error) => {
                tracing::warn!(%error, "could not show the main window early; ui.run() will retry");
            },
        }
    }

    let paths = app::default_paths()?;
    let state = Arc::new(Mutex::new(
        app::AppState::new(paths, app::DEFAULT_PROFILE_NAME, stream_bus_enabled)
            .context("loading the active profile")?,
    ));

    startup_checkpoint("profile loaded");

    // The engine validates the configuration on construction and is kept alive
    // for the whole run. Its master fader/mute handles are attached to the UI
    // state so user writes reach the audio thread through `Release`/`Acquire`
    // atomics (§0.5, §3.1).
    let engine = Arc::new({
        // §3.3: the output devices of the active profile seed the engine. The
        // Monitor Bus goes through the engine config, the Stream Bus through
        // its hot setter (empty / absent = default device and the "RustMixer
        // Stream" virtual device respectively).
        let (paths, profile) = {
            let guard = state.lock();
            (guard.paths.clone(), guard.profile.clone())
        };
        let config = engine_config_for(&paths, &profile);
        let engine = AudioEngine::new(config).context("creating the audio engine")?;
        let _ = engine.set_stream_device(profile.stream_device_id.as_deref());
        engine
    });
    tracing::debug!(config = ?engine.config(), "audio engine handle created");
    startup_checkpoint("audio engine created");

    // Session event channel: `bounded(64)` + `try_send` (§3.1, §0.5). The COM
    // thread will emit on the sender; the UI drains the receiver on its timer.
    let (session_tx, session_rx) =
        crossbeam_channel::bounded(rm_audio::session::SESSION_EVENT_CHANNEL_CAPACITY);
    engine.set_session_event_sender(session_tx.clone());

    {
        let mut state_guard = state.lock();
        attach_engine_handles(&mut state_guard, &engine);
        // Product 3 exclusive mode: the UI toggles reach the mixer through the
        // engine's shared handle.
        #[cfg(feature = "exclusive-mode")]
        state_guard.attach_exclusive_mode(engine.exclusive_mode());
        // Product 3 channel plugins: the UI plugin controls write to the
        // channel mailboxes through the engine's shared manager.
        #[cfg(feature = "clap-plugins")]
        state_guard.attach_plugin_manager(engine.plugin_manager());
    }

    // §0.9 crash recovery: a leftover run marker means the previous process
    // died without a clean close. The watchdog restored the session volumes;
    // the UI reports `CrashRecovered` on the status line.
    let (watchdog_state, recovered_from_crash) = match rm_config::types::RustMixerPaths::from_env()
    {
        Ok(paths) => rm_audio::WatchdogState::begin(&paths.logs, std::process::id()),
        Err(_) => (rm_audio::WatchdogState::disabled(), false),
    };
    if recovered_from_crash {
        tracing::warn!("previous run did not close cleanly; reporting crash recovery");
        // §0.9: "Escribir entrada en logs/crash.log y mostrar
        // SessionEvent::CrashRecovered en UI". The log entry is best-effort:
        // the status line shows the recovery either way.
        let mut state_guard = state.lock();
        match state_guard.record_crash_recovery(std::time::SystemTime::now()) {
            Ok(path) => {
                tracing::info!(path = %path.display(), "crash recovery written to crash.log");
            },
            Err(error) => {
                tracing::warn!(%error, "crash recovery entry was not written to crash.log");
            },
        }
        let _ = state_guard.apply_session_event(&rm_audio::types::SessionEvent::CrashRecovered);
    }

    {
        let state = state.lock();
        state.sync_to_window(&ui);
    }
    // Product 3 soundboard (feature `soundboard`): scans the clip folder and
    // registers the decoded clips with the engine handle. The bridge lives
    // behind the UI state mutex so the IPC handler can trigger clips too.
    #[cfg(feature = "soundboard")]
    let soundboard_bridge = {
        let base = state.lock().paths.base.clone();
        let mut bridge = soundboard::SoundboardBridge::for_base_path(&base);
        bridge.attach(engine.soundboard());
        let loaded = bridge.entries().len();
        tracing::info!(loaded, dir = %bridge.dir().display(), "soundboard ready");
        Arc::new(Mutex::new(bridge))
    };

    // Product 3 Twitch chat (feature `chat`): the bridge owns the isolated
    // Tokio runtime (thread #7 of §0.5) and never touches the audio engine.
    // The chat bar is disabled in default builds.
    #[cfg(feature = "chat")]
    let chat_bridge = {
        let bridge = Arc::new(Mutex::new(chat::ChatBridge::new()));
        state.lock().attach_chat_bridge(Arc::clone(&bridge));
        bridge
    };
    #[cfg(not(feature = "chat"))]
    app::refresh_chat_disabled(&ui);

    app::wire_callbacks(&ui, Arc::clone(&state));
    app::wire_settings_callbacks(&ui, Arc::clone(&state));
    app::wire_plugin_callbacks(&ui, Arc::clone(&state));
    app::wire_exclusive_callbacks(&ui, Arc::clone(&state));
    #[cfg(feature = "soundboard")]
    app::wire_soundboard_callbacks(&ui, Arc::clone(&soundboard_bridge));
    #[cfg(feature = "chat")]
    app::wire_chat_callbacks(&ui, Arc::clone(&state), Arc::clone(&chat_bridge));

    // The window was already shown before the state/engine existed (see the
    // top of `run_app`); by now it is fully wired and populated.
    startup_checkpoint("callbacks wired; window shown");

    // Background update check (Settings → Update): the result lands through
    // this channel and the UI timer applies it (notice banner + status).
    {
        let (update_tx, update_rx) = crossbeam_channel::bounded(1);
        let mut guard = state.lock();
        guard.attach_update_channel(update_tx, update_rx);
        guard.request_update_check();
        startup_checkpoint("background update check started");
    }

    // Thread #2 of §0.5: COM/MTA session discovery on the default render
    // endpoint. Session discovery is degradable: when the thread cannot start
    // the mixer stays usable with the profile's channels only.
    let session_thread =
        match rm_audio::session::SessionThread::spawn(session_tx, engine.registry()) {
            Ok(thread) => Some(thread),
            Err(error) => {
                tracing::warn!(%error, "session discovery thread unavailable");
                None
            },
        };

    // Starting the render loop is degradable (§9.2) and runs on its own
    // thread: `start()` builds the mixer synchronously before spawning the
    // render thread, and a wedged audio service must never freeze the
    // already-visible window. Endpoint failures surface through the usual
    // render-thread logs and silent output.
    {
        let engine_for_start = Arc::clone(&engine);
        std::thread::spawn(move || {
            if let Err(error) = engine_for_start.start() {
                tracing::warn!(%error, "audio engine did not start; continuing silently");
            }
        });
    }

    startup_checkpoint("audio engine start thread spawned");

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
        },
        Err(error) => {
            tracing::warn!(%error, "IPC named pipe unavailable; continuing without it");
            None
        },
    };

    // §0.9: the crash watchdog (`rm-watchdog.exe`) is a companion binary next
    // to `rustmixer.exe`; it watches the control pipe and restores every
    // session volume to 1.0 when the mixer dies. It only makes sense when the
    // IPC pipe server is compiled in and reachable, and a missing binary or
    // failed spawn must never stop the mixer (§4.5).
    #[cfg(feature = "ipc-api")]
    let watchdog_child = if ipc_server.is_some() {
        watchdog_launcher::launch_watchdog()
    } else {
        tracing::info!("IPC pipe unavailable; watchdog not launched");
        None
    };

    // Periodic UI refresh (meters and level read-outs from the shared atomics).
    // `channels_dirty` lets the audio bridge request a channel-model rebuild
    // without the timer having to diff the whole list on every tick.
    let channels_dirty = Arc::new(Mutex::new(ChannelsRefresh::idle()));
    // Sessions whose DSP config has already been published to the engine.
    let synced_dsp = Arc::new(Mutex::new(std::collections::HashSet::<
        rm_audio::types::SessionId,
    >::new()));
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
        #[cfg(feature = "soundboard")]
        let soundboard_bridge = Arc::clone(&soundboard_bridge);
        #[cfg(feature = "chat")]
        let chat_bridge = Arc::clone(&chat_bridge);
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
                    }
                    // Status line and notice banner follow every event, even
                    // when the channel list itself did not change.
                    ui.set_status_text(state.status_text.as_str().into());
                    state.publish_notice(&ui);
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
                #[cfg(all(feature = "soundboard", not(feature = "ipc-api")))]
                let _ = &soundboard_bridge;
                #[cfg(feature = "ipc-api")]
                if let Some(server) = &ipc_server {
                    while let Some(request) = server.try_recv() {
                        #[cfg(feature = "soundboard")]
                        let response = handle_ipc_request_with_soundboard(
                            &mut state,
                            &soundboard_bridge,
                            request.command,
                        );
                        #[cfg(not(feature = "soundboard"))]
                        let response = handle_ipc_request(&mut state, request.command);
                        let _ = request.reply.send(response);
                    }
                }
                #[cfg(feature = "chat")]
                {
                    let changed = chat_bridge.lock().poll();
                    if changed {
                        app::refresh_chat_window(&ui, &chat_bridge.lock());
                    }
                }
                if let Some(result) = state.take_update_result() {
                    state.apply_update_result(result);
                    state.publish_settings(&ui);
                    state.publish_notice(&ui);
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
        },
        Err(error) => {
            tracing::warn!(%error, "system tray unavailable; continuing without it");
            None
        },
    };

    // Step 9: global hotkeys. Absent or invalid bindings are logged and skipped;
    // hotkeys are an optional feature and never block startup (§9.2).
    let hotkey_manager = match hotkeys::HotkeyManager::new(&state.lock().profile.hotkeys) {
        Ok(manager) => {
            tracing::info!(count = manager.len(), "global hotkeys registered");
            Some(manager)
        },
        Err(error) => {
            tracing::warn!(%error, "global hotkeys unavailable");
            None
        },
    };

    // Hotkey polling happens on the UI thread; `global-hotkey` requires the
    // Win32 message loop that Slint already runs here. The timer is started
    // before `ui.run()`: starting it after blocks in `ui.run()` until the
    // event loop exits, so no hotkey would ever be polled (§10 Step 9).
    let hotkey_timer = slint::Timer::default();
    if let Some(mut manager) = hotkey_manager {
        let state = Arc::clone(&state);
        let ui_weak = ui.as_weak();
        hotkey_timer.start(
            slint::TimerMode::Repeated,
            Duration::from_millis(UI_REFRESH_MS),
            move || {
                // A Settings edit to the hotkey map re-registers the bindings
                // on the next tick (same UI thread that created the manager).
                let hotkeys_dirty = state.lock().take_hotkeys_dirty();
                if hotkeys_dirty {
                    let map = state.lock().profile.hotkeys.clone();
                    manager.replace(&map);
                    tracing::info!(count = manager.len(), "global hotkeys reloaded");
                }
                let Some(action) = manager.poll() else {
                    return;
                };
                let Some(ui) = ui_weak.upgrade() else {
                    return;
                };
                let mut state = state.lock();
                app::apply_hotkey_action(&mut state, &ui, action);
            },
        );
    }

    startup_checkpoint("entering event loop");

    // §0.11: a startup entry passes `--minimized`; the window stays hidden
    // (the visible tray icon keeps the event loop alive) and the tray menu
    // "Show RustMixer" reveals it. `ui.run()` always calls `show()` first, so
    // the minimized path drives the event loop directly.
    if should_start_hidden(options.minimized, tray.is_some()) {
        tracing::info!("starting minimized (window hidden, tray active)");
        let _ = ui.hide();
        slint::run_event_loop().context("running the Slint event loop")?;
    } else {
        ui.run().context("running the Slint event loop")?;
    }

    startup_checkpoint("event loop exited");

    // Clean close (§0.9): keep the volumes as they are and persist the profile.
    if let Err(error) = state.lock().save_on_close() {
        tracing::error!(%error, "failed to save the profile on clean close");
    }
    drop(hotkey_timer);
    drop(refresh_timer);
    #[cfg(feature = "chat")]
    drop(chat_bridge);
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
    // Clean shutdown: the next start must not report a crash recovery. The
    // watchdog notices the closed control pipe and exits on its own; dropping
    // the handle is enough (it must not outlive a crash with a kill signal
    // from us).
    #[cfg(feature = "ipc-api")]
    drop(watchdog_child);
    watchdog_state.finish_clean();
    Ok(())
}

/// Whether the app must start with the window hidden: only when the user
/// asked for `--minimized` *and* a tray icon was really created. A hidden
/// window without a tray would be unreachable (nothing to click to reveal
/// it), so the window is shown instead.
fn should_start_hidden(minimized: bool, tray_available: bool) -> bool {
    minimized && tray_available
}

/// Directory that receives `startup.log` (the configured logs directory,
/// falling back to a temp folder when the paths cannot be resolved).
fn startup_log_dir() -> std::path::PathBuf {
    match rm_config::types::RustMixerPaths::from_env() {
        Ok(paths) => paths.logs,
        Err(_) => std::env::temp_dir().join("RustMixer").join("logs"),
    }
}

/// Appends one startup breadcrumb to `logs/startup.log` (best effort).
///
/// The GUI-subsystem binary has no console, so this file (in the same logs
/// folder as the Beta Test report, to be attached together with it) is how a
/// tester can see exactly how far the startup got when the window does not
/// appear.
pub(crate) fn startup_checkpoint(stage: &str) {
    use std::io::Write;
    let dir = startup_log_dir();
    if std::fs::create_dir_all(&dir).is_err() {
        return;
    }
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs());
    let line = format!(
        "{} pid={} {stage}\n",
        crate::beta_report::format_timestamp_utc(secs),
        std::process::id()
    );
    if let Ok(mut file) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(dir.join("startup.log"))
    {
        let _ = file.write_all(line.as_bytes());
    }
}

/// Shows a fatal startup error where a GUI user will actually see it.
#[cfg(windows)]
pub(crate) fn show_startup_error(message: &str) {
    use windows::core::PCWSTR;
    use windows::Win32::UI::WindowsAndMessaging::{MessageBoxW, MB_ICONERROR, MB_OK};

    let text: Vec<u16> = format!(
        "RustMixer no pudo iniciarse:\n\n{message}\n\nSe escribió el detalle en logs\\startup.log. Si el problema sigue, ejecuta rustmixer.exe --beta-report y envía el informe."
    )
    .encode_utf16()
    .chain(std::iter::once(0))
    .collect();
    let caption: Vec<u16> = "RustMixer"
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    // SAFETY: no owner window; `text` and `caption` are NUL-terminated and
    // outlive the call, which blocks until the user dismisses it.
    let _ = unsafe {
        MessageBoxW(
            None,
            PCWSTR(text.as_ptr()),
            PCWSTR(caption.as_ptr()),
            MB_OK | MB_ICONERROR,
        )
    };
}

/// Non-Windows fallback: there is no GUI box to show, so log the error where
/// the terminal user can read it (the checkpoint above already persisted it).
#[cfg(not(windows))]
pub(crate) fn show_startup_error(message: &str) {
    tracing::error!(message, "fatal startup error (see logs/startup.log)");
}

/// Applies an `IpcCommand::SetExclusiveMode` request.
///
/// With the `exclusive-mode` feature compiled in, an empty `session_guid`
/// leaves exclusive mode and any other GUID hands the output to that channel.
/// Builds without the feature answer `IpcResponse::Error` so automation sees
/// that the command did nothing.
#[cfg(feature = "ipc-api")]
fn handle_exclusive_command(
    state: &mut app::AppState,
    session_guid: &str,
) -> rm_ipc::types::IpcResponse {
    use rm_ipc::types::IpcResponse;
    #[cfg(feature = "exclusive-mode")]
    {
        if session_guid.is_empty() {
            if state.leave_exclusive() {
                return IpcResponse::Ok;
            }
            return IpcResponse::Error {
                message: "exclusive mode is not active".to_owned(),
            };
        }
        let Some(index) = state
            .channels
            .iter()
            .position(|c| c.session_guid.as_deref() == Some(session_guid))
        else {
            return IpcResponse::Error {
                message: format!("unknown session '{session_guid}'"),
            };
        };
        if state.enter_exclusive(index) {
            IpcResponse::Ok
        } else {
            IpcResponse::Error {
                message: "session is not live; exclusive mode unavailable".to_owned(),
            }
        }
    }
    #[cfg(not(feature = "exclusive-mode"))]
    {
        let _ = (state, session_guid);
        IpcResponse::Error {
            message: "exclusive-mode feature is disabled in this build".to_owned(),
        }
    }
}

/// Applies an `IpcCommand::SetChatChannel` request.
///
/// With the `chat` feature compiled in, an empty channel disconnects and any
/// other channel connects the chat reader. Builds without the feature answer
/// `IpcResponse::Error` so automation sees that the command did nothing.
#[cfg(feature = "ipc-api")]
fn handle_chat_command(state: &mut app::AppState, channel: &str) -> rm_ipc::types::IpcResponse {
    use rm_ipc::types::IpcResponse;
    #[cfg(feature = "chat")]
    {
        if channel.trim().is_empty() {
            if state.disconnect_chat() {
                return IpcResponse::Ok;
            }
            return IpcResponse::Error {
                message: "chat is not connected".to_owned(),
            };
        }
        if state.connect_chat(channel) {
            IpcResponse::Ok
        } else {
            IpcResponse::Error {
                message: state.status_text.clone(),
            }
        }
    }
    #[cfg(not(feature = "chat"))]
    {
        let _ = (state, channel);
        IpcResponse::Error {
            message: "chat feature is disabled in this build".to_owned(),
        }
    }
}

/// Applies an `IpcCommand::SetChannelPlugin` request.
///
/// With the `clap-plugins` feature compiled in, an empty `plugin_id` clears
/// the channel's slot, otherwise the plugin is selected and the `bypassed`
/// flag applied. Builds without the feature answer `IpcResponse::Error` so
/// automation sees that the command did nothing.
#[cfg(feature = "ipc-api")]
fn handle_plugin_command(
    state: &mut app::AppState,
    session_guid: &str,
    plugin_id: &str,
    bypassed: bool,
) -> rm_ipc::types::IpcResponse {
    use rm_ipc::types::IpcResponse;
    #[cfg(not(feature = "clap-plugins"))]
    {
        let _ = (state, session_guid, plugin_id, bypassed);
        IpcResponse::Error {
            message: "clap-plugins feature is disabled in this build".to_owned(),
        }
    }
    #[cfg(feature = "clap-plugins")]
    {
        let Some(index) = state
            .channels
            .iter()
            .position(|c| c.session_guid.as_deref() == Some(session_guid))
        else {
            return IpcResponse::Error {
                message: format!("unknown session '{session_guid}'"),
            };
        };
        if plugin_id.trim().is_empty() {
            let _ = state.clear_channel_plugin(index);
            return IpcResponse::Ok;
        }
        if !state.set_channel_plugin(index, plugin_id) {
            return IpcResponse::Error {
                message: state.status_text.clone(),
            };
        }
        if bypassed {
            let _ = state.set_channel_plugin_bypassed(index, true);
        }
        IpcResponse::Ok
    }
}

/// Connects the audio engine to the UI state: master fader/mute handles, the
/// session registry, the meters, and the callbacks that push device and DSP
/// changes back to the engine.
///
/// Extracted from [`main`] so the wiring itself can be unit-tested: a missing
/// attachment would silently freeze the meters or break the device hot-switch
/// of §3.1 without any compile error.
fn attach_engine_handles(state: &mut app::AppState, engine: &Arc<AudioEngine>) {
    state.attach_engine(
        engine.master_volume(),
        engine.master_muted(),
        engine.stream_volume(),
        engine.stream_muted(),
    );
    state.attach_registry(engine.registry());
    state.attach_meters(engine.master_meters());
    // §3.1: `DefaultDeviceChanged` restarts the Monitor render client on the
    // new endpoint without rebuilding the mix. §3.3: an explicit device
    // choice restarts the render client (Monitor) or the Stream Bus thread.
    let device_engine = Arc::clone(engine);
    let monitor_engine = Arc::clone(engine);
    let stream_engine = Arc::clone(engine);
    state.attach_device_restart_sink(
        app::DeviceRestartSink::new(move |device_id| {
            device_engine.on_default_device_changed(device_id)
        })
        .with_monitor_setter(move |device_id| monitor_engine.set_monitor_device(device_id))
        .with_stream_setter(move |device_id| {
            let _ = stream_engine.set_stream_device(device_id);
        }),
    );
    let dsp_engine = Arc::clone(engine);
    state.attach_dsp_sink(app::DspSink::new(move |id, config| {
        dsp_engine.set_channel_dsp_config(id, config);
    }));
}

/// Builds the engine configuration for this run: the canonical format plus
/// the output devices stored in the active profile (§3.3).
fn engine_config_for(
    paths: &rm_config::types::RustMixerPaths,
    profile: &rm_config::types::AppProfile,
) -> rm_audio::types::AudioEngineConfig {
    let mut config = cli::engine_config(paths, |key| std::env::var(key).ok());
    config.monitor_device_id = profile.monitor_device_id.clone().unwrap_or_default();
    config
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
        IpcCommand::TriggerSoundboard { .. } | IpcCommand::StopSoundboard => IpcResponse::Error {
            message: "soundboard feature is disabled in this build".to_owned(),
        },
        IpcCommand::SetExclusiveMode { session_guid } => {
            handle_exclusive_command(state, session_guid.as_str())
        },
        IpcCommand::SetChatChannel { channel } => handle_chat_command(state, channel.as_str()),
        IpcCommand::SetChannelPlugin {
            session_guid,
            plugin_id,
            bypassed,
        } => handle_plugin_command(state, session_guid.as_str(), plugin_id.as_str(), bypassed),
        IpcCommand::SetChannelVisible {
            session_guid,
            visible,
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
            if state.set_channel_visible(index, visible) {
                IpcResponse::Ok
            } else {
                IpcResponse::Error {
                    message: "channel index rejected".to_owned(),
                }
            }
        },
        IpcCommand::SetBusDevice { bus, device_id } => {
            // `AppState` stores the id in the profile, saves it and forwards
            // it to the engine (Monitor render client restart §3.1 / Stream
            // Bus thread restart §3.3).
            let lower = bus.to_ascii_lowercase();
            match lower.as_str() {
                "monitor" => {
                    state.set_monitor_device(device_id.as_str());
                    IpcResponse::Ok
                },
                "stream" => {
                    state.set_stream_device(device_id.as_str());
                    IpcResponse::Ok
                },
                _ => IpcResponse::Error {
                    message: format!("unknown bus '{bus}'"),
                },
            }
        },
        IpcCommand::DeleteProfile { name } => match state.delete_profile_named(name.as_str()) {
            Ok(_) => IpcResponse::Ok,
            Err(error) => IpcResponse::Error {
                message: error.to_string(),
            },
        },
        IpcCommand::ExportProfile { path } => {
            if path.is_empty() {
                return IpcResponse::Error {
                    message: "path must not be empty".to_owned(),
                };
            }
            match state.export_active_profile(std::path::Path::new(path.as_str())) {
                Ok(_) => IpcResponse::Ok,
                Err(error) => IpcResponse::Error {
                    message: error.to_string(),
                },
            }
        },
        IpcCommand::Ping => IpcResponse::Pong,
        IpcCommand::GetState => IpcResponse::StateSnapshot {
            json: serde_json::json!({
                "master_monitor_vol": state.master_monitor_vol,
                "master_stream_vol": state.master_stream_vol,
                "monitor_device": state.monitor_device_label(),
                "stream_device": state.stream_device_label(),
                "channels": state.channels.iter().map(|c| serde_json::json!({
                    "session": c.session_guid,
                    "name": c.name,
                    "volume": c.volume,
                    "muted": c.muted,
                    "bus": app::bus_label(c.bus),
                    "plugin": c.plugin_id,
                    "plugin_bypassed": c.plugin_bypassed,
                    "visible": c.visible,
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
        },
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
        },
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
        },
    }
}

/// Applies one IPC command with the soundboard bridge attached.
///
/// Compiled with both `ipc-api` and `soundboard`. Soundboard commands are
/// answered by the bridge; everything else falls through to
/// [`handle_ipc_request`].
#[cfg(all(feature = "ipc-api", feature = "soundboard"))]
fn handle_ipc_request_with_soundboard(
    state: &mut app::AppState,
    bridge: &Arc<Mutex<soundboard::SoundboardBridge>>,
    command: rm_ipc::types::IpcCommand,
) -> rm_ipc::types::IpcResponse {
    use rm_ipc::types::{IpcCommand, IpcResponse};
    match command {
        IpcCommand::TriggerSoundboard { clip, bus, volume } => {
            let Some(volume) = rm_ipc::server::clamp_volume(volume) else {
                return IpcResponse::Error {
                    message: "volume must be finite".to_owned(),
                };
            };
            let Ok(target_bus) = parse_bus(&bus) else {
                return IpcResponse::Error {
                    message: format!("unknown bus '{bus}'; expected \"Monitor\" or \"Stream\""),
                };
            };
            let mut bridge = bridge.lock();
            if bridge.trigger_on(clip.as_str(), target_bus, volume) {
                IpcResponse::Ok
            } else {
                IpcResponse::Error {
                    message: bridge.status().to_owned(),
                }
            }
        },
        IpcCommand::StopSoundboard => {
            let mut bridge = bridge.lock();
            if bridge.stop_all() {
                IpcResponse::Ok
            } else {
                IpcResponse::Error {
                    message: bridge.status().to_owned(),
                }
            }
        },
        other => handle_ipc_request(state, other),
    }
}

/// Parses a bus name from the IPC protocol (`"Monitor"` / `"Stream"`, case
/// insensitive).
#[cfg(all(feature = "ipc-api", feature = "soundboard"))]
fn parse_bus(bus: &str) -> Result<rm_audio::types::BusKind, ()> {
    if bus.eq_ignore_ascii_case("monitor") {
        Ok(rm_audio::types::BusKind::Monitor)
    } else if bus.eq_ignore_ascii_case("stream") {
        Ok(rm_audio::types::BusKind::Stream)
    } else {
        Err(())
    }
}

/// Initializes the global tracing subscriber.
///
/// Every run writes the structured JSON log described in §4.7 to
/// `%LOCALAPPDATA%\RustMixer\logs\crash.log`: the previous run's file is
/// rotated to `crash-<timestamp>.log` and only the last
/// [`rm_config::MAX_CRASH_LOG_FILES`] are kept
/// ([`rm_config::rotate_crash_log`]). Without `%LOCALAPPDATA%` (or when the
/// log directory cannot be prepared) logs go to stderr with the
/// `RUSTMIXER_LOG` / `RUST_LOG` filter instead — a log problem never stops
/// the application from starting (§4.5, §9.2).
///
/// # Errors
///
/// Reserved for a subscriber that cannot be installed; a broken log directory
/// degrades to stderr rather than failing.
fn init_tracing() -> anyhow::Result<()> {
    let filter = tracing_subscriber::EnvFilter::try_from_env("RUSTMIXER_LOG")
        .or_else(|_| tracing_subscriber::EnvFilter::try_from_default_env())
        .unwrap_or(tracing_subscriber::EnvFilter::new("info"));

    match open_crash_log() {
        Some(file) => {
            tracing_subscriber::fmt()
                .json()
                .with_env_filter(filter)
                .with_current_span(false)
                .with_writer(std::sync::Mutex::new(file))
                .init();
        },
        None => {
            tracing_subscriber::fmt()
                .with_env_filter(filter)
                .with_ansi(false)
                .init();
        },
    }
    Ok(())
}

/// Prepares this run's `crash.log` and opens it for appending (§4.7).
///
/// Returns `None` when the log cannot be set up; nothing is logged about the
/// failure because tracing is not installed yet (the caller falls back to
/// stderr, which is self-explanatory on a terminal).
#[must_use]
fn open_crash_log() -> Option<std::fs::File> {
    let paths = rm_config::types::RustMixerPaths::from_env().ok()?;
    let path = rm_config::rotate_crash_log(&paths.logs, std::time::SystemTime::now()).ok()?;
    std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
        .ok()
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
            .push(crate::app::ChannelViewModel::from_profile(
                &profile, "Spotify",
            ));
        state.channels[0].session_guid = Some("g-1".to_owned());
        state.profile.channels.insert("g-1".to_owned(), profile);
        state
    }

    #[test]
    fn ping_answers_pong_and_get_state_reports_the_live_values() {
        let mut state = state_with_channel("ping");
        assert_eq!(
            handle_ipc_request(&mut state, IpcCommand::Ping),
            IpcResponse::Pong
        );

        state.set_master_volume("Monitor", 0.4);
        state.set_master_volume("Stream", 0.6);
        match handle_ipc_request(&mut state, IpcCommand::GetState) {
            IpcResponse::StateSnapshot { json } => {
                let value: serde_json::Value = serde_json::from_str(&json).expect("json");
                let monitor = value["master_monitor_vol"]
                    .as_f64()
                    .expect("monitor volume");
                let stream = value["master_stream_vol"].as_f64().expect("stream volume");
                assert!((monitor - 0.4).abs() < 1e-6, "monitor {monitor}");
                assert!((stream - 0.6).abs() < 1e-6, "stream {stream}");
                let channels = value["channels"].as_array().expect("channels array");
                assert_eq!(channels.len(), 1);
                assert_eq!(channels[0]["session"], "g-1");
                assert_eq!(channels[0]["bus"], "Monitor");
            },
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
            .push(crate::app::ChannelViewModel::from_profile(
                &second, "Discord",
            ));
        state.channels[1].session_guid = Some("g-2".to_owned());
        state.profile.channels.insert("g-2".to_owned(), second);
        let target_second = IpcCommand::SetVolume {
            session_guid: "g-2".to_owned(),
            volume: 0.75,
        };
        assert_eq!(
            handle_ipc_request(&mut state, target_second),
            IpcResponse::Ok
        );
        assert!((state.channels[1].volume - 0.75).abs() < 1e-6);
        assert!((state.channels[0].volume - 0.25).abs() < 1e-6);
    }

    /// Builds a state with one live channel (`g-1`, session id derived from it)
    /// and an attached exclusive-mode handle.
    #[cfg(feature = "exclusive-mode")]
    fn state_with_exclusive(
        tag: &str,
    ) -> (AppState, std::sync::Arc<rm_audio::exclusive::ExclusiveMode>) {
        let mut state = state_with_channel(tag);
        state.channels[0].session_id = Some(rm_audio::types::SessionId::from_guid_str("g-1"));
        let mode = std::sync::Arc::new(rm_audio::exclusive::ExclusiveMode::new());
        state.attach_exclusive_mode(std::sync::Arc::clone(&mode));
        (state, mode)
    }

    #[cfg(feature = "exclusive-mode")]
    #[test]
    fn set_exclusive_mode_enters_switches_and_leaves_through_ipc() {
        let (mut state, mode) = state_with_exclusive("exclusive-ipc");
        let enter = IpcCommand::SetExclusiveMode {
            session_guid: "g-1".to_owned(),
        };
        assert_eq!(handle_ipc_request(&mut state, enter), IpcResponse::Ok);
        assert!(mode.owns(rm_audio::types::SessionId::from_guid_str("g-1")));
        assert!(state.channels[0].exclusive);
        assert_eq!(state.exclusive_owner_label(), "Spotify");

        let leave = IpcCommand::SetExclusiveMode {
            session_guid: String::new(),
        };
        assert_eq!(handle_ipc_request(&mut state, leave), IpcResponse::Ok);
        assert!(!mode.is_active());
        assert!(!state.channels[0].exclusive);

        // Leaving again reports that nothing was active.
        let leave_again = IpcCommand::SetExclusiveMode {
            session_guid: String::new(),
        };
        match handle_ipc_request(&mut state, leave_again) {
            IpcResponse::Error { message } => assert!(message.contains("not active"), "{message}"),
            other => panic!("expected error, got {other:?}"),
        }

        // An unknown session cannot take the output.
        let unknown = IpcCommand::SetExclusiveMode {
            session_guid: "nope".to_owned(),
        };
        match handle_ipc_request(&mut state, unknown) {
            IpcResponse::Error { message } => assert!(message.contains("nope"), "{message}"),
            other => panic!("expected error, got {other:?}"),
        }
        assert!(!mode.is_active());
    }

    #[cfg(feature = "exclusive-mode")]
    #[test]
    fn set_exclusive_mode_rejects_a_channel_without_a_live_session() {
        let mut state = state_with_channel("exclusive-offline");
        let mode = std::sync::Arc::new(rm_audio::exclusive::ExclusiveMode::new());
        state.attach_exclusive_mode(std::sync::Arc::clone(&mode));
        // `state_with_channel` leaves `session_id = None` (profile-only).
        let enter = IpcCommand::SetExclusiveMode {
            session_guid: "g-1".to_owned(),
        };
        match handle_ipc_request(&mut state, enter) {
            IpcResponse::Error { message } => assert!(message.contains("not live"), "{message}"),
            other => panic!("expected error, got {other:?}"),
        }
        assert!(!mode.is_active());
        assert!(!state.exclusive_active());
    }

    #[cfg(not(feature = "exclusive-mode"))]
    #[test]
    fn set_exclusive_mode_reports_the_feature_is_disabled_without_exclusive_mode() {
        let mut state = state_with_channel("exclusive-off");
        let enter = IpcCommand::SetExclusiveMode {
            session_guid: "g-1".to_owned(),
        };
        match handle_ipc_request(&mut state, enter) {
            IpcResponse::Error { message } => {
                assert!(message.contains("exclusive-mode"), "{message}")
            },
            other => panic!("expected error, got {other:?}"),
        }
        let leave = IpcCommand::SetExclusiveMode {
            session_guid: String::new(),
        };
        match handle_ipc_request(&mut state, leave) {
            IpcResponse::Error { message } => {
                assert!(message.contains("exclusive-mode"), "{message}")
            },
            other => panic!("expected error, got {other:?}"),
        }
    }

    #[test]
    fn soundboard_commands_report_the_feature_is_disabled_without_soundboard() {
        let mut state = state_with_channel("sb-off");
        let trigger = IpcCommand::TriggerSoundboard {
            clip: "airhorn".to_owned(),
            bus: "Monitor".to_owned(),
            volume: 1.0,
        };
        match handle_ipc_request(&mut state, trigger) {
            IpcResponse::Error { message } => assert!(message.contains("soundboard"), "{message}"),
            other => panic!("expected error, got {other:?}"),
        }
        match handle_ipc_request(&mut state, IpcCommand::StopSoundboard) {
            IpcResponse::Error { message } => assert!(message.contains("soundboard"), "{message}"),
            other => panic!("expected error, got {other:?}"),
        }
    }

    #[test]
    fn set_bus_device_stores_the_choice_and_rejects_unknown_buses() {
        let mut state = state_with_channel("bus-device");
        assert_eq!(
            handle_ipc_request(
                &mut state,
                IpcCommand::SetBusDevice {
                    bus: "Monitor".to_owned(),
                    device_id: "headset".to_owned(),
                }
            ),
            IpcResponse::Ok
        );
        assert_eq!(state.profile.monitor_device_id.as_deref(), Some("headset"));
        assert_eq!(state.monitor_device_label(), "headset");

        // Case-insensitive bus name, empty id = default / virtual device.
        assert_eq!(
            handle_ipc_request(
                &mut state,
                IpcCommand::SetBusDevice {
                    bus: "stream".to_owned(),
                    device_id: String::new(),
                }
            ),
            IpcResponse::Ok
        );
        assert_eq!(state.profile.stream_device_id, None);
        assert_eq!(state.stream_device_label(), "(not configured)");

        match handle_ipc_request(
            &mut state,
            IpcCommand::SetBusDevice {
                bus: "Surround".to_owned(),
                device_id: "x".to_owned(),
            },
        ) {
            IpcResponse::Error { message } => assert!(message.contains("Surround"), "{message}"),
            other => panic!("expected an error, got {other:?}"),
        }
        // The failed command changed nothing.
        assert_eq!(state.profile.monitor_device_id.as_deref(), Some("headset"));
    }

    #[test]
    fn set_channel_visible_hides_and_shows_the_strip_without_muting() {
        let mut state = state_with_channel("visible");
        assert!(state.channels[0].visible);
        assert_eq!(
            handle_ipc_request(
                &mut state,
                IpcCommand::SetChannelVisible {
                    session_guid: "g-1".to_owned(),
                    visible: false,
                }
            ),
            IpcResponse::Ok
        );
        assert!(!state.channels[0].visible);
        assert!(!state.channels[0].muted);
        assert!(!state.profile.channels["g-1"].visible);
        assert!(state.channel_model().is_empty());

        assert_eq!(
            handle_ipc_request(
                &mut state,
                IpcCommand::SetChannelVisible {
                    session_guid: "g-1".to_owned(),
                    visible: true,
                }
            ),
            IpcResponse::Ok
        );
        assert!(state.channels[0].visible);
        assert_eq!(state.channel_model().len(), 1);

        // An unknown session is an error, not a silent no-op.
        assert!(matches!(
            handle_ipc_request(
                &mut state,
                IpcCommand::SetChannelVisible {
                    session_guid: "nope".to_owned(),
                    visible: false,
                }
            ),
            IpcResponse::Error { .. }
        ));
    }

    #[test]
    fn get_state_reports_visibility_and_the_output_devices() {
        let mut state = state_with_channel("state-snapshot");
        state.set_monitor_device("headset");
        assert_eq!(
            handle_ipc_request(
                &mut state,
                IpcCommand::SetChannelVisible {
                    session_guid: "g-1".to_owned(),
                    visible: false,
                }
            ),
            IpcResponse::Ok
        );
        match handle_ipc_request(&mut state, IpcCommand::GetState) {
            IpcResponse::StateSnapshot { json } => {
                let value: serde_json::Value = serde_json::from_str(&json).expect("json");
                assert_eq!(value["monitor_device"], "headset");
                assert_eq!(value["stream_device"], "(not configured)");
                assert_eq!(value["channels"][0]["visible"], false);
            },
            other => panic!("unexpected response: {other:?}"),
        }
    }

    #[test]
    fn delete_profile_removes_the_file_but_never_the_active_one() {
        let mut state = state_with_channel("delete-ipc");
        state.save_on_close().expect("save active");
        state.save_profile_as("Streaming").expect("save as");
        state.switch_profile("Default").expect("switch back");

        assert_eq!(
            handle_ipc_request(
                &mut state,
                IpcCommand::DeleteProfile {
                    name: "Streaming".to_owned(),
                }
            ),
            IpcResponse::Ok
        );
        assert!(!state.paths.profiles.join("Streaming.toml").exists());

        match handle_ipc_request(
            &mut state,
            IpcCommand::DeleteProfile {
                name: "Default".to_owned(),
            },
        ) {
            IpcResponse::Error { message } => {
                assert!(
                    message.contains("active profile cannot be deleted"),
                    "{message}"
                );
            },
            other => panic!("expected an error, got {other:?}"),
        }
        assert!(state.paths.profiles.join("Default.toml").exists());
    }

    #[test]
    fn export_profile_writes_the_requested_file_and_reports_failures() {
        let mut state = state_with_channel("export-ipc");
        let target = state.paths.base.join("out").join("profile.json");
        assert_eq!(
            handle_ipc_request(
                &mut state,
                IpcCommand::ExportProfile {
                    path: target.display().to_string(),
                }
            ),
            IpcResponse::Ok
        );
        let value: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&target).expect("exported"))
                .expect("json");
        assert_eq!(value["name"], "Default");

        // An empty path and an unwritable target are errors (§4.5).
        assert!(matches!(
            handle_ipc_request(
                &mut state,
                IpcCommand::ExportProfile {
                    path: String::new()
                }
            ),
            IpcResponse::Error { .. }
        ));
        let blocker = state.paths.base.join("blocker");
        std::fs::write(&blocker, "file").expect("blocker");
        assert!(matches!(
            handle_ipc_request(
                &mut state,
                IpcCommand::ExportProfile {
                    path: blocker.join("x.toml").display().to_string(),
                }
            ),
            IpcResponse::Error { .. }
        ));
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
    #[cfg(not(feature = "chat"))]
    #[test]
    fn set_chat_channel_reports_the_feature_is_disabled_without_chat() {
        let mut state = state_with_channel("chat-off");
        let connect = IpcCommand::SetChatChannel {
            channel: "MyChannel".to_owned(),
        };
        match handle_ipc_request(&mut state, connect) {
            IpcResponse::Error { message } => {
                assert!(message.contains("chat feature is disabled"), "{message}");
            },
            other => panic!("expected error, got {other:?}"),
        }
        let stop = IpcCommand::SetChatChannel {
            channel: String::new(),
        };
        match handle_ipc_request(&mut state, stop) {
            IpcResponse::Error { message } => {
                assert!(message.contains("chat feature is disabled"), "{message}");
            },
            other => panic!("expected error, got {other:?}"),
        }
    }

    #[cfg(feature = "chat")]
    #[test]
    fn set_chat_channel_connects_reports_errors_and_disconnects_through_ipc() {
        let mut state = state_with_channel("chat-ipc");
        let bridge = std::sync::Arc::new(parking_lot::Mutex::new(crate::chat::ChatBridge::new()));
        state.attach_chat_bridge(std::sync::Arc::clone(&bridge));
        // Scripted transport: the IPC path never opens a real socket.
        state.set_chat_transport(crate::app::ChatTransportProvider::new(|| {
            Box::new(crate::chat::test_support::HoldOpenFactory::new())
        }));

        // Disconnect with no session -> explicit error.
        let stop = IpcCommand::SetChatChannel {
            channel: String::new(),
        };
        assert_eq!(
            handle_ipc_request(&mut state, stop),
            IpcResponse::Error {
                message: "chat is not connected".to_owned(),
            }
        );

        // An invalid channel is rejected with the validation reason.
        let bad = IpcCommand::SetChatChannel {
            channel: "bad name".to_owned(),
        };
        match handle_ipc_request(&mut state, bad) {
            IpcResponse::Error { message } => {
                assert!(message.contains("invalid channel"), "{message}");
            },
            other => panic!("expected error, got {other:?}"),
        }
        assert!(!bridge.lock().is_running());

        // A valid channel starts a session; the status line reflects it.
        let good = IpcCommand::SetChatChannel {
            channel: "MyChannel".to_owned(),
        };
        assert_eq!(handle_ipc_request(&mut state, good), IpcResponse::Ok);
        assert_eq!(bridge.lock().channel(), Some("#mychannel"));
        assert_eq!(bridge.lock().status(), "chat connecting: #mychannel");
        assert!(
            bridge.lock().is_running(),
            "connecting must actually start the runtime"
        );

        // Disconnecting a running session answers Ok and clears the channel
        // state to disconnected, stopping the runtime.
        let stop = IpcCommand::SetChatChannel {
            channel: String::new(),
        };
        assert_eq!(handle_ipc_request(&mut state, stop), IpcResponse::Ok);
        assert_eq!(bridge.lock().status(), "chat disconnected");
        assert!(!bridge.lock().is_running());
        assert!(!bridge.lock().is_connected());
    }

    #[cfg(not(feature = "clap-plugins"))]
    #[test]
    fn set_channel_plugin_reports_the_feature_is_disabled_without_clap_plugins() {
        let mut state = state_with_channel("plugin-off");
        let set = IpcCommand::SetChannelPlugin {
            session_guid: "g-1".to_owned(),
            plugin_id: "native:gain-trim".to_owned(),
            bypassed: false,
        };
        match handle_ipc_request(&mut state, set) {
            IpcResponse::Error { message } => {
                assert!(
                    message.contains("clap-plugins feature is disabled"),
                    "{message}"
                );
            },
            other => panic!("expected error, got {other:?}"),
        }
    }

    #[cfg(feature = "clap-plugins")]
    #[test]
    fn set_channel_plugin_selects_bypasses_and_clears_through_ipc() {
        let mut state = state_with_channel("plugin-ipc");
        state.channels[0].session_id = Some(rm_audio::types::SessionId::from_guid_str("g-1"));
        let manager = std::sync::Arc::new(rm_audio::plugins::PluginManager::native());
        state.attach_plugin_manager(std::sync::Arc::clone(&manager));

        // Unknown session is rejected.
        let unknown = IpcCommand::SetChannelPlugin {
            session_guid: "nope".to_owned(),
            plugin_id: rm_audio::plugins::NATIVE_GAIN_ID.to_owned(),
            bypassed: false,
        };
        match handle_ipc_request(&mut state, unknown) {
            IpcResponse::Error { message } => {
                assert!(message.contains("unknown session"), "{message}")
            },
            other => panic!("expected error, got {other:?}"),
        }

        // Unknown plugin is rejected with the manager's message.
        let bad = IpcCommand::SetChannelPlugin {
            session_guid: "g-1".to_owned(),
            plugin_id: "com.missing.fx".to_owned(),
            bypassed: false,
        };
        match handle_ipc_request(&mut state, bad) {
            IpcResponse::Error { message } => {
                assert!(message.contains("unknown plugin"), "{message}")
            },
            other => panic!("expected error, got {other:?}"),
        }
        assert!(state.channels[0].plugin_id.is_empty());

        // Selecting a valid plugin succeeds and shows up in the snapshot.
        let select = IpcCommand::SetChannelPlugin {
            session_guid: "g-1".to_owned(),
            plugin_id: rm_audio::plugins::NATIVE_GAIN_ID.to_owned(),
            bypassed: false,
        };
        assert_eq!(handle_ipc_request(&mut state, select), IpcResponse::Ok);
        assert_eq!(
            state.channels[0].plugin_id,
            rm_audio::plugins::NATIVE_GAIN_ID
        );
        assert!(!state.channels[0].plugin_bypassed);
        match handle_ipc_request(&mut state, IpcCommand::GetState) {
            IpcResponse::StateSnapshot { json } => {
                let value: serde_json::Value = serde_json::from_str(&json).expect("json");
                assert_eq!(
                    value["channels"][0]["plugin"].as_str(),
                    Some(rm_audio::plugins::NATIVE_GAIN_ID)
                );
                assert_eq!(
                    value["channels"][0]["plugin_bypassed"].as_bool(),
                    Some(false)
                );
            },
            other => panic!("expected snapshot, got {other:?}"),
        }

        // The `bypassed` flag is applied right after selecting.
        let select_bypassed = IpcCommand::SetChannelPlugin {
            session_guid: "g-1".to_owned(),
            plugin_id: rm_audio::plugins::NATIVE_PASSTHROUGH_ID.to_owned(),
            bypassed: true,
        };
        assert_eq!(
            handle_ipc_request(&mut state, select_bypassed),
            IpcResponse::Ok
        );
        assert_eq!(
            state.channels[0].plugin_id,
            rm_audio::plugins::NATIVE_PASSTHROUGH_ID
        );
        assert!(state.channels[0].plugin_bypassed);

        // An empty plugin id clears the slot.
        let clear = IpcCommand::SetChannelPlugin {
            session_guid: "g-1".to_owned(),
            plugin_id: String::new(),
            bypassed: false,
        };
        assert_eq!(handle_ipc_request(&mut state, clear), IpcResponse::Ok);
        assert!(state.channels[0].plugin_id.is_empty());
        assert!(!state.channels[0].plugin_bypassed);
        assert!(!manager.has_plugin(rm_audio::types::SessionId::from_guid_str("g-1")));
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
    // `ModelRc::iter()` / `row_count()` come from the `Model` trait in Slint.
    use parking_lot::Mutex;
    use rm_config::types::{ChannelProfile, RustMixerPaths, SessionGuid};
    use slint::Model;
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
    fn engine_handles_are_attached_and_device_changes_reach_the_engine() {
        // The wiring of `main()` is exercised here: the UI state must drive the
        // real engine handle created from the profile.
        let state = temp_state("engine-handles");
        let root = state.paths.base.clone();
        let paths = RustMixerPaths::under(&root);

        let mut state = state;
        state.profile.monitor_device_id = None;
        state.profile.stream_device_id = None;
        let config = super::engine_config_for(&paths, &state.profile);
        assert_eq!(config.monitor_device_id, "");
        let engine = std::sync::Arc::new(rm_audio::AudioEngine::new(config).expect("engine"));
        super::attach_engine_handles(&mut state, &engine);

        // A default-device change restarts the Monitor render client (§3.1).
        assert!(!engine.render_restart_pending());
        let _ = state.apply_session_event(&rm_audio::types::SessionEvent::DefaultDeviceChanged {
            new_device_id: "speakers-x".to_owned(),
        });
        assert!(engine.render_restart_pending());
        assert!(
            state.status_text.contains("render client restarted"),
            "{}",
            state.status_text
        );
        // No explicit Monitor device is configured, so the engine keeps
        // following the system default instead of pinning the new id.
        assert_eq!(engine.monitor_device(), "");

        // An explicit choice is forwarded to the engine (§3.3).
        state.set_monitor_device("headset");
        assert_eq!(engine.monitor_device(), "headset");
        state.set_stream_device("usb-dac");
        assert_eq!(engine.stream_device().as_deref(), Some("usb-dac"));
        // ...and back to the defaults.
        state.set_monitor_device("");
        state.set_stream_device("");
        assert_eq!(engine.monitor_device(), "");
        assert_eq!(engine.stream_device(), None);

        // Master fader writes reach the shared atomics the mixer reads (§0.5).
        state.set_master_volume("Monitor", 0.25);
        let stored = engine
            .master_volume()
            .load(std::sync::atomic::Ordering::Acquire);
        assert!((stored - 0.25).abs() < 1e-6, "{stored}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn the_profile_devices_seed_the_engine_configuration() {
        let state = temp_state("engine-config");
        let root = state.paths.base.clone();
        let paths = RustMixerPaths::under(&root);
        let mut profile = state.profile.clone();
        profile.monitor_device_id = Some("headset".to_owned());
        profile.stream_device_id = Some("usb-dac".to_owned());
        let config = super::engine_config_for(&paths, &profile);
        assert_eq!(config.monitor_device_id, "headset");
        // The Stream device is applied through the hot setter instead, so the
        // configuration keeps the canonical default.
        assert_eq!(config.stream_device_id, None);
        let engine = rm_audio::AudioEngine::new(config).expect("engine");
        assert_eq!(engine.monitor_device(), "headset");
        assert!(!engine.on_default_device_changed("speakers"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_crash_recovery_is_written_to_crash_log_and_shown_in_the_window() {
        let mut state = temp_state("crash-log");
        let root = state.paths.base.clone();
        let now = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_800_000_000);
        let path = state.record_crash_recovery(now).expect("crash log");
        assert!(path.ends_with("logs/crash.log"), "{path:?}");

        let _ = state.apply_session_event(&rm_audio::types::SessionEvent::CrashRecovered);
        let ui = crate::test_platform::new_window();
        state.sync_to_window(&ui);
        assert!(ui
            .get_status_text()
            .as_str()
            .starts_with("recovered from crash"));
        assert!(ui.get_status_text().as_str().contains("crash.log"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn the_notice_banner_is_published_for_a_recovered_profile() {
        // §4.5/§9.2: a broken profile never stops startup; the reason is shown
        // as a dismissible notice.
        let root = std::env::temp_dir().join(format!(
            "rm-ui-broken-profile-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos())
        ));
        std::fs::create_dir_all(root.join("profiles")).expect("profiles dir");
        std::fs::write(root.join("profiles").join("Default.toml"), "broken ===").expect("write");

        let mut state =
            AppState::new(RustMixerPaths::under(&root), DEFAULT_PROFILE_NAME, true).expect("state");
        let ui = crate::test_platform::new_window();
        state.sync_to_window(&ui);
        assert!(ui.get_notice_visible());
        assert!(ui.get_notice_text().as_str().contains("defaults restored"));
        assert!(state.dismiss_notice());
        state.publish_notice(&ui);
        assert!(!ui.get_notice_visible());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn the_bus_headers_show_the_default_device_labels_before_any_choice() {
        let root = std::env::temp_dir().join(format!(
            "rm-ui-device-labels-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos())
        ));
        std::fs::create_dir_all(&root).expect("temp root");
        let mut state = crate::app::AppState::new(
            rm_config::types::RustMixerPaths::under(&root),
            crate::app::DEFAULT_PROFILE_NAME,
            true,
        )
        .expect("state");

        let ui = crate::test_platform::new_window();
        state.sync_to_window(&ui);
        // No device stored in the profile: the headers show the translated
        // placeholders, never the empty id the profile would hold (§3.3).
        assert_eq!(ui.get_monitor_device().as_str(), "(system default)");
        assert_eq!(ui.get_stream_device().as_str(), "(not configured)");

        state.set_monitor_device("headset");
        state.set_stream_device("usb-dac");
        state.sync_to_window(&ui);
        assert_eq!(ui.get_monitor_device().as_str(), "headset");
        assert_eq!(ui.get_stream_device().as_str(), "usb-dac");

        // The Settings panel republishes the same labels when it is opened.
        state.set_monitor_device("");
        state.set_stream_device("");
        state.open_settings();
        state.publish_settings(&ui);
        assert_eq!(ui.get_monitor_device().as_str(), "(system default)");
        assert_eq!(ui.get_stream_device().as_str(), "(not configured)");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn dsp_panel_callbacks_drive_the_editor_through_the_window() {
        let state = Arc::new(Mutex::new(temp_state("dsp")));
        let ui = crate::test_platform::new_window();
        crate::app::wire_callbacks(&ui, Arc::clone(&state));

        ui.invoke_channel_dsp_requested(0);
        assert!(ui.get_dsp_active());
        assert_eq!(ui.get_dsp_channel_name().as_str(), "Spotify");

        ui.invoke_dsp_stage_toggled("gate".into(), true);
        ui.invoke_dsp_param_changed("gate_threshold_db".into(), -40.0);
        ui.invoke_dsp_eq_band_changed(2, "freq_hz".into(), 1500.0);
        {
            let state = state.lock();
            let draft = state.dsp_editor().expect("editor").draft();
            assert!(draft.gate_enabled);
            assert!((draft.gate_threshold_db + 40.0).abs() < 1e-6);
            assert!((draft.eq_bands[2].freq_hz - 1500.0).abs() < 1e-6);
        }
        let model = ui.get_dsp();
        assert!(model.dirty);

        ui.invoke_dsp_reset_requested();
        assert!(!ui.get_dsp().dirty);

        ui.invoke_dsp_stage_toggled("limiter".into(), true);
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

#[cfg(all(test, feature = "ipc-api", feature = "soundboard"))]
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
mod ipc_soundboard_tests {
    use super::handle_ipc_request_with_soundboard;
    use crate::app::{AppState, DEFAULT_PROFILE_NAME};
    use crate::soundboard::SoundboardBridge;
    use parking_lot::Mutex;
    use rm_audio::{encode_wav_pcm16, Soundboard, SoundboardPlayer};
    use rm_config::types::RustMixerPaths;
    use rm_ipc::types::{IpcCommand, IpcResponse};
    use slint::Model;
    use std::sync::Arc;

    /// Builds a state + soundboard bridge with one clip (`airhorn`) and a
    /// player consuming the trigger queue.
    fn setup(
        tag: &str,
    ) -> (
        AppState,
        Arc<Mutex<SoundboardBridge>>,
        Arc<Soundboard>,
        SoundboardPlayer,
        std::path::PathBuf,
    ) {
        let root = std::env::temp_dir().join(format!(
            "rm-ui-ipc-sb-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos())
        ));
        let clip_dir = root.join(crate::soundboard::SOUNDBOARD_DIR);
        std::fs::create_dir_all(&clip_dir).expect("clip dir");
        // 2400 stereo frames = five 480-frame render blocks, so the voice is
        // still sounding after one mix.
        let bytes = encode_wav_pcm16(&[0.5_f32; 4800], 2);
        std::fs::write(clip_dir.join("airhorn.wav"), bytes).expect("clip file");

        let state =
            AppState::new(RustMixerPaths::under(&root), DEFAULT_PROFILE_NAME, true).expect("state");
        let mut bridge = SoundboardBridge::for_base_path(&root);
        let handle = Arc::new(Soundboard::new());
        let player = SoundboardPlayer::new(Arc::clone(&handle));
        bridge.attach(Arc::clone(&handle));
        (state, Arc::new(Mutex::new(bridge)), handle, player, root)
    }

    #[test]
    fn trigger_soundboard_plays_the_named_clip_on_the_requested_bus() {
        let (mut state, bridge, handle, mut player, root) = setup("trigger");
        let command = IpcCommand::TriggerSoundboard {
            clip: "airhorn".to_owned(),
            bus: "Stream".to_owned(),
            volume: 0.5,
        };
        assert_eq!(
            handle_ipc_request_with_soundboard(&mut state, &bridge, command),
            IpcResponse::Ok
        );
        assert_eq!(bridge.lock().status(), "playing 'airhorn'");

        // The engine player picks the trigger up on its next block and mixes
        // it into the Stream Bus only.
        let mut monitor = vec![0.0_f32; 960];
        let mut stream = vec![0.0_f32; 960];
        player.mix(&mut monitor, &mut stream, 480);
        assert!(monitor.iter().all(|sample| *sample == 0.0));
        // 0.5 * 0.5 = 0.25 on the first stream sample.
        assert!((stream[0] - 0.25).abs() < 2e-3, "stream[0] = {}", stream[0]);
        assert_eq!(handle.active_voices(), 1);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn stop_soundboard_and_error_responses() {
        let (mut state, bridge, _handle, mut player, root) = setup("errors");
        let trigger = IpcCommand::TriggerSoundboard {
            clip: "airhorn".to_owned(),
            bus: "Monitor".to_owned(),
            volume: 1.0,
        };
        assert_eq!(
            handle_ipc_request_with_soundboard(&mut state, &bridge, trigger),
            IpcResponse::Ok
        );
        let mut monitor = vec![0.0_f32; 960];
        let mut stream = vec![0.0_f32; 960];
        player.mix(&mut monitor, &mut stream, 480);
        assert_eq!(player.active_voices(), 1);

        assert_eq!(
            handle_ipc_request_with_soundboard(&mut state, &bridge, IpcCommand::StopSoundboard),
            IpcResponse::Ok
        );
        monitor.fill(0.0);
        player.mix(&mut monitor, &mut stream, 480);
        assert!(monitor.iter().all(|sample| *sample == 0.0));

        let unknown = IpcCommand::TriggerSoundboard {
            clip: "nope".to_owned(),
            bus: "Monitor".to_owned(),
            volume: 1.0,
        };
        match handle_ipc_request_with_soundboard(&mut state, &bridge, unknown) {
            IpcResponse::Error { message } => assert!(message.contains("nope"), "{message}"),
            other => panic!("expected error, got {other:?}"),
        }
        let bad_bus = IpcCommand::TriggerSoundboard {
            clip: "airhorn".to_owned(),
            bus: "Rear".to_owned(),
            volume: 1.0,
        };
        match handle_ipc_request_with_soundboard(&mut state, &bridge, bad_bus) {
            IpcResponse::Error { message } => assert!(message.contains("Rear"), "{message}"),
            other => panic!("expected error, got {other:?}"),
        }
        let nan = IpcCommand::TriggerSoundboard {
            clip: "airhorn".to_owned(),
            bus: "Monitor".to_owned(),
            volume: f32::NAN,
        };
        match handle_ipc_request_with_soundboard(&mut state, &bridge, nan) {
            IpcResponse::Error { message } => assert!(message.contains("finite"), "{message}"),
            other => panic!("expected error, got {other:?}"),
        }
        // A finite volume outside 0..1 is clamped rather than rejected.
        let loud = IpcCommand::TriggerSoundboard {
            clip: "airhorn".to_owned(),
            bus: "Monitor".to_owned(),
            volume: 3.5,
        };
        assert_eq!(
            handle_ipc_request_with_soundboard(&mut state, &bridge, loud),
            IpcResponse::Ok
        );
        monitor.fill(0.0);
        stream.fill(0.0);
        player.mix(&mut monitor, &mut stream, 480);
        assert!(
            monitor.iter().any(|sample| *sample > 0.45),
            "clamped to full scale"
        );
        assert!(monitor.iter().all(|sample| *sample <= 1.0));
        // Non-soundboard commands still reach the normal handler.
        assert_eq!(
            handle_ipc_request_with_soundboard(&mut state, &bridge, IpcCommand::Ping),
            IpcResponse::Pong
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn soundboard_callbacks_trigger_and_stop_through_the_window() {
        let (_state, bridge, handle, mut player, root) = setup("window");
        let ui = crate::test_platform::new_window();
        crate::app::wire_soundboard_callbacks(&ui, Arc::clone(&bridge));
        assert!(ui.get_soundboard_enabled());
        assert_eq!(ui.get_soundboard_clips().row_count(), 1);
        assert_eq!(
            ui.get_soundboard_clips()
                .row_data(0)
                .expect("clip 0")
                .id
                .as_str(),
            "airhorn"
        );
        assert!(ui
            .get_soundboard_clips()
            .row_data(0)
            .expect("clip 0")
            .label
            .as_str()
            .contains("airhorn"));
        assert_eq!(
            ui.get_soundboard_clips()
                .row_data(0)
                .expect("clip 0")
                .bus
                .as_str(),
            "Monitor"
        );

        ui.invoke_soundboard_triggered("airhorn".into());
        assert_eq!(ui.get_soundboard_status().as_str(), "playing 'airhorn'");
        let mut monitor = vec![0.0_f32; 960];
        let mut stream = vec![0.0_f32; 960];
        player.mix(&mut monitor, &mut stream, 480);
        assert!(monitor.iter().any(|sample| *sample > 0.4));
        assert_eq!(handle.active_voices(), 1);

        ui.invoke_soundboard_triggered("missing".into());
        assert!(ui.get_soundboard_status().as_str().contains("missing"));

        ui.invoke_soundboard_stop_requested();
        assert_eq!(ui.get_soundboard_status().as_str(), "soundboard stopped");
        monitor.fill(0.0);
        player.mix(&mut monitor, &mut stream, 480);
        assert_eq!(player.active_voices(), 0);
        let _ = std::fs::remove_dir_all(&root);
    }
}

#[cfg(test)]
mod settings_wiring_tests {
    //! Every UI feature combination must compile and wire the Settings panel
    //! callbacks (the Settings overlay is not feature-gated, §0.6).

    #[test]
    fn settings_callbacks_are_wired_in_this_build() {
        let root = std::env::temp_dir().join(format!(
            "rm-ui-settings-wiring-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos())
        ));
        std::fs::create_dir_all(&root).expect("temp root");
        let state = std::sync::Arc::new(parking_lot::Mutex::new(
            crate::app::AppState::new(
                rm_config::types::RustMixerPaths::under(&root),
                "Default",
                true,
            )
            .expect("state"),
        ));
        let ui = crate::test_platform::new_window();
        crate::app::wire_settings_callbacks(&ui, state);
        // Opening through the callback publishes the panel state.
        ui.invoke_settings_open_requested();
        assert!(ui.get_settings_open());
        assert_eq!(ui.get_settings_labels().close.as_str(), "Close");
        let _ = std::fs::remove_dir_all(&root);
    }
}

#[cfg(test)]
mod startup_visibility_tests {
    use super::should_start_hidden;

    #[test]
    fn hidden_start_requires_minimized_and_a_tray() {
        assert!(should_start_hidden(true, true));
        assert!(!should_start_hidden(true, false));
        assert!(!should_start_hidden(false, true));
        assert!(!should_start_hidden(false, false));
    }
}
