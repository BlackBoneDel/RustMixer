//! RustMixer profile and configuration persistence.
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
    clippy::pedantic,
    clippy::nursery,
)]
#![allow(clippy::module_name_repetitions)]

pub mod backup;
pub mod error;
pub mod profile;
pub mod types;

pub use backup::{
    backup_profile_on_close, prune_crash_dumps, prune_dir, prune_on_startup, prune_sessions,
    write_crash_dump, PruneReport,
};
pub use error::ConfigError;
pub use profile::{
    delete_profile, list_profiles, load_or_default, load_profile, parse_profile, profile_path,
    save_profile, save_profile_as, serialize_profile, validate_profile_name,
    CURRENT_FORMAT_VERSION,
};
pub use types::{
    AppProfile, BackupConfig, BusKind, ChannelProfile, HotkeyMap, RustMixerPaths, SessionGuid,
    UiTheme, UiViewMode,
};
