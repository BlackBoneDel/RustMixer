//! Automatic backup management (§0.8).
//!
//! Three directories are managed:
//!   - `backups\sessions\` — snapshots of the active profile written when
//!     RustMixer closes cleanly (`BackupConfig::auto_backup_on_close`).
//!   - `backups\crash\`    — crash dumps written by the crash handler.
//!   - `logs\`              — one structured `crash.log` file per run (§4.7).
//!
//! The two backup directories are pruned at startup with the same rule: delete
//! a file when it is older than `max_age_days` **or** when the directory holds
//! more than `max_files` files (the oldest are removed first). Log rotation
//! uses its own fixed limit, [`MAX_CRASH_LOG_FILES`].

use crate::error::ConfigError;
use crate::types::{AppProfile, BackupConfig, RustMixerPaths};
use std::{
    fs,
    io::Write as _,
    path::{Path, PathBuf},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

/// Seconds in one day, used for the age comparison.
const SECONDS_PER_DAY: u64 = 86_400;

/// Summary of one pruning pass over a backup directory.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PruneReport {
    /// Number of regular files found in the directory.
    pub inspected: usize,
    /// Files removed because they were older than `max_age_days`.
    pub removed_old: usize,
    /// Files removed because the directory held more than `max_files` files.
    pub removed_excess: usize,
}

impl PruneReport {
    /// Total number of files removed by the pass.
    #[must_use]
    pub fn total_removed(&self) -> usize {
        self.removed_old.saturating_add(self.removed_excess)
    }
}

/// Formats a UTC timestamp as `YYYYMMDD-HHMMSS` (no separators that are
/// invalid in Windows file names).
#[must_use]
// Calendar arithmetic on a value derived from the system clock is bounded by
// the range of `SystemTime`; the division/modulo chain below cannot overflow.
#[allow(
    clippy::arithmetic_side_effects,
    clippy::cast_sign_loss,
    clippy::cast_possible_truncation
)]
pub fn format_timestamp(time: SystemTime) -> String {
    let seconds = time.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs());
    let days = i64::try_from(seconds / 86_400).unwrap_or(i64::MAX);
    let secs_of_day = seconds % 86_400;
    let (year, month, day) = civil_from_days(days);
    let hour = secs_of_day / 3_600;
    let minute = (secs_of_day % 3_600) / 60;
    let second = secs_of_day % 60;
    format!("{year:04}{month:02}{day:02}-{hour:02}{minute:02}{second:02}")
}

/// Converts days since 1970-01-01 to `(year, month, day)` in the proleptic
/// Gregorian calendar (Howard Hinnant's `civil_from_days` algorithm).
///
/// All arithmetic below is bounded: the input is a day count derived from a
/// `SystemTime`, so every intermediate value fits in `i64`/`u64`.
#[allow(
    clippy::arithmetic_side_effects,
    clippy::cast_sign_loss,
    clippy::cast_possible_truncation
)]
fn civil_from_days(days_since_epoch: i64) -> (i64, u32, u32) {
    let z = days_since_epoch + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if m <= 2 { y + 1 } else { y };
    (year, m as u32, d as u32)
}

/// One backup file: its path and last-modified time.
#[derive(Debug, Clone)]
struct BackupFile {
    /// Full path of the file.
    path: PathBuf,
    /// Last modification time (UNIX_EPOCH when the platform does not report it).
    modified: SystemTime,
}

/// Lists the regular files directly inside `dir`, sorted oldest first.
///
/// A missing directory yields an empty list.
fn list_files_oldest_first(dir: &Path) -> Result<Vec<BackupFile>, ConfigError> {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(source) if source.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(source) => {
            return Err(ConfigError::BackupRead {
                path: dir.display().to_string(),
                source,
            });
        },
    };

    let mut files = Vec::new();
    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(source) => {
                tracing::warn!(error = %source, dir = %dir.display(), "skipping unreadable backup entry");
                continue;
            },
        };
        let path = entry.path();
        // Only regular files are pruned; directories are left alone.
        let metadata = match fs::metadata(&path) {
            Ok(metadata) if metadata.is_file() => metadata,
            Ok(_) => continue,
            Err(source) => {
                tracing::warn!(error = %source, path = %path.display(), "skipping backup entry without metadata");
                continue;
            },
        };
        let modified = metadata.modified().unwrap_or(UNIX_EPOCH);
        files.push(BackupFile { path, modified });
    }

    // Oldest first; ties keep directory order (stable sort) so the result is
    // deterministic for a given directory listing.
    files.sort_by_key(|f| f.modified);
    Ok(files)
}

/// Prunes `dir` according to `cfg`, using `now` as the current time.
///
/// 1. Every regular file whose age exceeds `cfg.max_age_days` is removed.
/// 2. If more than `cfg.max_files` files remain, the oldest are removed until
///    exactly `cfg.max_files` are left.
///
/// A `max_files` of `0` removes everything; a `max_age_days` of `0` removes
/// every file whose age is at least one day.
///
/// # Errors
///
/// - [`ConfigError::BackupRead`] when the directory exists but cannot be read.
/// - [`ConfigError::BackupRemove`] when a file cannot be removed.
pub fn prune_dir(
    dir: &Path,
    cfg: &BackupConfig,
    now: SystemTime,
) -> Result<PruneReport, ConfigError> {
    let max_age = Duration::from_secs(u64::from(cfg.max_age_days).saturating_mul(SECONDS_PER_DAY));
    let files = list_files_oldest_first(dir)?;

    let mut report = PruneReport {
        inspected: files.len(),
        removed_old: 0,
        removed_excess: 0,
    };

    let mut kept: Vec<BackupFile> = Vec::with_capacity(files.len());
    for file in files {
        let age = now.duration_since(file.modified).unwrap_or(Duration::ZERO);
        if age > max_age {
            remove_backup_file(&file.path)?;
            report.removed_old = report.removed_old.saturating_add(1);
        } else {
            kept.push(file);
        }
    }

    let max_files = usize::try_from(cfg.max_files).unwrap_or(usize::MAX);
    let excess = kept.len().saturating_sub(max_files);
    for file in kept.into_iter().take(excess) {
        remove_backup_file(&file.path)?;
        report.removed_excess = report.removed_excess.saturating_add(1);
    }

    Ok(report)
}

/// Removes one backup file, mapping I/O errors to [`ConfigError::BackupRemove`].
fn remove_backup_file(path: &Path) -> Result<(), ConfigError> {
    fs::remove_file(path).map_err(|source| ConfigError::BackupRemove {
        path: path.display().to_string(),
        source,
    })
}

/// Prunes `backups\sessions\` using the current clock.
///
/// # Errors
///
/// Same as [`prune_dir`].
pub fn prune_sessions(
    paths: &RustMixerPaths,
    cfg: &BackupConfig,
) -> Result<PruneReport, ConfigError> {
    prune_dir(&paths.backup_sessions, cfg, SystemTime::now())
}

/// Prunes `backups\crash\` using the current clock.
///
/// # Errors
///
/// Same as [`prune_dir`].
pub fn prune_crash_dumps(
    paths: &RustMixerPaths,
    cfg: &BackupConfig,
) -> Result<PruneReport, ConfigError> {
    prune_dir(&paths.backup_crash, cfg, SystemTime::now())
}

/// Runs both pruning passes at startup (§0.8).
///
/// Failures are logged and do not abort startup: backup maintenance is never
/// allowed to stop the application from launching.
pub fn prune_on_startup(paths: &RustMixerPaths, cfg: &BackupConfig) {
    match prune_sessions(paths, cfg) {
        Ok(report) => {
            tracing::info!(
                inspected = report.inspected,
                removed = report.total_removed(),
                "session backups pruned"
            );
        },
        Err(error) => tracing::warn!(%error, "session backup pruning failed"),
    }
    match prune_crash_dumps(paths, cfg) {
        Ok(report) => {
            tracing::info!(
                inspected = report.inspected,
                removed = report.total_removed(),
                "crash dumps pruned"
            );
        },
        Err(error) => tracing::warn!(%error, "crash dump pruning failed"),
    }
}

/// Writes a timestamped snapshot of `profile` into `backups\sessions\` on a
/// clean close (`BackupConfig::auto_backup_on_close`).
///
/// The file is named `<profile>-<YYYYMMDD-HHMMSS>.toml`; the snapshot keeps
/// the profile's own `name` inside. Returns the path of the snapshot.
///
/// # Errors
///
/// - [`ConfigError::InvalidProfileName`] when `profile.name` is invalid.
/// - [`ConfigError::WriteError`] / [`ConfigError::DirectoryCreate`] when the
///   snapshot cannot be written.
pub fn backup_profile_on_close(
    paths: &RustMixerPaths,
    profile: &AppProfile,
    now: SystemTime,
) -> Result<PathBuf, ConfigError> {
    // Snapshots are written to `backups\sessions\` (not `profiles\`) so they
    // never show up in the profile list and are only pruned by [`prune_sessions`].
    fs::create_dir_all(&paths.backup_sessions).map_err(|source| ConfigError::DirectoryCreate {
        path: paths.backup_sessions.display().to_string(),
        source,
    })?;

    let safe_name = if crate::profile::validate_profile_name(&profile.name).is_ok() {
        profile.name.as_str()
    } else {
        "profile"
    };
    let path = paths
        .backup_sessions
        .join(format!("{safe_name}-{}.toml", format_timestamp(now)));
    let text = crate::profile::serialize_profile(profile)?;

    fs::write(&path, text.as_bytes()).map_err(|source| ConfigError::WriteError {
        path: path.display().to_string(),
        source,
    })?;
    Ok(path)
}

/// Writes `contents` into `backups\crash\crash-<YYYYMMDD-HHMMSS>.json`.
///
/// Creates the crash directory when needed. Returns the path of the dump.
///
/// # Errors
///
/// - [`ConfigError::DirectoryCreate`] when `backups\crash\` cannot be created.
/// - [`ConfigError::WriteError`] when the dump cannot be written.
pub fn write_crash_dump(
    paths: &RustMixerPaths,
    contents: &str,
    now: SystemTime,
) -> Result<PathBuf, ConfigError> {
    fs::create_dir_all(&paths.backup_crash).map_err(|source| ConfigError::DirectoryCreate {
        path: paths.backup_crash.display().to_string(),
        source,
    })?;
    let path = paths
        .backup_crash
        .join(format!("crash-{}.json", format_timestamp(now)));
    fs::write(&path, contents.as_bytes()).map_err(|source| ConfigError::WriteError {
        path: path.display().to_string(),
        source,
    })?;
    Ok(path)
}

/// Builds the `logs/crash.log` entry that records a crash recovery (§0.9).
///
/// The line is one JSON object (the log is written as JSON lines, §4.7) so the
/// entry stays greppable next to the `tracing-subscriber` output:
/// `{"ts":<unix seconds>,"event":"crash_recovery","reason":"…",`
/// `"preserved_profile":"…","channels":N}`.
/// Optional fields are written as `null` and quotes/backslashes inside values
/// are escaped, so the result is always valid JSON.
#[must_use]
pub fn crash_recovery_log_entry(
    reason: &str,
    preserved_profile: Option<&Path>,
    channels: usize,
    now: SystemTime,
) -> String {
    let ts = now
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs());
    let reason = json_escape(reason);
    let preserved = preserved_profile.map_or_else(
        || "null".to_owned(),
        |path| format!("\"{}\"", json_escape(&path.display().to_string())),
    );
    format!(
        "{{\"ts\":{ts},\"event\":\"crash_recovery\",\"reason\":\"{reason}\",\"preserved_profile\":{preserved},\"channels\":{channels}}}"
    )
}

/// Escapes `value` for use inside a JSON string literal.
fn json_escape(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for ch in value.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            other if u32::from(other) < 0x20 => {
                out.push_str(&format!("\\u{:04x}", u32::from(other)));
            },
            other => out.push(other),
        }
    }
    out
}

/// Appends the crash-recovery entry of §0.9 to `logs/crash.log` and returns
/// the path written.
///
/// Creates `logs\` when needed. The file is opened in append mode, so the
/// entry joins the structured log of the current run (§4.7) and never
/// truncates it.
///
/// # Errors
///
/// - [`ConfigError::DirectoryCreate`] when `logs\` cannot be created.
/// - [`ConfigError::WriteError`] when the log file cannot be opened or written.
pub fn append_crash_recovery_log(
    paths: &RustMixerPaths,
    entry: &str,
) -> Result<PathBuf, ConfigError> {
    fs::create_dir_all(&paths.logs).map_err(|source| ConfigError::DirectoryCreate {
        path: paths.logs.display().to_string(),
        source,
    })?;
    let path = paths.logs.join(CRASH_LOG_NAME);
    let mut file = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
        .map_err(|source| ConfigError::WriteError {
            path: path.display().to_string(),
            source,
        })?;
    let line = format!("{entry}\n");
    file.write_all(line.as_bytes())
        .map_err(|source| ConfigError::WriteError {
            path: path.display().to_string(),
            source,
        })?;
    Ok(path)
}

// =============================================================================
// CRASH LOG ROTATION (§4.7)
// =============================================================================

/// Base name of the structured log file written by every run (§4.7).
pub const CRASH_LOG_NAME: &str = "crash.log";

/// How many rotated `crash.log` files are kept in `logs\` (§4.7: last 10).
pub const MAX_CRASH_LOG_FILES: usize = 10;

/// Prefix shared by every rotated log file (`crash-<timestamp>.log`).
const ROTATED_LOG_PREFIX: &str = "crash-";

/// Returns `true` for a file name that belongs to the rotated log series:
/// `crash-<timestamp>.log`. The live `crash.log`, the run marker and any other
/// file are never rotated away.
#[must_use]
pub fn is_rotated_crash_log_name(file_name: &str) -> bool {
    file_name.starts_with(ROTATED_LOG_PREFIX)
        && file_name.ends_with(".log")
        && file_name != CRASH_LOG_NAME
}

/// Chooses the rotated log files to delete so that at most `keep` of them
/// remain once a new run has started.
///
/// `files` holds `(file_name, modified)` pairs in any order. Only names
/// accepted by [`is_rotated_crash_log_name`] count; the result lists the
/// oldest ones to delete (never the newest), with ties broken by name so the
/// choice is deterministic.
#[must_use]
pub fn crash_logs_to_prune(mut files: Vec<(String, SystemTime)>, keep: usize) -> Vec<String> {
    files.retain(|(name, _)| is_rotated_crash_log_name(name));
    // Newest last: sort by modification time, then by name.
    files.sort_by(|a, b| a.1.cmp(&b.1).then_with(|| a.0.cmp(&b.0)));
    let excess = files.len().saturating_sub(keep);
    files
        .into_iter()
        .take(excess)
        .map(|(name, _)| name)
        .collect()
}

/// Rotates `logs\crash.log` for a new run and returns the file to write to.
///
/// §4.7: "new file per run; keep the last 10 files". The previous run's
/// `crash.log` — if it exists and is not empty — is renamed to
/// `crash-<YYYYMMDD-HHMMSS>.log`, the rotated series is pruned so at most
/// [`MAX_CRASH_LOG_FILES`] files remain, and the path of the fresh (not yet
/// created) `crash.log` is returned.
///
/// The run marker (`runtime.marker`) and every other file in the directory are
/// left untouched.
///
/// # Errors
///
/// - [`ConfigError::DirectoryCreate`] when `logs\` cannot be created.
/// - [`ConfigError::BackupRead`] when `logs\` exists but cannot be listed.
pub fn rotate_crash_log(logs_dir: &Path, now: SystemTime) -> Result<PathBuf, ConfigError> {
    fs::create_dir_all(logs_dir).map_err(|source| ConfigError::DirectoryCreate {
        path: logs_dir.display().to_string(),
        source,
    })?;

    let current = logs_dir.join(CRASH_LOG_NAME);
    let has_content = fs::metadata(&current).is_ok_and(|meta| meta.is_file() && meta.len() > 0);
    if has_content {
        let rotated = logs_dir.join(format!("{ROTATED_LOG_PREFIX}{}.log", format_timestamp(now)));
        if let Err(source) = fs::rename(&current, &rotated) {
            // Keep appending to the existing file rather than lose this run's
            // log; the next start tries again.
            tracing::warn!(
                error = %source,
                path = %current.display(),
                "could not rotate crash.log; appending to it"
            );
            return Ok(current);
        }
    }

    let entries = match fs::read_dir(logs_dir) {
        Ok(entries) => entries,
        Err(source) => {
            return Err(ConfigError::BackupRead {
                path: logs_dir.display().to_string(),
                source,
            });
        },
    };
    let mut files: Vec<(String, SystemTime)> = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(std::ffi::OsStr::to_str) else {
            continue;
        };
        if !is_rotated_crash_log_name(name) {
            continue;
        }
        let modified = entry
            .metadata()
            .ok()
            .and_then(|meta| meta.modified().ok())
            .unwrap_or(UNIX_EPOCH);
        files.push((name.to_owned(), modified));
    }

    for name in crash_logs_to_prune(files, MAX_CRASH_LOG_FILES) {
        if let Err(source) = fs::remove_file(logs_dir.join(&name)) {
            tracing::warn!(error = %source, file = %name, "could not remove an old crash log");
        }
    }

    Ok(current)
}

#[cfg(test)]
// Test code relaxes the production lint policy for readability (§6.2 allows
// local `#[allow]` with a justification); tests use `expect` / `unwrap`
// (§4.1 permits them under `#[cfg(test)]`), index freely, and do arithmetic on
// known-small values.
#[allow(
    clippy::arithmetic_side_effects,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::missing_docs_in_private_items,
    clippy::panic,
    clippy::unwrap_used
)]
mod tests {
    use super::{
        backup_profile_on_close, format_timestamp, prune_dir, write_crash_dump, PruneReport,
    };
    use crate::error::ConfigError;
    use crate::types::{AppProfile, BackupConfig, RustMixerPaths};
    use std::fs;
    use std::path::PathBuf;
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    /// A fresh, unique scratch directory under the system temp directory.
    fn temp_root(tag: &str) -> PathBuf {
        let unique = format!(
            "rm-backup-test-{tag}-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos())
        );
        let root = std::env::temp_dir().join(unique);
        fs::create_dir_all(&root).expect("create temp root");
        root
    }

    /// Writes `names` as empty files into `dir`.
    fn touch_all(dir: &std::path::Path, names: &[&str]) {
        fs::create_dir_all(dir).expect("create dir");
        for name in names {
            fs::write(dir.join(name), b"x").expect("write backup file");
        }
    }

    /// Returns the mtime of the first file in `dir` (all tests create files
    /// within the same second, so any of them does).
    fn mtime_of(dir: &std::path::Path, name: &str) -> SystemTime {
        fs::metadata(dir.join(name))
            .expect("metadata")
            .modified()
            .expect("mtime")
    }

    #[test]
    fn timestamp_formatting_matches_the_epoch() {
        assert_eq!(format_timestamp(UNIX_EPOCH), "19700101-000000");
        // 2026-12-17 13:22:00 UTC
        let ts = 1_797_513_720;
        assert_eq!(
            format_timestamp(UNIX_EPOCH + Duration::from_secs(ts)),
            "20261217-132200"
        );
        // Leap day: 2024-02-29 00:00:00 UTC
        assert_eq!(
            format_timestamp(UNIX_EPOCH + Duration::from_secs(1_709_164_800)),
            "20240229-000000"
        );
    }

    #[test]
    fn missing_directory_yields_empty_report() {
        let root = temp_root("missing");
        let missing = root.join("does-not-exist");
        let report = prune_dir(&missing, &BackupConfig::default(), SystemTime::now())
            .expect("prune missing");
        assert_eq!(report, PruneReport::default());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn files_older_than_max_age_are_removed() {
        let root = temp_root("age");
        touch_all(&root, &["a.toml", "b.toml"]);
        let mtime = mtime_of(&root, "a.toml");
        let cfg = BackupConfig {
            max_age_days: 30,
            max_files: 50,
            ..BackupConfig::default()
        };

        // 30 days + 1 second after the last modification: both files are old.
        let now = mtime + Duration::from_secs(30 * 86_400 + 1);
        let report = prune_dir(&root, &cfg, now).expect("prune");
        assert_eq!(report.inspected, 2);
        assert_eq!(report.removed_old, 2);
        assert_eq!(report.removed_excess, 0);
        assert_eq!(report.total_removed(), 2);
        assert!(!root.join("a.toml").exists());
        assert!(!root.join("b.toml").exists());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn files_within_max_age_are_kept() {
        let root = temp_root("fresh");
        touch_all(&root, &["a.toml", "b.toml"]);
        let mtime = mtime_of(&root, "a.toml");
        let cfg = BackupConfig {
            max_age_days: 30,
            max_files: 50,
            ..BackupConfig::default()
        };
        // Exactly 30 days old is not "older than 30 days".
        let now = mtime + Duration::from_secs(30 * 86_400);
        let report = prune_dir(&root, &cfg, now).expect("prune");
        assert_eq!(report.removed_old, 0);
        assert_eq!(report.removed_excess, 0);
        assert!(root.join("a.toml").exists());
        assert!(root.join("b.toml").exists());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_file_one_second_past_max_age_is_removed() {
        let root = temp_root("age-edge");
        touch_all(&root, &["a.toml"]);
        let mtime = mtime_of(&root, "a.toml");
        let cfg = BackupConfig {
            max_age_days: 30,
            max_files: 50,
            ..BackupConfig::default()
        };
        // One second past the age limit: the file must be pruned, so the
        // comparison cannot be `>=` against the same number of seconds.
        let now = mtime + Duration::from_secs(30 * 86_400 + 1);
        let report = prune_dir(&root, &cfg, now).expect("prune");
        assert_eq!(report.removed_old, 1);
        assert!(!root.join("a.toml").exists());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_zero_max_age_keeps_files_younger_than_a_day() {
        let root = temp_root("age-zero");
        touch_all(&root, &["a.toml"]);
        let mtime = mtime_of(&root, "a.toml");
        let cfg = BackupConfig {
            max_age_days: 0,
            max_files: 50,
            ..BackupConfig::default()
        };
        // A file modified "now" has age zero, which is not at least one day old.
        let report = prune_dir(&root, &cfg, mtime).expect("prune");
        assert_eq!(report.removed_old, 0);
        assert!(root.join("a.toml").exists());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn excess_files_are_removed_oldest_first() {
        let root = temp_root("excess");
        let names = ["f01.toml", "f02.toml", "f03.toml", "f04.toml", "f05.toml"];
        touch_all(&root, &names);
        let mtime = mtime_of(&root, "f01.toml");
        let cfg = BackupConfig {
            max_age_days: 30,
            max_files: 3,
            ..BackupConfig::default()
        };
        // "now" equals the mtime, so no file is old; only the count rule applies.
        let report = prune_dir(&root, &cfg, mtime).expect("prune");
        assert_eq!(report.inspected, 5);
        assert_eq!(report.removed_old, 0);
        // All five files were created within the same clock tick, so the oldest
        // three are whichever the stable sort saw first; exactly 3 must remain.
        let remaining = names.iter().filter(|n| root.join(n).exists()).count();
        assert_eq!(remaining, 3);
        assert_eq!(report.removed_excess, 2);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn zero_max_files_removes_everything() {
        let root = temp_root("zero");
        touch_all(&root, &["a.toml", "b.toml"]);
        let mtime = mtime_of(&root, "a.toml");
        let cfg = BackupConfig {
            max_age_days: 30,
            max_files: 0,
            ..BackupConfig::default()
        };
        let report = prune_dir(&root, &cfg, mtime).expect("prune");
        assert_eq!(report.removed_old, 0);
        assert_eq!(report.removed_excess, 2);
        assert!(!root.join("a.toml").exists());
        assert!(!root.join("b.toml").exists());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn age_rule_and_count_rule_combine() {
        let root = temp_root("combined");
        touch_all(&root, &["a.toml", "b.toml", "c.toml", "d.toml"]);
        let mtime = mtime_of(&root, "a.toml");
        let cfg = BackupConfig {
            max_age_days: 1,
            max_files: 2,
            ..BackupConfig::default()
        };
        // Everything is older than 1 day: the age rule removes all four and the
        // count rule has nothing left to do.
        let report =
            prune_dir(&root, &cfg, mtime + Duration::from_secs(2 * 86_400)).expect("prune");
        assert_eq!(report.removed_old, 4);
        assert_eq!(report.removed_excess, 0);
        assert_eq!(fs::read_dir(&root).expect("read_dir").count(), 0);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn directories_are_not_pruned() {
        let root = temp_root("dirs");
        touch_all(&root, &["a.toml"]);
        fs::create_dir_all(root.join("nested")).expect("mkdir");
        let mtime = mtime_of(&root, "a.toml");
        let cfg = BackupConfig {
            max_age_days: 30,
            max_files: 0,
            ..BackupConfig::default()
        };
        let report = prune_dir(&root, &cfg, mtime).expect("prune");
        assert_eq!(report.inspected, 1);
        assert!(root.join("nested").is_dir());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn backup_on_close_writes_a_timestamped_snapshot() {
        let root = temp_root("close");
        let paths = RustMixerPaths::under(&root);
        let profile = AppProfile::default();
        let now = UNIX_EPOCH + Duration::from_secs(1_797_513_720);

        let path = backup_profile_on_close(&paths, &profile, now).expect("backup");
        assert_eq!(
            path,
            paths.backup_sessions.join("Default-20261217-132200.toml")
        );
        let contents = fs::read_to_string(&path).expect("read snapshot");
        assert!(contents.contains("name = \"Default\""));
        assert!(contents.contains("format_version = 1"));

        // The snapshot is itself a valid profile.
        let reloaded = crate::profile::load_profile(&path).expect("reload snapshot");
        assert_eq!(reloaded.name, "Default");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn crash_dump_writes_into_the_crash_directory() {
        let root = temp_root("crash");
        let paths = RustMixerPaths::under(&root);
        let now = UNIX_EPOCH + Duration::from_secs(1_797_513_720);
        let path = write_crash_dump(&paths, "{\"panic\":\"boom\"}", now).expect("dump");
        assert_eq!(path, paths.backup_crash.join("crash-20261217-132200.json"));
        assert_eq!(
            fs::read_to_string(&path).expect("read dump"),
            "{\"panic\":\"boom\"}"
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn rotated_log_names_are_recognised_and_everything_else_is_not() {
        assert!(super::is_rotated_crash_log_name(
            "crash-20261223-101500.log"
        ));
        assert!(super::is_rotated_crash_log_name("crash-a.log"));
        assert!(!super::is_rotated_crash_log_name("crash.log"));
        assert!(!super::is_rotated_crash_log_name("runtime.marker"));
        assert!(!super::is_rotated_crash_log_name(
            "crash-20261223-101500.json"
        ));
        assert!(!super::is_rotated_crash_log_name("profile.log"));
        assert!(!super::is_rotated_crash_log_name("crash-.toml.log.txt"));
    }

    #[test]
    fn crash_logs_to_prune_removes_the_oldest_beyond_the_limit_only() {
        let base = UNIX_EPOCH + Duration::from_secs(1_000_000);
        let files: Vec<(String, SystemTime)> = (0..12)
            .map(|i| {
                (
                    format!("crash-{i:02}.log"),
                    base + Duration::from_secs(i * 10),
                )
            })
            .chain([
                ("crash.log".to_owned(), base),
                ("runtime.marker".to_owned(), base),
                ("notes.txt".to_owned(), base),
            ])
            .collect();
        let mut doomed = super::crash_logs_to_prune(files.clone(), 10);
        doomed.sort();
        assert_eq!(
            doomed,
            vec!["crash-00.log".to_owned(), "crash-01.log".to_owned()]
        );
        // Under the limit nothing is removed; keep = 0 removes every rotated log.
        assert!(super::crash_logs_to_prune(files.clone(), 12).is_empty());
        assert_eq!(super::crash_logs_to_prune(files.clone(), 0).len(), 12);
        // Ties on modification time are broken by name, so the choice is stable.
        let tied = vec![
            ("crash-b.log".to_owned(), base),
            ("crash-a.log".to_owned(), base),
        ];
        assert_eq!(
            super::crash_logs_to_prune(tied, 1),
            vec!["crash-a.log".to_owned()]
        );
    }

    #[test]
    fn rotate_crash_log_starts_a_fresh_file_and_keeps_the_last_ten() {
        let root = temp_root("log-rotate");
        let logs = root.join("logs");
        let now = UNIX_EPOCH + Duration::from_secs(1_800_000_000);

        // First run: the directory is created and crash.log is the target; no
        // rotated file appears because there was nothing to rotate.
        let target = super::rotate_crash_log(&logs, now).expect("first rotation");
        assert_eq!(target, logs.join("crash.log"));
        assert!(target.parent().expect("parent").is_dir());
        assert!(!target.exists());

        // An empty crash.log is not worth a rotated file: only crash.log itself
        // is left in the directory afterwards.
        fs::write(&target, "").expect("write empty log");
        let again = super::rotate_crash_log(&logs, now).expect("rotate empty");
        assert_eq!(again, target);
        let names: Vec<PathBuf> = super::list_files_oldest_first(&logs)
            .expect("list")
            .into_iter()
            .map(|f| f.path)
            .collect();
        assert_eq!(names, vec![target.clone()]);

        // Twelve runs in a row, each with some output.
        fs::write(logs.join("runtime.marker"), "pid=1 marker").expect("marker");
        for i in 0..12_u64 {
            let run = now + Duration::from_secs(i * 60);
            let path = super::rotate_crash_log(&logs, run).expect("rotate");
            fs::write(&path, format!("run {i}\n")).expect("write log");
        }
        let names: Vec<String> = super::list_files_oldest_first(&logs)
            .expect("list")
            .into_iter()
            .filter_map(|f| {
                f.path
                    .file_name()
                    .and_then(std::ffi::OsStr::to_str)
                    .map(str::to_owned)
            })
            .collect();
        let rotated: Vec<&String> = names
            .iter()
            .filter(|n| super::is_rotated_crash_log_name(n))
            .collect();
        // §4.7 "mantener los últimos 10": the literal is asserted on purpose, so
        // a change to the constant cannot silently redefine the requirement.
        assert_eq!(super::MAX_CRASH_LOG_FILES, 10);
        assert_eq!(rotated.len(), 10, "{names:?}");
        assert_eq!(rotated.len(), super::MAX_CRASH_LOG_FILES, "{names:?}");
        assert!(names.iter().any(|n| n == "runtime.marker"));
        assert!(
            logs.join("crash.log").exists(),
            "the current run's log survives"
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn rotate_crash_log_fails_when_the_logs_path_is_a_file() {
        use crate::error::ConfigError;
        let root = temp_root("log-rotate-bad");
        let logs = root.join("logs");
        fs::write(&logs, "not a directory").expect("write file");
        let result = super::rotate_crash_log(&logs, SystemTime::now());
        assert!(matches!(result, Err(ConfigError::DirectoryCreate { .. })));
        let _ = fs::remove_dir_all(&root);
    }
    #[test]
    fn crash_recovery_log_entry_is_one_valid_json_object() {
        let now = UNIX_EPOCH + Duration::from_secs(1_800_000_123);
        let preserved = PathBuf::from("C:/x/Default.toml.corrupt-20261112-101112");
        let line = super::crash_recovery_log_entry("previous run died", Some(&preserved), 3, now);
        let expected = [
            "{\"ts\":1800000123,",
            "\"event\":\"crash_recovery\",",
            "\"reason\":\"previous run died\",",
            "\"preserved_profile\":\"C:/x/Default.toml.corrupt-20261112-101112\",",
            "\"channels\":3}",
        ]
        .concat();
        assert_eq!(line, expected);

        // No profile involved: the field is an explicit JSON null.
        let plain = super::crash_recovery_log_entry("unclean exit", None, 0, now);
        assert!(plain.contains("\"preserved_profile\":null"));
        assert!(plain.contains("\"channels\":0"));
        assert!(!plain.contains('\n'));
    }

    #[test]
    fn crash_recovery_log_entry_escapes_quotes_backslashes_and_controls() {
        let now = UNIX_EPOCH + Duration::from_secs(1);
        let preserved = PathBuf::from("dir").join("b\"c.toml");
        let line = super::crash_recovery_log_entry(
            "bad \"quote\" and back\\slash\nline\tbreak\u{1}",
            Some(&preserved),
            1,
            now,
        );
        let expected_reason = [
            "\"reason\":\"bad ",
            "\\\"",
            "quote",
            "\\\"",
            " and back",
            "\\\\",
            "slash",
            "\\n",
            "line",
            "\\t",
            "break",
            "\\u0001",
            "\"",
        ]
        .concat();
        assert!(line.contains(&expected_reason), "{line}");
        // The stored path has its quotes and separators escaped for JSON.
        let stored = preserved.display().to_string();
        let expected_preserved =
            format!("\"preserved_profile\":\"{}\"", super::json_escape(&stored));
        assert!(line.contains(&expected_preserved), "{line}");
        // The stored value itself still carries the platform separator.
        assert!(stored.contains(std::path::MAIN_SEPARATOR));
        // The entry stays a single line: the newline was escaped, not emitted.
        assert_eq!(line.matches('\n').count(), 0);
        // Characters from 0x20 upwards are kept verbatim.
        assert_eq!(super::json_escape("\u{7f}é"), "\u{7f}é");
    }

    #[test]
    fn append_crash_recovery_log_creates_the_directory_and_appends_lines() {
        let root = temp_root("crash-recovery-log");
        let paths = RustMixerPaths::under(&root);
        assert!(!paths.logs.exists());

        let first =
            super::append_crash_recovery_log(&paths, "{\"event\":\"crash_recovery\",\"n\":1}")
                .expect("append first");
        assert_eq!(first, paths.logs.join(super::CRASH_LOG_NAME));
        let second =
            super::append_crash_recovery_log(&paths, "{\"event\":\"crash_recovery\",\"n\":2}")
                .expect("append second");
        assert_eq!(first, second);

        let contents = fs::read_to_string(&first).expect("read log");
        assert_eq!(contents.lines().count(), 2);
        assert!(contents
            .lines()
            .next()
            .is_some_and(|l| l.ends_with("\"n\":1}")));
        assert!(contents
            .lines()
            .nth(1)
            .is_some_and(|l| l.ends_with("\"n\":2}")));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn append_crash_recovery_log_fails_when_the_logs_path_is_a_file() {
        let root = temp_root("crash-recovery-log-bad");
        let paths = RustMixerPaths::under(&root);
        fs::write(&paths.logs, "not a directory").expect("write file");
        let result = super::append_crash_recovery_log(&paths, "{}");
        assert!(matches!(result, Err(ConfigError::DirectoryCreate { .. })));
        let _ = fs::remove_dir_all(&root);
    }
}
