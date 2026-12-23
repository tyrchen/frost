use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::error::{FrostError, Result};
use crate::units::{parse_bytes, parse_duration};

/// Default configuration location under `~/.config/frost/config.yaml`.
pub fn default_config_path() -> Result<PathBuf> {
    Ok(home_dir()?.join(".config/frost/config.yaml"))
}

/// Default state directory under `~/.frost`.
pub fn default_state_dir() -> Result<PathBuf> {
    Ok(home_dir()?.join(".frost"))
}

/// Return the current user's home directory.
pub fn home_dir() -> Result<PathBuf> {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .ok_or_else(|| FrostError::Config("HOME environment variable is not set".to_string()))
}

/// Expand leading `~` or `~/` to the user's home directory.
pub fn expand_tilde(path: &str) -> Result<PathBuf> {
    if path == "~" {
        return home_dir();
    }
    if let Some(rest) = path.strip_prefix("~/") {
        return Ok(home_dir()?.join(rest));
    }
    Ok(PathBuf::from(path))
}

/// Top-level `frost` configuration loaded from YAML.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FrostConfig {
    /// Directory storing `ledger.json`, `history.jsonl`, and `logs/`.
    #[serde(default = "default_state_dir_str")]
    pub state_dir: String,
    /// Named rclone mounts (e.g. `media`, `vault`).
    pub mounts: BTreeMap<String, MountConfig>,
    /// Quota, disk-pressure, and sweep safety limits.
    #[serde(default)]
    pub limits: LimitsConfig,
    /// Ordered cold-storage scanning rules.
    #[serde(default)]
    pub rules: Vec<RuleConfig>,
    /// Periodic automatic sweep interval in seconds for launchd.
    #[serde(default = "default_sweep_interval_secs")]
    pub sweep_interval_secs: u64,
}

fn default_state_dir_str() -> String {
    "~/.frost".to_string()
}

fn default_sweep_interval_secs() -> u64 {
    6 * 3600
}

/// Configuration for a single `rclone nfsmount` target.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MountConfig {
    /// Remote root specification, e.g. `gdrive:MacColdStore`.
    pub remote: String,
    /// Local mount directory, e.g. `~/GDrive`.
    pub mount_point: String,
    /// VFS cache directory override (defaults to `~/.frost/cache/<mount_name>`).
    #[serde(default)]
    pub cache_dir: Option<String>,
    /// Maximum local VFS cache size (e.g. `20GiB`).
    #[serde(default = "default_vfs_cache_max_size")]
    pub vfs_cache_max_size: String,
    /// Maximum idle age for cached chunks (e.g. `72h`).
    #[serde(default = "default_vfs_cache_max_age")]
    pub vfs_cache_max_age: String,
    /// Local loopback address for `rclone rc`, e.g. `127.0.0.1:5572`.
    pub rc_addr: String,
    /// Whether this mount is encrypted via `rclone crypt` (affects MD5 check behavior).
    #[serde(default)]
    pub encrypted: bool,
}

fn default_vfs_cache_max_size() -> String {
    "20GiB".to_string()
}

fn default_vfs_cache_max_age() -> String {
    "72h".to_string()
}

/// Safety caps and disk-pressure thresholds.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LimitsConfig {
    /// Max bytes uploaded per UTC day (leave headroom under Google Drive's 750 GiB cap).
    #[serde(default = "default_daily_upload_cap")]
    pub daily_upload_cap: String,
    /// Disk free-space warning watermark.
    #[serde(default = "default_min_free_warn")]
    pub min_free_disk_warn: String,
    /// Disk free-space urgent watermark.
    #[serde(default = "default_min_free_urgent")]
    pub min_free_disk_urgent: String,
    /// Default pin duration after `thaw`.
    #[serde(default = "default_thaw_pin_duration")]
    pub default_thaw_pin: String,
    /// Seconds to wait for newly uploaded file to appear on mount after `vfs/refresh`.
    #[serde(default = "default_mount_visibility_timeout_secs")]
    pub mount_visibility_timeout_secs: u64,
}

fn default_daily_upload_cap() -> String {
    "650GiB".to_string()
}

fn default_min_free_warn() -> String {
    "100GiB".to_string()
}

fn default_min_free_urgent() -> String {
    "50GiB".to_string()
}

fn default_thaw_pin_duration() -> String {
    "7d".to_string()
}

fn default_mount_visibility_timeout_secs() -> u64 {
    20
}

impl Default for LimitsConfig {
    fn default() -> Self {
        Self {
            daily_upload_cap: default_daily_upload_cap(),
            min_free_disk_warn: default_min_free_warn(),
            min_free_disk_urgent: default_min_free_urgent(),
            default_thaw_pin: default_thaw_pin_duration(),
            mount_visibility_timeout_secs: default_mount_visibility_timeout_secs(),
        }
    }
}

/// Granularity of freezing for a rule.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum FreezeMode {
    /// Freeze individual files matching thresholds, preserving directory layout and Git-tracked siblings.
    SymlinkFiles,
    /// Freeze whole subdirectories matching thresholds (only when no Git-tracked files reside inside).
    SymlinkDirs,
}

/// Declarative rule selecting cold-storage candidates.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RuleConfig {
    /// Unique rule name.
    pub name: String,
    /// Glob patterns or explicit directory roots to scan.
    pub roots: Vec<String>,
    /// Target mount key from `mounts`.
    pub target: String,
    /// File-level or directory-level freezing.
    #[serde(default = "default_freeze_mode")]
    pub mode: FreezeMode,
    /// Minimum size threshold (e.g. `20MiB`).
    #[serde(default = "default_min_size")]
    pub min_size: String,
    /// Minimum age since last modification (e.g. `14d`).
    #[serde(default = "default_min_age")]
    pub min_age: String,
    /// Enforce Git safety barrier (strongly recommended: true).
    #[serde(default = "default_true")]
    pub respect_git: bool,
    /// Relative glob patterns to exclude.
    #[serde(default)]
    pub exclude: Vec<String>,
    /// Whether `frost sweep` automatically freezes candidates matched by this rule.
    #[serde(default)]
    pub auto: bool,
}

fn default_freeze_mode() -> FreezeMode {
    FreezeMode::SymlinkFiles
}

fn default_min_size() -> String {
    "20MiB".to_string()
}

fn default_min_age() -> String {
    "14d".to_string()
}

fn default_true() -> bool {
    true
}

impl FrostConfig {
    /// Load and validate a YAML configuration file.
    pub fn load(path: &Path) -> Result<Self> {
        let raw = std::fs::read_to_string(path).map_err(|source| FrostError::Io {
            path: path.to_path_buf(),
            source,
        })?;
        let cfg: Self = serde_saphyr::from_str(&raw)
            .map_err(|e| FrostError::Config(format!("failed to parse {}: {e}", path.display())))?;
        cfg.validate()?;
        Ok(cfg)
    }

    /// Serialize this configuration to YAML.
    pub fn to_yaml(&self) -> Result<String> {
        serde_saphyr::to_string(self).map_err(|e| FrostError::Serialization(e.to_string()))
    }

    /// Validate all fields, units, mount points, and rule references.
    pub fn validate(&self) -> Result<()> {
        if self.mounts.is_empty() {
            return Err(FrostError::Config(
                "at least one mount must be configured".to_string(),
            ));
        }

        let _ = parse_bytes(&self.limits.daily_upload_cap)?;
        let warn = parse_bytes(&self.limits.min_free_disk_warn)?;
        let urgent = parse_bytes(&self.limits.min_free_disk_urgent)?;
        if urgent > warn {
            return Err(FrostError::Config(
                "limits.min_free_disk_urgent cannot exceed limits.min_free_disk_warn".to_string(),
            ));
        }
        let _ = parse_duration(&self.limits.default_thaw_pin)?;

        let mut mount_points: Vec<PathBuf> = Vec::new();
        let mut rc_addrs = HashSet::new();
        for (name, m) in &self.mounts {
            if name.trim().is_empty() {
                return Err(FrostError::Config("mount name cannot be empty".to_string()));
            }
            if !m.remote.contains(':') {
                return Err(FrostError::Config(format!(
                    "mount '{name}' remote '{}' must contain ':' (e.g. gdrive:MacColdStore)",
                    m.remote
                )));
            }
            let _ = parse_bytes(&m.vfs_cache_max_size)?;
            let _ = parse_duration(&m.vfs_cache_max_age)?;
            if !rc_addrs.insert(m.rc_addr.clone()) {
                return Err(FrostError::Config(format!(
                    "duplicate rc_addr '{}' across mounts",
                    m.rc_addr
                )));
            }
            let mp = expand_tilde(&m.mount_point)?;
            for prev in &mount_points {
                if mp.starts_with(prev) || prev.starts_with(&mp) {
                    return Err(FrostError::Config(format!(
                        "overlapping mount points: {} and {}",
                        mp.display(),
                        prev.display()
                    )));
                }
            }
            mount_points.push(mp);
        }

        let mut rule_names = HashSet::new();
        for rule in &self.rules {
            if !rule_names.insert(rule.name.clone()) {
                return Err(FrostError::Config(format!(
                    "duplicate rule name '{}'",
                    rule.name
                )));
            }
            if !self.mounts.contains_key(&rule.target) {
                return Err(FrostError::Config(format!(
                    "rule '{}' references unknown mount '{}'",
                    rule.name, rule.target
                )));
            }
            let _ = parse_bytes(&rule.min_size)?;
            let _ = parse_duration(&rule.min_age)?;
            if rule.roots.is_empty() {
                return Err(FrostError::Config(format!(
                    "rule '{}' must define at least one root",
                    rule.name
                )));
            }
        }
        Ok(())
    }

    /// Resolve the expanded state directory path.
    pub fn resolved_state_dir(&self) -> Result<PathBuf> {
        expand_tilde(&self.state_dir)
    }

    /// Resolve a mount's local cache directory.
    pub fn resolved_mount_cache_dir(&self, name: &str, mount: &MountConfig) -> Result<PathBuf> {
        if let Some(dir) = &mount.cache_dir {
            expand_tilde(dir)
        } else {
            Ok(self.resolved_state_dir()?.join("cache").join(name))
        }
    }

    /// Resolve the default mount name (prefers `gdrive` or `media`, else first key).
    pub fn default_mount_name(&self) -> Result<String> {
        if self.mounts.contains_key("gdrive") {
            return Ok("gdrive".to_string());
        }
        if self.mounts.contains_key("media") {
            return Ok("media".to_string());
        }
        self.mounts
            .keys()
            .next()
            .cloned()
            .ok_or_else(|| FrostError::Config("no mounts configured".to_string()))
    }

    /// Generate a ready-to-use default configuration tailored for macOS + Google Drive.
    pub fn recommended_default() -> Self {
        let mut mounts = BTreeMap::new();
        mounts.insert(
            "gdrive".to_string(),
            MountConfig {
                remote: "gdrive:MacColdStore".to_string(),
                mount_point: "~/GDrive".to_string(),
                cache_dir: None,
                vfs_cache_max_size: "20GiB".to_string(),
                vfs_cache_max_age: "72h".to_string(),
                rc_addr: "127.0.0.1:5572".to_string(),
                encrypted: false,
            },
        );

        let rules = vec![
            RuleConfig {
                name: "video-exports".to_string(),
                roots: vec!["~/projects/*/videos/*/out".to_string()],
                target: "gdrive".to_string(),
                mode: FreezeMode::SymlinkFiles,
                min_size: "20MiB".to_string(),
                min_age: "7d".to_string(),
                respect_git: true,
                exclude: vec!["publish/**".to_string(), "**/*.copy.json".to_string()],
                auto: true,
            },
            RuleConfig {
                name: "video-builds".to_string(),
                roots: vec!["~/projects/*/videos/*/build".to_string()],
                target: "gdrive".to_string(),
                mode: FreezeMode::SymlinkFiles,
                min_size: "20MiB".to_string(),
                min_age: "7d".to_string(),
                respect_git: true,
                exclude: vec![],
                auto: true,
            },
            RuleConfig {
                name: "large-documents".to_string(),
                roots: vec!["~/Documents/archives".to_string()],
                target: "gdrive".to_string(),
                mode: FreezeMode::SymlinkFiles,
                min_size: "50MiB".to_string(),
                min_age: "30d".to_string(),
                respect_git: true,
                exclude: vec!["**/.git/**".to_string()],
                auto: true,
            },
            RuleConfig {
                name: "cold-models".to_string(),
                roots: vec!["~/models/cold".to_string()],
                target: "gdrive".to_string(),
                mode: FreezeMode::SymlinkFiles,
                min_size: "200MiB".to_string(),
                min_age: "30d".to_string(),
                respect_git: true,
                exclude: vec![],
                auto: false,
            },
        ];

        Self {
            state_dir: default_state_dir_str(),
            mounts,
            limits: LimitsConfig::default(),
            rules,
            sweep_interval_secs: default_sweep_interval_secs(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recommended_default_roundtrips_yaml() {
        let cfg = FrostConfig::recommended_default();
        assert!(cfg.validate().is_ok());
        let yaml = cfg.to_yaml().ok();
        assert!(yaml.is_some());
        if let Some(y) = yaml {
            let parsed: std::result::Result<FrostConfig, _> = serde_saphyr::from_str(&y);
            assert!(parsed.is_ok());
            if let Ok(p) = parsed {
                assert!(p.validate().is_ok());
                assert_eq!(p.rules.len(), cfg.rules.len());
            }
        }
    }
}
