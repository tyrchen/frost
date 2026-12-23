use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};

use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};

use crate::error::{FrostError, Result};

/// Ledger record for a single frozen path.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FrozenEntry {
    pub local_path: PathBuf,
    pub mount_name: String,
    pub remote_rel_path: String,
    pub mount_target_path: PathBuf,
    pub size_bytes: u64,
    pub md5: Option<String>,
    pub frozen_at: DateTime<Utc>,
    pub rule_name: Option<String>,
}

/// Active hot-pin preventing automatic sweep from re-freezing a path.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PinEntry {
    pub path: PathBuf,
    pub pinned_at: DateTime<Utc>,
    pub expires_at: DateTime<Utc>,
    pub reason: String,
}

/// Persistent ledger stored atomically at `<state_dir>/ledger.json`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Ledger {
    pub entries: BTreeMap<PathBuf, FrozenEntry>,
    pub pins: BTreeMap<PathBuf, PinEntry>,
    /// Uploaded bytes per UTC calendar day (`YYYY-MM-DD`).
    pub daily_uploads: BTreeMap<String, u64>,
}

/// Append-only audit event stored in `<state_dir>/history.jsonl`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HistoryEvent {
    pub timestamp: DateTime<Utc>,
    pub action: String,
    pub path: PathBuf,
    pub mount_name: Option<String>,
    pub size_bytes: Option<u64>,
    pub detail: String,
}

impl Ledger {
    /// Load ledger from `<state_dir>/ledger.json`, or return empty ledger if not created yet.
    pub fn load(state_dir: &Path) -> Result<Self> {
        let path = state_dir.join("ledger.json");
        if !path.exists() {
            return Ok(Self::default());
        }
        let raw = std::fs::read_to_string(&path).map_err(|source| FrostError::Io {
            path: path.clone(),
            source,
        })?;
        serde_json::from_str(&raw).map_err(|e| FrostError::Serialization(e.to_string()))
    }

    /// Persist ledger atomically via temp file + sync + rename.
    pub fn save(&self, state_dir: &Path) -> Result<()> {
        std::fs::create_dir_all(state_dir).map_err(|source| FrostError::Io {
            path: state_dir.to_path_buf(),
            source,
        })?;
        let target = state_dir.join("ledger.json");
        let tmp = state_dir.join(format!(".ledger-{}.tmp", uuid::Uuid::new_v4()));
        let bytes = serde_json::to_vec_pretty(self)
            .map_err(|e| FrostError::Serialization(e.to_string()))?;

        let mut file = std::fs::File::create(&tmp).map_err(|source| FrostError::Io {
            path: tmp.clone(),
            source,
        })?;
        file.write_all(&bytes).map_err(|source| FrostError::Io {
            path: tmp.clone(),
            source,
        })?;
        file.sync_all().map_err(|source| FrostError::Io {
            path: tmp.clone(),
            source,
        })?;
        drop(file);

        std::fs::rename(&tmp, &target).map_err(|source| FrostError::Io {
            path: target,
            source,
        })?;
        Ok(())
    }

    /// Append a single audit event line to `<state_dir>/history.jsonl`.
    pub fn append_history(state_dir: &Path, event: &HistoryEvent) -> Result<()> {
        std::fs::create_dir_all(state_dir).map_err(|source| FrostError::Io {
            path: state_dir.to_path_buf(),
            source,
        })?;
        let path = state_dir.join("history.jsonl");
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .map_err(|source| FrostError::Io {
                path: path.clone(),
                source,
            })?;
        let line =
            serde_json::to_string(event).map_err(|e| FrostError::Serialization(e.to_string()))?;
        writeln!(file, "{line}").map_err(|source| FrostError::Io { path, source })?;
        Ok(())
    }

    /// Return UTC date key for today (`YYYY-MM-DD`).
    pub fn today_utc_key(now: DateTime<Utc>) -> String {
        now.format("%Y-%m-%d").to_string()
    }

    /// Bytes uploaded so far today (UTC).
    pub fn uploaded_today(&self, now: DateTime<Utc>) -> u64 {
        let key = Self::today_utc_key(now);
        self.daily_uploads.get(&key).copied().unwrap_or(0)
    }

    /// Record uploaded bytes for today (UTC) and prune records older than 60 days.
    pub fn record_upload(&mut self, now: DateTime<Utc>, bytes: u64) {
        let key = Self::today_utc_key(now);
        let entry = self.daily_uploads.entry(key).or_insert(0);
        *entry = entry.saturating_add(bytes);

        let cutoff = (now - Duration::days(60)).format("%Y-%m-%d").to_string();
        self.daily_uploads
            .retain(|k, _| k.as_str() >= cutoff.as_str());
    }

    /// Sum total frozen bytes tracked in the ledger.
    pub fn total_frozen_bytes(&self) -> u64 {
        self.entries.values().map(|e| e.size_bytes).sum()
    }

    /// Remove expired pins and return count removed.
    pub fn prune_expired_pins(&mut self, now: DateTime<Utc>) -> usize {
        let before = self.pins.len();
        self.pins.retain(|_, p| p.expires_at > now);
        before.saturating_sub(self.pins.len())
    }

    /// Return the active pin covering `path` (exact match or any ancestor directory), if any.
    pub fn active_pin_for(&self, path: &Path, now: DateTime<Utc>) -> Option<&PinEntry> {
        self.pins
            .values()
            .find(|pin| pin.expires_at > now && (path == pin.path || path.starts_with(&pin.path)))
    }

    /// Add or extend a pin on `path`.
    pub fn add_pin(
        &mut self,
        path: PathBuf,
        duration: std::time::Duration,
        reason: String,
        now: DateTime<Utc>,
    ) -> PinEntry {
        let dur = Duration::from_std(duration).unwrap_or_else(|_| Duration::days(7));
        let entry = PinEntry {
            path: path.clone(),
            pinned_at: now,
            expires_at: now + dur,
            reason,
        };
        self.pins.insert(path, entry.clone());
        entry
    }
}

/// Exclusive OS-level advisory lock (`<state_dir>/frost.lock`) preventing concurrent write operations
/// (e.g. scheduled launchd sweep colliding with a manual sweep/freeze/thaw).
#[derive(Debug)]
pub struct ProcessLock {
    file: std::fs::File,
}

impl Drop for ProcessLock {
    fn drop(&mut self) {
        let _ = self.file.unlock();
    }
}

impl ProcessLock {
    /// Try to acquire the exclusive non-blocking process lock in `state_dir`.
    pub fn try_acquire(state_dir: &Path) -> Result<Self> {
        std::fs::create_dir_all(state_dir).map_err(|source| FrostError::Io {
            path: state_dir.to_path_buf(),
            source,
        })?;
        let lock_path = state_dir.join("frost.lock");
        let file = std::fs::OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(&lock_path)
            .map_err(|source| FrostError::Io {
                path: lock_path.clone(),
                source,
            })?;
        match file.try_lock() {
            Ok(()) => Ok(Self { file }),
            Err(std::fs::TryLockError::WouldBlock) => Err(FrostError::AlreadyLocked(lock_path)),
            Err(std::fs::TryLockError::Error(source)) => Err(FrostError::Io {
                path: lock_path,
                source,
            }),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn process_lock_prevents_concurrent_writers_and_releases_on_drop() {
        let tmp = tempfile::tempdir().ok();
        assert!(tmp.is_some());
        let Some(tmp) = tmp else { return };

        let first = ProcessLock::try_acquire(tmp.path());
        assert!(first.is_ok());

        let second = ProcessLock::try_acquire(tmp.path());
        assert!(matches!(second, Err(FrostError::AlreadyLocked(_))));

        drop(first);

        let third = ProcessLock::try_acquire(tmp.path());
        assert!(third.is_ok());
    }
}
