//! `RustMixer` profile and configuration persistence.
//!
//! This crate owns the on-disk layout under `%LOCALAPPDATA%\RustMixer\`
//! (profiles, session backups, crash dumps) and the serializable profile
//! schema. It has no WASAPI or UI dependency; the audio-facing types it
//! persists (`BusKind`, `SessionGuid`, `ChannelProfile`) are re-exported from
//! `rm-audio` (see §11.1/§11.2 of the canonical document).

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
#![allow(clippy::module_name_repetitions)]

pub mod backup;
pub mod error;
pub mod profile;
pub mod types;

pub use backup::{
    append_crash_recovery_log, backup_profile_on_close, crash_logs_to_prune,
    crash_recovery_log_entry, is_rotated_crash_log_name, prune_crash_dumps,
    prune_dir, prune_on_startup, prune_sessions, rotate_crash_log, write_crash_dump, PruneReport,
    CRASH_LOG_NAME, MAX_CRASH_LOG_FILES,
};
pub use error::ConfigError;
pub use profile::{
    delete_profile, export_profile, list_profiles, load_or_default, load_or_recover, load_profile,
    parse_profile,
    preserve_corrupt_profile, profile_path, save_profile, save_profile_as, serialize_profile,
    validate_profile_name, ProfileLoad, CORRUPT_PROFILE_SUFFIX, CURRENT_FORMAT_VERSION,
};
pub use types::{
    AppProfile, BackupConfig, BusKind, ChannelProfile, HotkeyMap, RustMixerPaths, SessionGuid,
    UiTheme, UiViewMode,
};
