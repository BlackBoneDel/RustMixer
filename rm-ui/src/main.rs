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
    let engine = AudioEngine::new(AudioEngineConfig::default()).context("creating the audio engine")?;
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
    }

    // Starting the render loop is degradable (§9.2): a missing endpoint is
    // logged and the UI keeps running with silent output.
    if let Err(error) = engine.start() {
        tracing::warn!(%error, "audio engine did not start; continuing silently");
    }

    let ui = MainWindow::new().context("creating the Slint main window")?;
    {
        let state = state.lock();
        state.sync_to_window(&ui);
    }
    app::wire_callbacks(&ui, Arc::clone(&state));

    // Periodic UI refresh (meters and level read-outs from the shared atomics).
    // `channels_dirty` lets the audio bridge request a channel-model rebuild
    // without the timer having to diff the whole list on every tick.
    let channels_dirty = Arc::new(Mutex::new(ChannelsRefresh::idle()));
    let refresh_timer = slint::Timer::default();
    {
        let state = Arc::clone(&state);
        let ui_weak = ui.as_weak();
        let channels_dirty = Arc::clone(&channels_dirty);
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
                    if state.apply_session_event(&event) {
                        refresh_channels = true;
                        channels_dirty.lock().mark_dirty();
                    }
                }
                state.refresh_meters(&ui, refresh_channels);
                // One extra tick is scheduled when events changed the model.
                let _ = &mut refresh_channels;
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
                        }
                    }
                    hotkeys::HotkeyAction::VolumeDownMonitor => {
                        let next = (state.master_monitor_vol - hotkeys::HOTKEY_VOLUME_STEP).clamp(0.0, 1.0);
                        if state.set_master_volume("Monitor", next) {
                            ui.set_master_monitor_volume(state.master_monitor_vol);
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
    if let Some(thread) = session_thread {
        thread.stop();
    }
    engine.stop();
    Ok(())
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
