use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::config::{FrostConfig, MountConfig, expand_tilde, home_dir};
use crate::disk::{
    DiskStats, dir_size_bytes, file_md5_hex, is_path_open_by_process, query_disk_stats,
};
use crate::error::{FrostError, Result};
use crate::git::GitGuard;
use crate::ledger::{FrozenEntry, HistoryEvent, Ledger};
use crate::rclone::{RcloneBackend, VfsStats};
use crate::scanner::{ScanReport, blacklist_reason, scan_rules};
use crate::units::{parse_bytes, parse_duration};

/// Runtime health snapshot of one configured mount.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MountStatus {
    pub name: String,
    pub remote: String,
    pub mount_point: PathBuf,
    pub mounted: bool,
    pub rc_healthy: bool,
    pub vfs_stats: Option<VfsStats>,
    pub cache_dir_bytes: u64,
    pub cache_max_bytes: u64,
}

/// Overall system status returned by `frost status`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StatusReport {
    pub disk: DiskStats,
    pub disk_pressure: String,
    pub mounts: Vec<MountStatus>,
    pub frozen_entries: usize,
    pub frozen_total_bytes: u64,
    pub active_pins: usize,
    pub uploaded_today_bytes: u64,
    pub daily_upload_cap_bytes: u64,
}

/// Outcome of freezing one file.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FreezeOutcome {
    pub local_path: PathBuf,
    pub mount_name: String,
    pub remote_path: String,
    pub mount_target_path: PathBuf,
    pub size_bytes: u64,
    pub md5: Option<String>,
    pub dry_run: bool,
}

/// Outcome of thawing one frozen file back to local disk.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ThawOutcome {
    pub local_path: PathBuf,
    pub size_bytes: u64,
    pub pinned_until: Option<DateTime<Utc>>,
    pub deleted_remote: bool,
    pub dry_run: bool,
}

/// Aggregate result of a `frost sweep` run.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SweepReport {
    pub dry_run: bool,
    pub scanned_candidates: usize,
    pub frozen: Vec<FreezeOutcome>,
    pub failed: Vec<SweepFailure>,
    pub reclaimed_bytes: u64,
    pub stopped_reason: Option<String>,
}

/// Per-item error captured during sweep without aborting remaining safe candidates.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SweepFailure {
    pub path: PathBuf,
    pub error: String,
}

/// Per-entry health check from `frost verify`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VerifyIssue {
    pub local_path: PathBuf,
    pub kind: String,
    pub detail: String,
}

/// Overall result of `frost verify`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VerifyReport {
    pub total_checked: usize,
    pub healthy: usize,
    pub issues: Vec<VerifyIssue>,
}

/// Core orchestrator owning config, state dir, and rclone backend.
#[derive(Debug)]
pub struct FrostEngine<R: RcloneBackend> {
    pub config: FrostConfig,
    pub state_dir: PathBuf,
    pub rclone: R,
}

impl<R: RcloneBackend> FrostEngine<R> {
    /// Construct a new engine from validated configuration and backend.
    pub fn new(config: FrostConfig, rclone: R) -> Result<Self> {
        let state_dir = config.resolved_state_dir()?;
        Ok(Self {
            config,
            state_dir,
            rclone,
        })
    }

    /// Collect comprehensive system, mount, quota, and ledger status.
    pub fn status(&self) -> Result<StatusReport> {
        let now = Utc::now();
        let mut ledger = Ledger::load(&self.state_dir)?;
        ledger.prune_expired_pins(now);

        let disk = query_disk_stats(Path::new("/System/Volumes/Data"))?;
        let warn = parse_bytes(&self.config.limits.min_free_disk_warn)?;
        let urgent = parse_bytes(&self.config.limits.min_free_disk_urgent)?;
        let disk_pressure = if disk.available_bytes < urgent {
            "urgent"
        } else if disk.available_bytes < warn {
            "warn"
        } else {
            "ok"
        }
        .to_string();

        let mut mounts = Vec::new();
        for (name, m) in &self.config.mounts {
            let mp = expand_tilde(&m.mount_point)?;
            let cache_dir = self.config.resolved_mount_cache_dir(name, m)?;
            let mounted = self.rclone.is_mounted(&mp);
            let rc_healthy = self.rclone.rc_noop(&m.rc_addr);
            let vfs_stats = if rc_healthy {
                self.rclone.rc_vfs_stats(&m.rc_addr).ok()
            } else {
                None
            };
            mounts.push(MountStatus {
                name: name.clone(),
                remote: m.remote.clone(),
                mount_point: mp,
                mounted,
                rc_healthy,
                vfs_stats,
                cache_dir_bytes: dir_size_bytes(&cache_dir),
                cache_max_bytes: parse_bytes(&m.vfs_cache_max_size)?,
            });
        }

        Ok(StatusReport {
            disk,
            disk_pressure,
            mounts,
            frozen_entries: ledger.entries.len(),
            frozen_total_bytes: ledger.total_frozen_bytes(),
            active_pins: ledger.pins.len(),
            uploaded_today_bytes: ledger.uploaded_today(now),
            daily_upload_cap_bytes: parse_bytes(&self.config.limits.daily_upload_cap)?,
        })
    }

    /// Scan rules in read-only mode.
    pub fn scan(
        &self,
        rule_filter: Option<&[String]>,
        auto_only: bool,
        check_open_files: bool,
    ) -> Result<ScanReport> {
        let ledger = Ledger::load(&self.state_dir)?;
        scan_rules(
            &self.config,
            &ledger,
            rule_filter,
            auto_only,
            check_open_files,
            Utc::now(),
        )
    }

    /// Map a local absolute path to a clean, human-browseable relative path on remote.
    pub fn map_remote_rel_path(local_path: &Path) -> Result<String> {
        let abs = if local_path.is_absolute() {
            local_path.to_path_buf()
        } else {
            std::env::current_dir()
                .map_err(|source| FrostError::Io {
                    path: local_path.to_path_buf(),
                    source,
                })?
                .join(local_path)
        };
        if let Ok(home) = home_dir()
            && let Ok(rel) = abs.strip_prefix(&home)
        {
            return Ok(rel.to_string_lossy().replace('\\', "/"));
        }
        let stripped = abs.to_string_lossy();
        let trimmed = stripped.trim_start_matches('/');
        Ok(format!("_abs/{trimmed}"))
    }

    /// Join a remote root (e.g. `gdrive:MacColdStore`) with a relative path.
    pub fn join_remote(remote_root: &str, rel: &str) -> String {
        let root = remote_root.trim_end_matches('/');
        let rel = rel.trim_start_matches('/');
        if root.ends_with(':') {
            format!("{root}{rel}")
        } else {
            format!("{root}/{rel}")
        }
    }

    /// Crash-safe 5-step atomic freeze of a single regular file.
    #[allow(clippy::too_many_arguments)]
    pub fn freeze_file(
        &self,
        local_path: &Path,
        mount_name: Option<&str>,
        respect_git: bool,
        force_unpin: bool,
        rule_name: Option<&str>,
        dry_run: bool,
    ) -> Result<FreezeOutcome> {
        let now = Utc::now();
        let resolved_mount_name = match mount_name {
            Some(n) => n.to_string(),
            None => self.config.default_mount_name()?,
        };
        let mount_cfg = self
            .config
            .mounts
            .get(&resolved_mount_name)
            .ok_or_else(|| FrostError::Config(format!("unknown mount '{resolved_mount_name}'")))?;
        let mount_point = expand_tilde(&mount_cfg.mount_point)?;

        // Step 1: Validate local file & safety barriers.
        let meta = std::fs::symlink_metadata(local_path)
            .map_err(|_| FrostError::PathNotFound(local_path.to_path_buf()))?;
        if meta.file_type().is_symlink() {
            return Err(FrostError::AlreadyFrozen(local_path.to_path_buf()));
        }
        if !meta.is_file() {
            return Err(FrostError::ProtectedPath {
                path: local_path.to_path_buf(),
                reason:
                    "freeze_file only operates on regular files (pass directory via rule or walk)"
                        .to_string(),
            });
        }
        let abs_local = local_path.canonicalize().map_err(|source| FrostError::Io {
            path: local_path.to_path_buf(),
            source,
        })?;
        if abs_local.starts_with(&mount_point) {
            return Err(FrostError::ProtectedPath {
                path: abs_local,
                reason: "path is already inside mount point".to_string(),
            });
        }
        if let Some(reason) = blacklist_reason(&abs_local) {
            return Err(FrostError::ProtectedPath {
                path: abs_local,
                reason,
            });
        }
        if respect_git {
            let mut guard = GitGuard::new();
            if let Some(reason) = guard.protection_reason(&abs_local) {
                return Err(FrostError::ProtectedPath {
                    path: abs_local,
                    reason,
                });
            }
        }
        if is_path_open_by_process(&abs_local) {
            return Err(FrostError::ProtectedPath {
                path: abs_local,
                reason: "file is currently open by an active process".to_string(),
            });
        }

        let mut ledger = Ledger::load(&self.state_dir)?;
        ledger.prune_expired_pins(now);
        if !force_unpin && let Some(pin) = ledger.active_pin_for(&abs_local, now) {
            return Err(FrostError::PinnedPath {
                path: abs_local,
                until: pin.expires_at.to_rfc3339(),
            });
        }

        let size_bytes = meta.len();
        let cap = parse_bytes(&self.config.limits.daily_upload_cap)?;
        let used = ledger.uploaded_today(now);
        if used.saturating_add(size_bytes) > cap {
            return Err(FrostError::DailyCapExceeded { used, cap });
        }

        let rel = Self::map_remote_rel_path(&abs_local)?;
        let remote_path = Self::join_remote(&mount_cfg.remote, &rel);
        let mount_target_path = mount_point.join(&rel);

        if dry_run {
            return Ok(FreezeOutcome {
                local_path: abs_local,
                mount_name: resolved_mount_name,
                remote_path,
                mount_target_path,
                size_bytes,
                md5: None,
                dry_run: true,
            });
        }

        // Ensure target mount is actually online before committing to replace local files.
        if !self.rclone.is_mounted(&mount_point) {
            return Err(FrostError::MountUnavailable {
                mount: resolved_mount_name,
                mount_point,
            });
        }

        let local_md5 = file_md5_hex(&abs_local)?;

        // Step 2: Check if an identical verified copy already exists on remote (idempotent resume);
        // otherwise upload via direct high-speed `rclone copyto`.
        let mut uploaded_now = false;
        let already_verified = !mount_cfg.encrypted
            && matches!(
                self.rclone.stat_remote(&remote_path)?,
                Some(ref st)
                    if st.size == size_bytes
                        && st.md5.as_deref() == Some(local_md5.as_str())
            );

        if !already_verified {
            self.rclone.copy_to(&abs_local, &remote_path)?;
            uploaded_now = true;

            // Step 3: Strict remote verification (size + MD5 for unencrypted remotes).
            let remote_stat = self.rclone.stat_remote(&remote_path)?.ok_or_else(|| {
                FrostError::VerificationFailed {
                    remote: remote_path.clone(),
                    reason: "object not found on remote after upload".to_string(),
                }
            })?;
            if remote_stat.size != size_bytes {
                return Err(FrostError::VerificationFailed {
                    remote: remote_path.clone(),
                    reason: format!(
                        "size mismatch: local={size_bytes} remote={}",
                        remote_stat.size
                    ),
                });
            }
            if !mount_cfg.encrypted
                && let Some(remote_md5) = &remote_stat.md5
                && remote_md5 != &local_md5
            {
                return Err(FrostError::VerificationFailed {
                    remote: remote_path.clone(),
                    reason: format!("md5 mismatch: local={local_md5} remote={remote_md5}"),
                });
            }
        }

        // Step 4: Refresh VFS ancestor chain and confirm mount visibility before swapping.
        let parent_rel = Path::new(&rel)
            .parent()
            .map(|p| p.to_string_lossy().replace('\\', "/"));
        self.refresh_mount_ancestors(&mount_cfg.rc_addr, parent_rel.as_deref());
        self.wait_for_mount_visibility(
            &mount_cfg.rc_addr,
            parent_rel.as_deref(),
            &mount_target_path,
            size_bytes,
        )?;

        // Step 5: Single-syscall atomic symlink swap (`rename(tmp_symlink, local_file)`).
        let parent_dir = abs_local.parent().ok_or_else(|| {
            FrostError::Config(format!(
                "cannot resolve parent dir of {}",
                abs_local.display()
            ))
        })?;
        let tmp_link = parent_dir.join(format!(".frost-link-{}.tmp", uuid::Uuid::new_v4()));
        symlink(&mount_target_path, &tmp_link).map_err(|source| FrostError::Io {
            path: tmp_link.clone(),
            source,
        })?;

        if let Err(source) = std::fs::rename(&tmp_link, &abs_local) {
            let _ = std::fs::remove_file(&tmp_link);
            return Err(FrostError::Io {
                path: abs_local,
                source,
            });
        }

        // Persist ledger & history.
        if uploaded_now {
            ledger.record_upload(now, size_bytes);
        }
        ledger.entries.insert(
            abs_local.clone(),
            FrozenEntry {
                local_path: abs_local.clone(),
                mount_name: resolved_mount_name.clone(),
                remote_rel_path: rel,
                mount_target_path: mount_target_path.clone(),
                size_bytes,
                md5: Some(local_md5.clone()),
                frozen_at: now,
                rule_name: rule_name.map(ToString::to_string),
            },
        );
        ledger.save(&self.state_dir)?;
        let _ = Ledger::append_history(
            &self.state_dir,
            &HistoryEvent {
                timestamp: now,
                action: "freeze".to_string(),
                path: abs_local.clone(),
                mount_name: Some(resolved_mount_name.clone()),
                size_bytes: Some(size_bytes),
                detail: format!("frozen to {remote_path} (md5={local_md5})"),
            },
        );

        Ok(FreezeOutcome {
            local_path: abs_local,
            mount_name: resolved_mount_name,
            remote_path,
            mount_target_path,
            size_bytes,
            md5: Some(local_md5),
            dry_run: false,
        })
    }

    /// Atomically restore a frozen symlink back to a real local file and optionally pin it.
    pub fn thaw_file(
        &self,
        local_path: &Path,
        pin_duration: Option<Duration>,
        delete_remote: bool,
        dry_run: bool,
    ) -> Result<ThawOutcome> {
        let now = Utc::now();
        let meta = std::fs::symlink_metadata(local_path)
            .map_err(|_| FrostError::PathNotFound(local_path.to_path_buf()))?;
        if !meta.file_type().is_symlink() {
            return Err(FrostError::NotFrozen(local_path.to_path_buf()));
        }

        let abs_local = normalize_symlink_path(local_path)?;
        let mut ledger = Ledger::load(&self.state_dir)?;

        let thaw_source = if let Some(entry) = ledger.entries.get(&abs_local) {
            let m = self.config.mounts.get(&entry.mount_name).ok_or_else(|| {
                FrostError::Config(format!("mount '{}' missing from config", entry.mount_name))
            })?;
            ThawSource {
                mount_name: entry.mount_name.clone(),
                mount_cfg: m.clone(),
                remote_rel: entry.remote_rel_path.clone(),
                expected_md5: entry.md5.clone(),
                expected_size: Some(entry.size_bytes),
            }
        } else {
            // Fallback: infer mount from symlink target even if ledger was lost.
            let link_target = std::fs::read_link(&abs_local).map_err(|source| FrostError::Io {
                path: abs_local.clone(),
                source,
            })?;
            self.infer_mount_from_target(&link_target)?
        };
        let ThawSource {
            mount_name,
            mount_cfg,
            remote_rel,
            expected_md5,
            expected_size,
        } = thaw_source;

        let remote_path = Self::join_remote(&mount_cfg.remote, &remote_rel);
        let effective_pin = match pin_duration {
            Some(d) => Some(d),
            None => Some(parse_duration(&self.config.limits.default_thaw_pin)?),
        };

        if dry_run {
            let size = expected_size.unwrap_or(0);
            return Ok(ThawOutcome {
                local_path: abs_local,
                size_bytes: size,
                pinned_until: effective_pin
                    .and_then(|d| chrono::Duration::from_std(d).ok())
                    .map(|d| now + d),
                deleted_remote: delete_remote,
                dry_run: true,
            });
        }

        let parent_dir = abs_local.parent().ok_or_else(|| {
            FrostError::Config(format!(
                "cannot resolve parent dir of {}",
                abs_local.display()
            ))
        })?;
        let tmp_file = parent_dir.join(format!(".frost-thaw-{}.tmp", uuid::Uuid::new_v4()));

        // Direct high-speed download via rclone copyto.
        if let Err(e) = self.rclone.copy_from(&remote_path, &tmp_file) {
            let _ = std::fs::remove_file(&tmp_file);
            return Err(e);
        }

        let restored_meta = std::fs::metadata(&tmp_file).map_err(|source| FrostError::Io {
            path: tmp_file.clone(),
            source,
        })?;
        let restored_size = restored_meta.len();
        if let Some(exp) = expected_size
            && restored_size != exp
        {
            let _ = std::fs::remove_file(&tmp_file);
            return Err(FrostError::VerificationFailed {
                remote: remote_path,
                reason: format!("thaw size mismatch: expected={exp} got={restored_size}"),
            });
        }
        if let Some(exp_md5) = &expected_md5 {
            let actual_md5 = file_md5_hex(&tmp_file)?;
            if &actual_md5 != exp_md5 {
                let _ = std::fs::remove_file(&tmp_file);
                return Err(FrostError::VerificationFailed {
                    remote: remote_path,
                    reason: format!("thaw md5 mismatch: expected={exp_md5} got={actual_md5}"),
                });
            }
        }

        // Atomic swap: replace symlink with restored local file.
        if let Err(source) = std::fs::rename(&tmp_file, &abs_local) {
            let _ = std::fs::remove_file(&tmp_file);
            return Err(FrostError::Io {
                path: abs_local,
                source,
            });
        }

        let mut remote_deleted = false;
        if delete_remote {
            self.rclone.delete_remote_file(&remote_path)?;
            remote_deleted = true;
        }

        ledger.entries.remove(&abs_local);
        let pinned_until = effective_pin.map(|d| {
            ledger
                .add_pin(abs_local.clone(), d, "thawed".to_string(), now)
                .expires_at
        });
        ledger.save(&self.state_dir)?;
        let _ = Ledger::append_history(
            &self.state_dir,
            &HistoryEvent {
                timestamp: now,
                action: "thaw".to_string(),
                path: abs_local.clone(),
                mount_name: Some(mount_name),
                size_bytes: Some(restored_size),
                detail: format!("thawed from {remote_path} (delete_remote={remote_deleted})"),
            },
        );

        Ok(ThawOutcome {
            local_path: abs_local,
            size_bytes: restored_size,
            pinned_until,
            deleted_remote: remote_deleted,
            dry_run: false,
        })
    }

    /// Execute one policy sweep across auto-enabled rules (respecting daily cap and optional max_bytes).
    pub fn sweep(
        &self,
        apply: bool,
        rule_filter: Option<&[String]>,
        max_bytes: Option<u64>,
    ) -> Result<SweepReport> {
        let scan = self.scan(rule_filter, true, false)?;
        let mut frozen = Vec::new();
        let mut failed = Vec::new();
        let mut reclaimed_bytes = 0u64;
        let mut stopped_reason = None;

        for cand in &scan.candidates {
            if let Some(limit) = max_bytes
                && reclaimed_bytes.saturating_add(cand.size_bytes) > limit
                && !frozen.is_empty()
            {
                stopped_reason = Some(format!("reached --max-bytes limit ({limit} bytes)"));
                break;
            }

            match self.freeze_file(
                &cand.path,
                Some(&cand.target_mount),
                true,
                false,
                Some(&cand.rule_name),
                !apply,
            ) {
                Ok(outcome) => {
                    reclaimed_bytes = reclaimed_bytes.saturating_add(outcome.size_bytes);
                    frozen.push(outcome);
                }
                Err(FrostError::DailyCapExceeded { used, cap }) => {
                    stopped_reason = Some(format!("daily upload cap reached ({used}/{cap})"));
                    break;
                }
                Err(e) => {
                    failed.push(SweepFailure {
                        path: cand.path.clone(),
                        error: e.to_string(),
                    });
                }
            }
        }

        Ok(SweepReport {
            dry_run: !apply,
            scanned_candidates: scan.candidates.len(),
            frozen,
            failed,
            reclaimed_bytes,
            stopped_reason,
        })
    }

    /// Verify integrity of all frozen entries in the ledger.
    pub fn verify(&self, check_remote: bool) -> Result<VerifyReport> {
        let ledger = Ledger::load(&self.state_dir)?;
        let mut issues = Vec::new();
        let mut healthy = 0usize;

        for entry in ledger.entries.values() {
            let mut entry_ok = true;
            match std::fs::symlink_metadata(&entry.local_path) {
                Err(_) => {
                    entry_ok = false;
                    issues.push(VerifyIssue {
                        local_path: entry.local_path.clone(),
                        kind: "missing_local_symlink".to_string(),
                        detail: "local symlink no longer exists".to_string(),
                    });
                }
                Ok(meta) if !meta.file_type().is_symlink() => {
                    entry_ok = false;
                    issues.push(VerifyIssue {
                        local_path: entry.local_path.clone(),
                        kind: "not_a_symlink".to_string(),
                        detail: "local path is no longer a symlink (may have been overwritten)"
                            .to_string(),
                    });
                }
                Ok(_) => {
                    if let Ok(target) = std::fs::read_link(&entry.local_path)
                        && target != entry.mount_target_path
                    {
                        entry_ok = false;
                        issues.push(VerifyIssue {
                            local_path: entry.local_path.clone(),
                            kind: "symlink_target_mismatch".to_string(),
                            detail: format!(
                                "points to {}, expected {}",
                                target.display(),
                                entry.mount_target_path.display()
                            ),
                        });
                    }
                    if !entry.mount_target_path.exists() {
                        entry_ok = false;
                        issues.push(VerifyIssue {
                            local_path: entry.local_path.clone(),
                            kind: "dangling_mount_target".to_string(),
                            detail: format!(
                                "mount target {} is not readable (is mount active?)",
                                entry.mount_target_path.display()
                            ),
                        });
                    }
                }
            }

            if check_remote && let Some(mount_cfg) = self.config.mounts.get(&entry.mount_name) {
                let remote_path = Self::join_remote(&mount_cfg.remote, &entry.remote_rel_path);
                match self.rclone.stat_remote(&remote_path) {
                    Ok(Some(st)) if st.size == entry.size_bytes => {}
                    Ok(Some(st)) => {
                        entry_ok = false;
                        issues.push(VerifyIssue {
                            local_path: entry.local_path.clone(),
                            kind: "remote_size_mismatch".to_string(),
                            detail: format!(
                                "remote size {} != ledger size {}",
                                st.size, entry.size_bytes
                            ),
                        });
                    }
                    Ok(None) => {
                        entry_ok = false;
                        issues.push(VerifyIssue {
                            local_path: entry.local_path.clone(),
                            kind: "missing_remote_object".to_string(),
                            detail: format!("remote object {remote_path} not found"),
                        });
                    }
                    Err(e) => {
                        entry_ok = false;
                        issues.push(VerifyIssue {
                            local_path: entry.local_path.clone(),
                            kind: "remote_check_error".to_string(),
                            detail: e.to_string(),
                        });
                    }
                }
            }

            if entry_ok {
                healthy += 1;
            }
        }

        Ok(VerifyReport {
            total_checked: ledger.entries.len(),
            healthy,
            issues,
        })
    }

    fn refresh_mount_ancestors(&self, rc_addr: &str, dir: Option<&str>) {
        // Walk upward from the deepest directory to the root until a refresh succeeds so newly
        // created multi-level directories on Google Drive become immediately visible in VFS.
        let mut cur = dir.map(PathBuf::from);
        while let Some(path) = cur {
            let s = path.to_string_lossy().replace('\\', "/");
            if s.is_empty() {
                break;
            }
            if self.rclone.rc_vfs_refresh(rc_addr, Some(&s)).is_ok() {
                return;
            }
            cur = path.parent().map(Path::to_path_buf);
        }
        let _ = self.rclone.rc_vfs_refresh(rc_addr, None);
    }

    fn wait_for_mount_visibility(
        &self,
        rc_addr: &str,
        parent_rel: Option<&str>,
        mount_target: &Path,
        expected_size: u64,
    ) -> Result<()> {
        let timeout = Duration::from_secs(self.config.limits.mount_visibility_timeout_secs.max(45));
        let deadline = Instant::now() + timeout;
        let mut last_refresh = Instant::now();
        // Force macOS NFS client to re-read parent directory entries before first lookup,
        // preventing negative dentry caching on newly created remote files/directories.
        if let Some(parent) = mount_target.parent() {
            let _ = std::fs::read_dir(parent);
        }
        loop {
            if let Ok(meta) = std::fs::metadata(mount_target)
                && meta.is_file()
                && meta.len() == expected_size
            {
                return Ok(());
            }
            if Instant::now() >= deadline {
                return Err(FrostError::MountVisibilityTimeout(
                    mount_target.to_path_buf(),
                ));
            }
            if last_refresh.elapsed() >= Duration::from_secs(4) {
                self.refresh_mount_ancestors(rc_addr, parent_rel);
                if let Some(parent) = mount_target.parent() {
                    let _ = std::fs::read_dir(parent);
                }
                last_refresh = Instant::now();
            }
            std::thread::sleep(Duration::from_millis(250));
        }
    }

    fn infer_mount_from_target(&self, link_target: &Path) -> Result<ThawSource> {
        for (name, m) in &self.config.mounts {
            let mp = expand_tilde(&m.mount_point)?;
            if let Ok(rel) = link_target.strip_prefix(&mp) {
                return Ok(ThawSource {
                    mount_name: name.clone(),
                    mount_cfg: m.clone(),
                    remote_rel: rel.to_string_lossy().replace('\\', "/"),
                    expected_md5: None,
                    expected_size: None,
                });
            }
        }
        Err(FrostError::NotFrozen(link_target.to_path_buf()))
    }
}

struct ThawSource {
    mount_name: String,
    mount_cfg: MountConfig,
    remote_rel: String,
    expected_md5: Option<String>,
    expected_size: Option<u64>,
}

/// Canonicalize a symlink's parent directory without dereferencing the symlink itself.
pub fn normalize_symlink_path(path: &Path) -> Result<PathBuf> {
    let parent = path
        .parent()
        .ok_or_else(|| FrostError::Config(format!("path {} has no parent", path.display())))?;
    let file_name = path
        .file_name()
        .ok_or_else(|| FrostError::Config(format!("path {} has no file name", path.display())))?;
    let canon_parent = parent.canonicalize().map_err(|source| FrostError::Io {
        path: parent.to_path_buf(),
        source,
    })?;
    Ok(canon_parent.join(file_name))
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::sync::{Arc, Mutex};

    use super::*;
    use crate::config::{FreezeMode, LimitsConfig, RuleConfig};
    use crate::rclone::RemoteStat;

    #[derive(Debug, Clone)]
    struct MockRclone {
        mount_root: PathBuf,
        remote_prefix: String,
        mounted: bool,
        fail_upload: bool,
        corrupt_remote_md5: bool,
        uploads: Arc<Mutex<Vec<String>>>,
    }

    impl MockRclone {
        fn remote_to_local(&self, remote_path: &str) -> PathBuf {
            let rel = remote_path
                .strip_prefix(&self.remote_prefix)
                .unwrap_or(remote_path)
                .trim_start_matches('/');
            self.mount_root.join(rel)
        }
    }

    impl RcloneBackend for MockRclone {
        fn version(&self) -> Result<String> {
            Ok("rclone v1.76.1-mock".to_string())
        }

        fn list_remotes(&self) -> Result<Vec<String>> {
            Ok(vec!["gdrive:".to_string()])
        }

        fn copy_to(&self, local_src: &Path, remote_dst: &str) -> Result<()> {
            if self.fail_upload {
                return Err(FrostError::RcloneFailed {
                    command: "copyto".to_string(),
                    stderr: "simulated network failure".to_string(),
                });
            }
            let dst = self.remote_to_local(remote_dst);
            if let Some(p) = dst.parent() {
                std::fs::create_dir_all(p).map_err(|source| FrostError::Io {
                    path: p.to_path_buf(),
                    source,
                })?;
            }
            std::fs::copy(local_src, &dst)
                .map_err(|source| FrostError::Io { path: dst, source })?;
            if let Ok(mut guard) = self.uploads.lock() {
                guard.push(remote_dst.to_string());
            }
            Ok(())
        }

        fn copy_from(&self, remote_src: &str, local_dst: &Path) -> Result<()> {
            let src = self.remote_to_local(remote_src);
            std::fs::copy(&src, local_dst).map_err(|source| FrostError::Io {
                path: local_dst.to_path_buf(),
                source,
            })?;
            Ok(())
        }

        fn stat_remote(&self, remote_path: &str) -> Result<Option<RemoteStat>> {
            let p = self.remote_to_local(remote_path);
            if !p.exists() {
                return Ok(None);
            }
            let meta = std::fs::metadata(&p).map_err(|source| FrostError::Io {
                path: p.clone(),
                source,
            })?;
            let md5 = if self.corrupt_remote_md5 {
                Some("00000000000000000000000000000000".to_string())
            } else {
                Some(file_md5_hex(&p)?)
            };
            Ok(Some(RemoteStat {
                size: meta.len(),
                md5,
                sha1: None,
                is_dir: meta.is_dir(),
            }))
        }

        fn delete_remote_file(&self, remote_path: &str) -> Result<()> {
            let p = self.remote_to_local(remote_path);
            if p.exists() {
                std::fs::remove_file(&p).map_err(|source| FrostError::Io { path: p, source })?;
            }
            Ok(())
        }

        fn rc_noop(&self, _rc_addr: &str) -> bool {
            self.mounted
        }

        fn rc_vfs_refresh(&self, _rc_addr: &str, _dir: Option<&str>) -> Result<()> {
            Ok(())
        }

        fn rc_vfs_stats(&self, _rc_addr: &str) -> Result<VfsStats> {
            Ok(VfsStats::default())
        }

        fn is_mounted(&self, _mount_point: &Path) -> bool {
            self.mounted
        }
    }

    fn build_test_engine(
        tmp: &tempfile::TempDir,
        fail_upload: bool,
        corrupt_md5: bool,
    ) -> (FrostEngine<MockRclone>, PathBuf, PathBuf) {
        let state_dir = tmp.path().join("state");
        let mount_dir = tmp.path().join("mount");
        let work_dir = tmp.path().join("work");
        let _ = std::fs::create_dir_all(&mount_dir);
        let _ = std::fs::create_dir_all(&work_dir);

        let mut mounts = BTreeMap::new();
        mounts.insert(
            "gdrive".to_string(),
            MountConfig {
                remote: "gdrive:MacColdStore".to_string(),
                mount_point: mount_dir.to_string_lossy().into_owned(),
                cache_dir: Some(tmp.path().join("cache").to_string_lossy().into_owned()),
                vfs_cache_max_size: "1GiB".to_string(),
                vfs_cache_max_age: "24h".to_string(),
                rc_addr: "127.0.0.1:5599".to_string(),
                encrypted: false,
            },
        );
        let cfg = FrostConfig {
            state_dir: state_dir.to_string_lossy().into_owned(),
            mounts,
            limits: LimitsConfig {
                daily_upload_cap: "1GiB".to_string(),
                min_free_disk_warn: "1GiB".to_string(),
                min_free_disk_urgent: "512MiB".to_string(),
                default_thaw_pin: "7d".to_string(),
                mount_visibility_timeout_secs: 2,
            },
            rules: vec![RuleConfig {
                name: "test-videos".to_string(),
                roots: vec![work_dir.to_string_lossy().into_owned()],
                target: "gdrive".to_string(),
                mode: FreezeMode::SymlinkFiles,
                min_size: "1B".to_string(),
                min_age: "0s".to_string(),
                respect_git: true,
                exclude: vec!["publish/**".to_string()],
                auto: true,
            }],
            sweep_interval_secs: 3600,
        };
        let mock = MockRclone {
            mount_root: mount_dir.clone(),
            remote_prefix: "gdrive:MacColdStore".to_string(),
            mounted: true,
            fail_upload,
            corrupt_remote_md5: corrupt_md5,
            uploads: Arc::new(Mutex::new(Vec::new())),
        };
        let engine = FrostEngine::new(cfg, mock).ok();
        assert!(engine.is_some());
        (
            engine.unwrap_or_else(|| unreachable!()),
            work_dir,
            mount_dir,
        )
    }

    #[test]
    fn freeze_verify_and_thaw_roundtrip_is_atomic_and_pins_file() {
        let tmp = tempfile::tempdir().ok();
        assert!(tmp.is_some());
        let Some(tmp) = tmp else { return };
        let (engine, work_dir, _) = build_test_engine(&tmp, false, false);

        let file_path = work_dir.join("episode.mp4");
        let payload = b"0123456789abcdef-video-content";
        let _ = std::fs::write(&file_path, payload);

        let frozen = engine.freeze_file(&file_path, None, true, false, Some("test"), false);
        assert!(frozen.is_ok());
        assert!(
            std::fs::symlink_metadata(&file_path)
                .map(|m| m.file_type().is_symlink())
                .unwrap_or(false)
        );
        assert_eq!(
            std::fs::read(&file_path).ok().as_deref(),
            Some(&payload[..])
        );

        let verify = engine.verify(true);
        assert!(verify.is_ok());
        if let Ok(v) = verify {
            assert_eq!(v.total_checked, 1);
            assert_eq!(v.healthy, 1);
            assert!(v.issues.is_empty());
        }

        let thawed = engine.thaw_file(&file_path, None, false, false);
        assert!(thawed.is_ok());
        assert!(
            std::fs::symlink_metadata(&file_path)
                .map(|m| m.file_type().is_file())
                .unwrap_or(false)
        );
        assert_eq!(
            std::fs::read(&file_path).ok().as_deref(),
            Some(&payload[..])
        );

        // Re-freezing immediately must be blocked by the automatic thaw pin.
        let blocked = engine.freeze_file(&file_path, None, true, false, None, false);
        assert!(matches!(blocked, Err(FrostError::PinnedPath { .. })));
    }

    #[test]
    fn failed_upload_or_md5_mismatch_leaves_local_file_untouched() {
        let tmp = tempfile::tempdir().ok();
        assert!(tmp.is_some());
        let Some(tmp) = tmp else { return };

        let (engine_fail, work_dir, _) = build_test_engine(&tmp, true, false);
        let file_path = work_dir.join("important.mp4");
        let _ = std::fs::write(&file_path, b"precious bytes");

        let res = engine_fail.freeze_file(&file_path, None, true, false, None, false);
        assert!(res.is_err());
        assert!(
            std::fs::symlink_metadata(&file_path)
                .map(|m| m.file_type().is_file())
                .unwrap_or(false)
        );

        let (engine_corrupt, work_dir2, _) = build_test_engine(&tmp, false, true);
        let file_path2 = work_dir2.join("important2.mp4");
        let _ = std::fs::write(&file_path2, b"more precious bytes");
        let res2 = engine_corrupt.freeze_file(&file_path2, None, true, false, None, false);
        assert!(matches!(res2, Err(FrostError::VerificationFailed { .. })));
        assert!(
            std::fs::symlink_metadata(&file_path2)
                .map(|m| m.file_type().is_file())
                .unwrap_or(false)
        );
    }

    #[test]
    fn sweep_respects_git_excludes_and_max_bytes() {
        let tmp = tempfile::tempdir().ok();
        assert!(tmp.is_some());
        let Some(tmp) = tmp else { return };
        let (engine, work_dir, _) = build_test_engine(&tmp, false, false);

        // Initialize git repo inside work_dir and track publish/meta.copy.json.
        let init_ok = std::process::Command::new("git")
            .args(["init", "-q"])
            .current_dir(&work_dir)
            .status()
            .ok();
        assert!(init_ok.is_some_and(|s| s.success()));

        let publish_dir = work_dir.join("publish");
        let _ = std::fs::create_dir_all(&publish_dir);
        let tracked = publish_dir.join("meta.copy.json");
        let _ = std::fs::write(&tracked, vec![b'a'; 128]);
        let _ = std::process::Command::new("git")
            .args(["add", "publish/meta.copy.json"])
            .current_dir(&work_dir)
            .status();

        let big1 = work_dir.join("big1.mp4");
        let big2 = work_dir.join("big2.mp4");
        let _ = std::fs::write(&big1, vec![b'1'; 2048]);
        let _ = std::fs::write(&big2, vec![b'2'; 1024]);

        // Max bytes allows only the largest file (2048 bytes).
        let report = engine.sweep(true, None, Some(2500));
        assert!(report.is_ok());
        if let Ok(r) = report {
            assert_eq!(r.frozen.len(), 1);
            assert_eq!(
                r.frozen[0].local_path,
                normalize_symlink_path(&big1).unwrap_or_else(|_| big1.clone())
            );
            assert!(r.stopped_reason.is_some());
        }
        // Git-tracked file must remain a normal file, never frozen.
        assert!(
            std::fs::symlink_metadata(&tracked)
                .map(|m| m.file_type().is_file())
                .unwrap_or(false)
        );
        // Second file stays untouched because of max_bytes.
        assert!(
            std::fs::symlink_metadata(&big2)
                .map(|m| m.file_type().is_file())
                .unwrap_or(false)
        );
    }

    #[test]
    fn verify_detects_overwritten_symlink() {
        let tmp = tempfile::tempdir().ok();
        assert!(tmp.is_some());
        let Some(tmp) = tmp else { return };
        let (engine, work_dir, _) = build_test_engine(&tmp, false, false);

        let file_path = work_dir.join("clip.mp4");
        let _ = std::fs::write(&file_path, b"video payload");
        assert!(
            engine
                .freeze_file(&file_path, None, true, false, None, false)
                .is_ok()
        );

        // Simulate user overwriting the symlink with a regular file.
        let _ = std::fs::remove_file(&file_path);
        let _ = std::fs::write(&file_path, b"new local file");

        let report = engine.verify(false);
        assert!(report.is_ok());
        if let Ok(v) = report {
            assert_eq!(v.total_checked, 1);
            assert_eq!(v.healthy, 0);
            assert_eq!(v.issues.len(), 1);
            assert_eq!(v.issues[0].kind, "not_a_symlink");
        }
    }

    #[test]
    fn freeze_skips_reupload_when_remote_already_has_matching_md5() {
        let tmp = tempfile::tempdir().ok();
        assert!(tmp.is_some());
        let Some(tmp) = tmp else { return };
        let (engine, work_dir, _) = build_test_engine(&tmp, false, false);

        let file_path = work_dir.join("resumed.mp4");
        let payload = b"already uploaded earlier";
        let _ = std::fs::write(&file_path, payload);

        // Pre-seed matching object on mock remote before freezing.
        let abs = file_path
            .canonicalize()
            .unwrap_or_else(|_| file_path.clone());
        let rel = FrostEngine::<MockRclone>::map_remote_rel_path(&abs).unwrap_or_default();
        let remote_dst = FrostEngine::<MockRclone>::join_remote("gdrive:MacColdStore", &rel);
        let remote_local = engine.rclone.remote_to_local(&remote_dst);
        if let Some(p) = remote_local.parent() {
            let _ = std::fs::create_dir_all(p);
        }
        let _ = std::fs::write(&remote_local, payload);

        let res = engine.freeze_file(&file_path, None, true, false, None, false);
        assert!(res.is_ok());
        let upload_count = engine.rclone.uploads.lock().map(|u| u.len()).unwrap_or(99);
        assert_eq!(upload_count, 0, "matching remote copy should skip copy_to");
    }

    #[test]
    fn scan_deduplicates_overlapping_roots() {
        let tmp = tempfile::tempdir().ok();
        assert!(tmp.is_some());
        let Some(tmp) = tmp else { return };
        let (mut engine, work_dir, _) = build_test_engine(&tmp, false, false);

        let sub = work_dir.join("nested");
        let _ = std::fs::create_dir_all(&sub);
        let file = sub.join("dup.mp4");
        let _ = std::fs::write(&file, b"hello duplicate root");

        engine.config.rules[0]
            .roots
            .push(sub.to_string_lossy().into_owned());
        let scan = engine.scan(None, true, false);
        assert!(scan.is_ok());
        if let Ok(s) = scan {
            assert_eq!(s.candidates.len(), 1);
        }
    }
}
