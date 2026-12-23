use std::path::PathBuf;

use thiserror::Error;

/// Domain errors returned by `frost-core`.
#[derive(Debug, Error)]
pub enum FrostError {
    #[error("configuration error: {0}")]
    Config(String),

    #[error("invalid unit expression '{input}': {reason}")]
    InvalidUnit { input: String, reason: String },

    #[error("path not found: {0}")]
    PathNotFound(PathBuf),

    #[error("path is already frozen (symlink into mount): {0}")]
    AlreadyFrozen(PathBuf),

    #[error("path is not frozen: {0}")]
    NotFrozen(PathBuf),

    #[error("refusing to freeze protected path {path}: {reason}")]
    ProtectedPath { path: PathBuf, reason: String },

    #[error("path is pinned until {until}: {path}")]
    PinnedPath { path: PathBuf, until: String },

    #[error("daily upload cap reached ({used} / {cap} bytes); retry tomorrow or raise cap")]
    DailyCapExceeded { used: u64, cap: u64 },

    #[error("mount '{mount}' is not active at {mount_point}")]
    MountUnavailable { mount: String, mount_point: PathBuf },

    #[error("remote verification failed for {remote}: {reason}")]
    VerificationFailed { remote: String, reason: String },

    #[error("rclone command failed ({command}): {stderr}")]
    RcloneFailed { command: String, stderr: String },

    #[error("mount visibility timed out for {0}")]
    MountVisibilityTimeout(PathBuf),

    #[error("io error at {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },

    #[error("serialization error: {0}")]
    Serialization(String),

    #[error("service management failed: {0}")]
    Service(String),

    #[error("another frost write operation is already running (lock held: {0})")]
    AlreadyLocked(PathBuf),
}

pub type Result<T> = std::result::Result<T, FrostError>;
