// crates/rm-config/src/error.rs
use thiserror::Error;

/// Errors raised while loading, validating or writing configuration data.
#[derive(Debug, Error)]
pub enum ConfigError {
    /// The profile file does not exist on disk.
    #[error("Profile file not found: {path}")]
    ProfileNotFound {
        /// Path of the missing profile file.
        path: String,
    },

    /// The profile file could not be parsed as TOML.
    #[error("Profile parse error in '{path}': {source}")]
    ParseError {
        /// Path of the offending profile file.
        path: String,
        /// Underlying TOML deserialization error.
        #[source]
        source: toml::de::Error,
    },

    /// The profile file could not be written.
    #[error("Profile write error in '{path}': {source}")]
    WriteError {
        /// Path that could not be written.
        path: String,
        /// Underlying I/O error.
        #[source]
        source: std::io::Error,
    },

    /// The `LOCALAPPDATA` environment variable is missing.
    #[error("LOCALAPPDATA environment variable is not set")]
    LocalAppDataNotSet,

    /// The profile declares a `format_version` newer than this build supports.
    #[error("Profile format version {actual} is not supported (max supported: {max})")]
    UnsupportedVersion {
        /// Version found in the profile file.
        actual: u32,
        /// Highest version this build can load.
        max: u32,
    },

    /// A required directory could not be created.
    #[error("Profile directory creation failed for '{path}': {source}")]
    DirectoryCreate {
        /// Directory that could not be created.
        path: String,
        /// Underlying I/O error.
        #[source]
        source: std::io::Error,
    },

    /// A profile name is empty or contains characters that are invalid in a
    /// file name (`/`, `\`, `:`, `*`, `?`, `"`, `<`, `>`, `|`).
    #[error("Invalid profile name: {name}")]
    InvalidProfileName {
        /// The rejected name.
        name: String,
    },

    /// A directory could not be read while pruning backups.
    #[error("Backup directory read failed for '{path}': {source}")]
    BackupRead {
        /// Directory that could not be read.
        path: String,
        /// Underlying I/O error.
        #[source]
        source: std::io::Error,
    },

    /// A backup file could not be removed while pruning.
    #[error("Backup removal failed for '{path}': {source}")]
    BackupRemove {
        /// File that could not be removed.
        path: String,
        /// Underlying I/O error.
        #[source]
        source: std::io::Error,
    },
}
