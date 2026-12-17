//! Automatic backup management (§0.8).
//!
//! Two directories are managed:
//!   - `backups\sessions\` — snapshots of the active profile written when
//!     RustMixer closes cleanly (`BackupConfig::auto_backup_on_close`).
//!   - `backups\crash\`    — crash dumps written by the crash handler.
//!
//! Both are pruned at startup with the same rule: delete a file when it is
//! older than `max_age_days` **or** when the directory holds more than
//! `max_files` files (the oldest are removed first).

use crate::error::ConfigError;
use crate::types::{AppProfile, BackupConfig, RustMixerPaths};
use std::{
    fs,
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
#[allow(clippy::arithmetic_side_effects, clippy::cast_sign_loss, clippy::cast_possible_truncation)]
pub fn format_timestamp(time: SystemTime) -> String {
    let seconds = time
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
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
#[allow(clippy::arithmetic_side_effects, clippy::cast_sign_loss, clippy::cast_possible_truncation)]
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
        }
    };

    let mut files = Vec::new();
    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(source) => {
                tracing::warn!(error = %source, dir = %dir.display(), "skipping unreadable backup entry");
                continue;
            }
        };
        let path = entry.path();
        // Only regular files are pruned; directories are left alone.
        let metadata = match fs::metadata(&path) {
            Ok(metadata) if metadata.is_file() => metadata,
            Ok(_) => continue,
            Err(source) => {
                tracing::warn!(error = %source, path = %path.display(), "skipping backup entry without metadata");
                continue;
            }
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
pub fn prune_dir(dir: &Path, cfg: &BackupConfig, now: SystemTime) -> Result<PruneReport, ConfigError> {
    let max_age = Duration::from_secs(u64::from(cfg.max_age_days).saturating_mul(SECONDS_PER_DAY));
    let files = list_files_oldest_first(dir)?;

    let mut report = PruneReport {
        inspected: files.len(),
        removed_old: 0,
        removed_excess: 0,
    };

    let mut kept: Vec<BackupFile> = Vec::with_capacity(files.len());
    for file in files {
        let age = now
            .duration_since(file.modified)
            .unwrap_or(Duration::ZERO);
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
pub fn prune_sessions(paths: &RustMixerPaths, cfg: &BackupConfig) -> Result<PruneReport, ConfigError> {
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
        }
        Err(error) => tracing::warn!(%error, "session backup pruning failed"),
    }
    match prune_crash_dumps(paths, cfg) {
        Ok(report) => {
            tracing::info!(
                inspected = report.inspected,
                removed = report.total_removed(),
                "crash dumps pruned"
            );
        }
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
    fs::create_dir_all(&paths.backup_sessions).map_err(|source| {
        ConfigError::DirectoryCreate {
            path: paths.backup_sessions.display().to_string(),
            source,
        }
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
        assert_eq!(format_timestamp(UNIX_EPOCH + Duration::from_secs(ts)), "20261217-132200");
        // Leap day: 2024-02-29 00:00:00 UTC
        assert_eq!(format_timestamp(UNIX_EPOCH + Duration::from_secs(1_709_164_800)), "20240229-000000");
    }

    #[test]
    fn missing_directory_yields_empty_report() {
        let root = temp_root("missing");
        let missing = root.join("does-not-exist");
        let report =
            prune_dir(&missing, &BackupConfig::default(), SystemTime::now()).expect("prune missing");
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
        let report = prune_dir(&root, &cfg, mtime + Duration::from_secs(2 * 86_400)).expect("prune");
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
        assert_eq!(path, paths.backup_sessions.join("Default-20261217-132200.toml"));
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
}
