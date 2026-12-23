use std::collections::HashMap;
use std::path::Path;
use std::process::Command;

use serde::{Deserialize, Serialize};

use crate::config::MountConfig;
use crate::error::{FrostError, Result};

/// Metadata returned by `rclone lsjson --hash --stat`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RemoteStat {
    pub size: u64,
    pub md5: Option<String>,
    pub sha1: Option<String>,
    pub is_dir: bool,
}

/// Runtime VFS cache stats returned by `rclone rc vfs/stats`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct VfsStats {
    pub bytes_used: u64,
    pub files: u64,
    pub in_use: u64,
}

/// Abstraction over `rclone` operations so core state machines can be thoroughly tested with mocks.
pub trait RcloneBackend {
    fn version(&self) -> Result<String>;
    fn list_remotes(&self) -> Result<Vec<String>>;
    fn copy_to(&self, local_src: &Path, remote_dst: &str) -> Result<()>;
    fn copy_from(&self, remote_src: &str, local_dst: &Path) -> Result<()>;
    fn stat_remote(&self, remote_path: &str) -> Result<Option<RemoteStat>>;
    fn delete_remote_file(&self, remote_path: &str) -> Result<()>;
    fn rc_noop(&self, rc_addr: &str) -> bool;
    fn rc_vfs_refresh(&self, rc_addr: &str, dir: Option<&str>) -> Result<()>;
    fn rc_vfs_stats(&self, rc_addr: &str) -> Result<VfsStats>;
    fn is_mounted(&self, mount_point: &Path) -> bool;
}

/// Real `rclone` implementation backed by `/opt/homebrew/bin/rclone` or `PATH`.
#[derive(Debug, Clone)]
pub struct SystemRclone {
    binary: String,
}

impl Default for SystemRclone {
    fn default() -> Self {
        Self::new()
    }
}

impl SystemRclone {
    /// Locate `rclone` binary (prefers Homebrew path on Apple Silicon).
    pub fn new() -> Self {
        let brew_path = Path::new("/opt/homebrew/bin/rclone");
        let binary = if brew_path.exists() {
            brew_path.to_string_lossy().into_owned()
        } else {
            "rclone".to_string()
        };
        Self { binary }
    }

    /// Return the resolved `rclone` binary path.
    pub fn binary(&self) -> &str {
        &self.binary
    }

    /// Build the canonical `rclone nfsmount` argument vector for a mount configuration.
    pub fn build_nfsmount_args(
        mount: &MountConfig,
        mount_point: &Path,
        cache_dir: &Path,
    ) -> Vec<String> {
        vec![
            "nfsmount".to_string(),
            mount.remote.clone(),
            mount_point.to_string_lossy().into_owned(),
            "--vfs-cache-mode".to_string(),
            "full".to_string(),
            "--vfs-cache-max-size".to_string(),
            mount.vfs_cache_max_size.clone(),
            "--vfs-cache-max-age".to_string(),
            mount.vfs_cache_max_age.clone(),
            "--cache-dir".to_string(),
            cache_dir.to_string_lossy().into_owned(),
            "--dir-cache-time".to_string(),
            "72h".to_string(),
            "--poll-interval".to_string(),
            "15s".to_string(),
            "--rc".to_string(),
            "--rc-addr".to_string(),
            mount.rc_addr.clone(),
            "--rc-no-auth".to_string(),
        ]
    }

    /// Check whether a remote in rclone config has a custom `client_id` configured (avoids shared quota 403s).
    pub fn has_custom_client_id(&self, remote_prefix: &str) -> bool {
        let Ok(out) = self.run(&["config", "dump"]) else {
            return false;
        };
        let Ok(parsed) = serde_json::from_str::<serde_json::Value>(&out) else {
            return false;
        };
        parsed
            .get(remote_prefix)
            .and_then(|v| v.get("client_id"))
            .and_then(|v| v.as_str())
            .is_some_and(|s| !s.trim().is_empty())
    }

    fn run(&self, args: &[&str]) -> Result<String> {
        let output = Command::new(&self.binary)
            .args(args)
            .output()
            .map_err(|source| FrostError::Io {
                path: Path::new(&self.binary).to_path_buf(),
                source,
            })?;
        if !output.status.success() {
            return Err(FrostError::RcloneFailed {
                command: format!("{} {}", self.binary, args.join(" ")),
                stderr: String::from_utf8_lossy(&output.stderr).trim().to_string(),
            });
        }
        Ok(String::from_utf8_lossy(&output.stdout).into_owned())
    }
}

#[derive(Debug, Deserialize)]
struct LsJsonEntry {
    #[serde(rename = "Size")]
    size: i64,
    #[serde(rename = "IsDir")]
    is_dir: bool,
    #[serde(rename = "Hashes", default)]
    hashes: HashMap<String, String>,
}

#[derive(Debug, Deserialize)]
struct RcVfsStatsResponse {
    #[serde(rename = "diskCache")]
    disk_cache: Option<RcDiskCacheStats>,
}

#[derive(Debug, Deserialize)]
struct RcDiskCacheStats {
    #[serde(rename = "bytesUsed", default)]
    bytes_used: u64,
    #[serde(default)]
    files: u64,
    #[serde(rename = "inUse", default)]
    in_use: u64,
}

impl RcloneBackend for SystemRclone {
    fn version(&self) -> Result<String> {
        let out = self.run(&["version"])?;
        Ok(out.lines().next().unwrap_or_default().trim().to_string())
    }

    fn list_remotes(&self) -> Result<Vec<String>> {
        let out = self.run(&["listremotes"])?;
        Ok(out
            .lines()
            .map(|l| l.trim().to_string())
            .filter(|l| !l.is_empty())
            .collect())
    }

    fn copy_to(&self, local_src: &Path, remote_dst: &str) -> Result<()> {
        let src = local_src.to_string_lossy();
        let _ = self.run(&[
            "copyto",
            "--drive-chunk-size",
            "128M",
            "--transfers",
            "4",
            "--retries",
            "10",
            "--low-level-retries",
            "20",
            "--retries-sleep",
            "5s",
            src.as_ref(),
            remote_dst,
        ])?;
        Ok(())
    }

    fn copy_from(&self, remote_src: &str, local_dst: &Path) -> Result<()> {
        let dst = local_dst.to_string_lossy();
        let _ = self.run(&[
            "copyto",
            "--transfers",
            "4",
            "--retries",
            "10",
            "--low-level-retries",
            "20",
            "--retries-sleep",
            "5s",
            remote_src,
            dst.as_ref(),
        ])?;
        Ok(())
    }

    fn stat_remote(&self, remote_path: &str) -> Result<Option<RemoteStat>> {
        let output = Command::new(&self.binary)
            .args(["lsjson", "--hash", "--stat", remote_path])
            .output()
            .map_err(|source| FrostError::Io {
                path: Path::new(&self.binary).to_path_buf(),
                source,
            })?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            if stderr.contains("directory not found")
                || stderr.contains("object not found")
                || stderr.contains("not found")
            {
                return Ok(None);
            }
            return Err(FrostError::RcloneFailed {
                command: format!("rclone lsjson --hash --stat {remote_path}"),
                stderr: stderr.trim().to_string(),
            });
        }
        let parsed: LsJsonEntry = serde_json::from_slice(&output.stdout)
            .map_err(|e| FrostError::Serialization(e.to_string()))?;
        Ok(Some(RemoteStat {
            size: parsed.size.max(0) as u64,
            md5: parsed.hashes.get("md5").map(|s| s.to_ascii_lowercase()),
            sha1: parsed.hashes.get("sha1").map(|s| s.to_ascii_lowercase()),
            is_dir: parsed.is_dir,
        }))
    }

    fn delete_remote_file(&self, remote_path: &str) -> Result<()> {
        let _ = self.run(&["deletefile", remote_path])?;
        Ok(())
    }

    fn rc_noop(&self, rc_addr: &str) -> bool {
        self.run(&["rc", "--rc-addr", rc_addr, "core/pid"]).is_ok()
    }

    fn rc_vfs_refresh(&self, rc_addr: &str, dir: Option<&str>) -> Result<()> {
        match dir {
            Some(d) if !d.is_empty() => {
                let arg = format!("dir={d}");
                let _ = self.run(&[
                    "rc",
                    "--rc-addr",
                    rc_addr,
                    "vfs/refresh",
                    &arg,
                    "recursive=true",
                ])?;
            }
            _ => {
                let _ = self.run(&["rc", "--rc-addr", rc_addr, "vfs/refresh"])?;
            }
        }
        Ok(())
    }

    fn rc_vfs_stats(&self, rc_addr: &str) -> Result<VfsStats> {
        let out = self.run(&["rc", "--rc-addr", rc_addr, "vfs/stats"])?;
        let parsed: RcVfsStatsResponse =
            serde_json::from_str(&out).map_err(|e| FrostError::Serialization(e.to_string()))?;
        let dc = parsed.disk_cache.unwrap_or(RcDiskCacheStats {
            bytes_used: 0,
            files: 0,
            in_use: 0,
        });
        Ok(VfsStats {
            bytes_used: dc.bytes_used,
            files: dc.files,
            in_use: dc.in_use,
        })
    }

    fn is_mounted(&self, mount_point: &Path) -> bool {
        let Ok(output) = Command::new("mount").output() else {
            return false;
        };
        if !output.status.success() {
            return false;
        }
        let target = mount_point
            .canonicalize()
            .unwrap_or_else(|_| mount_point.to_path_buf());
        let needle = format!(" on {} ", target.to_string_lossy());
        String::from_utf8_lossy(&output.stdout).contains(&needle)
    }
}
