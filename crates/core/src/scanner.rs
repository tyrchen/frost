use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use chrono::{DateTime, Utc};
use globset::{Glob, GlobSet, GlobSetBuilder};
use serde::{Deserialize, Serialize};
use walkdir::WalkDir;

use crate::config::{FreezeMode, FrostConfig, RuleConfig, expand_tilde};
use crate::disk::is_path_open_by_process;
use crate::error::{FrostError, Result};
use crate::git::GitGuard;
use crate::ledger::Ledger;
use crate::units::{parse_bytes, parse_duration};

/// A single eligible cold-storage candidate discovered by scanning rules.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Candidate {
    pub path: PathBuf,
    pub rule_name: String,
    pub target_mount: String,
    pub size_bytes: u64,
    pub age_secs: u64,
    pub auto: bool,
}

/// Summary of skipped items by reason so humans & agents understand every exclusion.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SkipSummary {
    pub already_symlink: u64,
    pub too_small: u64,
    pub too_recent: u64,
    pub excluded_pattern: u64,
    pub blacklisted: u64,
    pub git_protected: u64,
    pub pinned: u64,
    pub open_by_process: u64,
}

/// Output of `frost scan` / `frost plan`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScanReport {
    pub candidates: Vec<Candidate>,
    pub total_candidate_bytes: u64,
    pub by_rule_bytes: BTreeMap<String, u64>,
    pub skipped: SkipSummary,
}

/// Hard-coded safety blacklist: paths matching these names/extensions are never frozen automatically.
pub fn blacklist_reason(path: &Path) -> Option<String> {
    for comp in path.components() {
        let name = comp.as_os_str().to_string_lossy();
        if matches!(
            name.as_ref(),
            ".git" | "target" | "node_modules" | ".DS_Store" | ".venv" | "__pycache__"
        ) {
            return Some(format!("blacklisted component '{name}'"));
        }
    }
    if let Some(ext) = path.extension().and_then(|e| e.to_str()) {
        let lower = ext.to_ascii_lowercase();
        if matches!(
            lower.as_str(),
            "sqlite" | "sqlite3" | "db-wal" | "db-shm" | "lock"
        ) {
            return Some(format!(
                "blacklisted live database/lock extension '.{lower}'"
            ));
        }
    }
    None
}

/// Scan configured rules (optionally filtered by rule names and `auto_only`) without modifying anything.
pub fn scan_rules(
    cfg: &FrostConfig,
    ledger: &Ledger,
    rule_filter: Option<&[String]>,
    auto_only: bool,
    check_open_files: bool,
    now: DateTime<Utc>,
) -> Result<ScanReport> {
    let mut git_guard = GitGuard::new();
    let mut seen_paths: HashSet<PathBuf> = HashSet::new();
    let mut candidates = Vec::new();
    let mut by_rule_bytes: BTreeMap<String, u64> = BTreeMap::new();
    let mut skipped = SkipSummary::default();

    let mount_points: Vec<PathBuf> = cfg
        .mounts
        .values()
        .map(|m| expand_tilde(&m.mount_point))
        .collect::<Result<Vec<_>>>()?;

    let now_sys = SystemTime::now();

    for rule in &cfg.rules {
        if auto_only && !rule.auto {
            continue;
        }
        if let Some(filter) = rule_filter
            && !filter.is_empty()
            && !filter.iter().any(|name| name == &rule.name)
        {
            continue;
        }

        scan_single_rule(
            rule,
            &mount_points,
            ledger,
            &mut git_guard,
            &mut seen_paths,
            check_open_files,
            now,
            now_sys,
            &mut candidates,
            &mut by_rule_bytes,
            &mut skipped,
        )?;
    }

    // Sort largest files first so sweep maximizes reclaimed space fastest.
    candidates.sort_by(|a, b| {
        b.size_bytes
            .cmp(&a.size_bytes)
            .then_with(|| a.path.cmp(&b.path))
    });
    let total_candidate_bytes = candidates.iter().map(|c| c.size_bytes).sum();

    Ok(ScanReport {
        candidates,
        total_candidate_bytes,
        by_rule_bytes,
        skipped,
    })
}

#[allow(clippy::too_many_arguments)]
fn scan_single_rule(
    rule: &RuleConfig,
    mount_points: &[PathBuf],
    ledger: &Ledger,
    git_guard: &mut GitGuard,
    seen_paths: &mut HashSet<PathBuf>,
    check_open_files: bool,
    now: DateTime<Utc>,
    now_sys: SystemTime,
    candidates: &mut Vec<Candidate>,
    by_rule_bytes: &mut BTreeMap<String, u64>,
    skipped: &mut SkipSummary,
) -> Result<()> {
    let min_bytes = parse_bytes(&rule.min_size)?;
    let min_age = parse_duration(&rule.min_age)?;
    let excludes = build_globset(&rule.exclude)?;

    let mut roots = Vec::new();
    for raw_root in &rule.roots {
        let expanded = expand_tilde(raw_root)?;
        let pattern = expanded.to_string_lossy();
        if pattern.contains('*') || pattern.contains('?') || pattern.contains('[') {
            let paths = glob::glob(&pattern)
                .map_err(|e| FrostError::Config(format!("invalid glob '{raw_root}': {e}")))?;
            for entry in paths.flatten() {
                if entry.exists() {
                    roots.push(entry);
                }
            }
        } else if expanded.exists() {
            roots.push(expanded);
        }
    }

    for root in roots {
        if mount_points.iter().any(|mp| root.starts_with(mp)) {
            continue;
        }

        match rule.mode {
            FreezeMode::SymlinkFiles => {
                for entry in WalkDir::new(&root)
                    .follow_links(false)
                    .into_iter()
                    .flatten()
                {
                    let path = entry.path();
                    let ft = entry.file_type();
                    if ft.is_symlink() {
                        skipped.already_symlink += 1;
                        continue;
                    }
                    if !ft.is_file() {
                        continue;
                    }
                    evaluate_file_candidate(
                        rule,
                        &root,
                        path,
                        min_bytes,
                        min_age,
                        &excludes,
                        ledger,
                        git_guard,
                        seen_paths,
                        check_open_files,
                        now,
                        now_sys,
                        candidates,
                        by_rule_bytes,
                        skipped,
                    );
                }
            }
            FreezeMode::SymlinkDirs => {
                let Ok(read_dir) = std::fs::read_dir(&root) else {
                    continue;
                };
                for item in read_dir.flatten() {
                    let path = item.path();
                    let Ok(meta) = std::fs::symlink_metadata(&path) else {
                        continue;
                    };
                    if meta.file_type().is_symlink() {
                        skipped.already_symlink += 1;
                        continue;
                    }
                    if !meta.is_dir() {
                        continue;
                    }
                    if blacklist_reason(&path).is_some() {
                        skipped.blacklisted += 1;
                        continue;
                    }
                    if rule.respect_git && git_guard.protection_reason(&path).is_some() {
                        skipped.git_protected += 1;
                        continue;
                    }
                    if ledger.active_pin_for(&path, now).is_some() {
                        skipped.pinned += 1;
                        continue;
                    }
                    let age = elapsed_since_mtime(&meta, now_sys);
                    if age < min_age {
                        skipped.too_recent += 1;
                        continue;
                    }
                    let size = crate::disk::dir_size_bytes(&path);
                    if size < min_bytes {
                        skipped.too_small += 1;
                        continue;
                    }
                    let canon = path.canonicalize().unwrap_or_else(|_| path.clone());
                    if !seen_paths.insert(canon) {
                        continue;
                    }
                    *by_rule_bytes.entry(rule.name.clone()).or_insert(0) += size;
                    candidates.push(Candidate {
                        path,
                        rule_name: rule.name.clone(),
                        target_mount: rule.target.clone(),
                        size_bytes: size,
                        age_secs: age.as_secs(),
                        auto: rule.auto,
                    });
                }
            }
        }
    }

    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn evaluate_file_candidate(
    rule: &RuleConfig,
    root: &Path,
    path: &Path,
    min_bytes: u64,
    min_age: Duration,
    excludes: &GlobSet,
    ledger: &Ledger,
    git_guard: &mut GitGuard,
    seen_paths: &mut HashSet<PathBuf>,
    check_open_files: bool,
    now: DateTime<Utc>,
    now_sys: SystemTime,
    candidates: &mut Vec<Candidate>,
    by_rule_bytes: &mut BTreeMap<String, u64>,
    skipped: &mut SkipSummary,
) {
    let canon = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    if !seen_paths.insert(canon) {
        return;
    }
    let rel = path.strip_prefix(root).unwrap_or(path);
    if excludes.is_match(rel) || excludes.is_match(path) {
        skipped.excluded_pattern += 1;
        return;
    }
    if blacklist_reason(path).is_some() {
        skipped.blacklisted += 1;
        return;
    }
    let Ok(meta) = std::fs::symlink_metadata(path) else {
        return;
    };
    let size = meta.len();
    if size < min_bytes {
        skipped.too_small += 1;
        return;
    }
    let age = elapsed_since_mtime(&meta, now_sys);
    if age < min_age {
        skipped.too_recent += 1;
        return;
    }
    if ledger.active_pin_for(path, now).is_some() {
        skipped.pinned += 1;
        return;
    }
    if rule.respect_git && git_guard.protection_reason(path).is_some() {
        skipped.git_protected += 1;
        return;
    }
    if check_open_files && is_path_open_by_process(path) {
        skipped.open_by_process += 1;
        return;
    }

    *by_rule_bytes.entry(rule.name.clone()).or_insert(0) += size;
    candidates.push(Candidate {
        path: path.to_path_buf(),
        rule_name: rule.name.clone(),
        target_mount: rule.target.clone(),
        size_bytes: size,
        age_secs: age.as_secs(),
        auto: rule.auto,
    });
}

fn elapsed_since_mtime(meta: &std::fs::Metadata, now: SystemTime) -> Duration {
    meta.modified()
        .ok()
        .and_then(|m| now.duration_since(m).ok())
        .unwrap_or(Duration::ZERO)
}

fn build_globset(patterns: &[String]) -> Result<GlobSet> {
    let mut builder = GlobSetBuilder::new();
    for pat in patterns {
        let g = Glob::new(pat)
            .map_err(|e| FrostError::Config(format!("invalid exclude glob '{pat}': {e}")))?;
        builder.add(g);
    }
    builder
        .build()
        .map_err(|e| FrostError::Config(format!("failed to compile exclude globs: {e}")))
}
