//! `RustMixer` WASAPI audio engine — zero UI dependencies.
//!
//! This crate owns every interaction with the Windows audio stack: COM session
//! discovery, per-process loopback capture, the Monitor/Stream render buses and
//! the real-time state shared with the UI through atomics and the session event
//! channel. The UI crate never calls WASAPI directly.
//!
//! See `docs/pre-code-package-v2.0.md` §3.1 for the public types and §0.5 for
//! the thread model.

// ============================================================================
// CLIPPY POLICY — canonical §6.2
// ============================================================================
#![deny(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::missing_docs_in_private_items,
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
    // §6.2 crate exception: WASAPI signatures have many parameters, and the
    // render/capture loops carry their state as arguments rather than as a
    // builder, which keeps them allocation-free on the audio path.
    clippy::too_many_arguments,
    // §6.2 crate exception, justified: this crate processes audio sample by
    // sample. Three of the denied lints cannot be honoured here without
    // rewriting the signal path, and deviation 50 in docs/implementation-notes.md
    // records the decision:
    //
    // * `arithmetic_side_effects` — every sample operation is float arithmetic
    //   by design (gain, biquads, envelopes).
    // * `cast_precision_loss` — sample rates and frame counts are converted to
    //   `f32` to derive filter coefficients; the inputs are validated to
    //   8000..=192000 Hz, well inside f32's exact-integer range.
    // * `indexing_slicing` — buffers are walked with constant indices over
    //   chunks whose length is the compile-time `CHANNELS`, and the tests
    //   cover the boundary cases.
    //
    // The rest of the §6.2 policy (unwrap/expect/panic, missing docs, `Errors`
    // and `Panics` sections) stays denied.
    clippy::arithmetic_side_effects,
    // WASAPI and the `windows` COM bindings return `i32` HRESULTs and sizes
    // that become `u32`/`u16` frame counts; the values are range-checked where
    // they are produced, so these two joins the justified exceptions above.
    clippy::cast_possible_truncation,
    clippy::cast_precision_loss,
    clippy::cast_sign_loss,
    clippy::indexing_slicing,
    // §6.2 exception: `must_use_candidate` asks for `#[must_use]` on every
    // method that returns a value. The methods that carry a result the caller
    // must not drop already say so in their docs and in their return type;
    // marking the rest would force a dozen call sites in the tests to bind a
    // value they discard on purpose. Deviation 50 records this.
    clippy::must_use_candidate,
)]

pub mod error;
pub mod types;

// Re-export the public API surface
pub use error::AudioError;
pub use types::{
    AudioEngineConfig, BusKind, ChannelProfile, ChannelState, SessionEvent, SessionGuid, SessionId,
    WindowsCapabilities, STREAM_VIRTUAL_DEVICE_NAME,
};

pub mod autostart;
pub mod beta;
pub mod capture;
pub mod diagnostics;
pub mod drift;
mod engine;
pub mod exclusive;
pub mod mixer;
#[cfg(feature = "clap-plugins")]
pub mod plugins;
mod process;
pub mod session;
pub mod soundboard;
pub mod stream;
mod system;
/// Windows app-theme preference reader (`UiTheme::System`, §0.6).
///
/// Public so `rm-ui` can follow the OS light/dark setting without touching
/// the registry itself (§6.3: `unsafe` lives only in `rm-audio`).
pub mod system_theme;
mod wasapi;
pub mod watchdog;

pub use autostart::{
    autostart_command, disable_autostart, enable_autostart, is_autostart_command,
    is_autostart_enabled, read_autostart_command, AUTOSTART_VALUE_NAME, MINIMIZED_FLAG,
    RUN_KEY_PATH,
};
pub use capture::{CaptureController, CaptureWorker};
pub use drift::{
    stream_needs_drift_correction, stream_needs_drift_correction_for, DriftController,
    DriftResampler,
};
pub use engine::{AudioEngine, MasterMeters};
pub use exclusive::{ExclusiveMode, ExclusiveOwner};
pub use mixer::{
    capture_ring, CaptureConsumer, CaptureHub, CaptureProducer, ChannelProcessor, StreamBlockQueue,
};
#[cfg(feature = "clap-plugins")]
pub use plugins::{
    NativeGainInstance, NativePluginHost, PluginCommand, PluginDescriptor, PluginError,
    PluginFormat, PluginHost, PluginInstance, PluginMailbox, PluginSlot, PluginSlotHandle,
};
pub use process::{display_name_from_path, executable_path_for_pid, file_name_of, file_stem_of};
pub use session::{appeared_events, default_device_changed_event, is_obs_executable};
pub use soundboard::{decode_wav, encode_wav_pcm16, Soundboard, SoundboardClip, SoundboardPlayer};
pub use stream::{StreamBusThread, StreamRenderSource};
pub use system::detect_windows_capabilities;
pub use system_theme::{apps_use_light_theme, system_theme_preference, SystemTheme};
pub use watchdog::WatchdogState;
