use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use chrono::Utc;
use clap::{Parser, Subcommand};
use frost_core::config::{FrostConfig, default_config_path, expand_tilde};
use frost_core::engine::{FreezeOutcome, FrostEngine, ThawOutcome};
use frost_core::error::FrostError;
use frost_core::ledger::{Ledger, ProcessLock};
use frost_core::rclone::{RcloneBackend, SystemRclone};
use frost_core::service::{
    install_services, mount_down, mount_up_daemon, send_macos_notification, service_status,
    uninstall_services,
};
use frost_core::units::{format_bytes, parse_bytes, parse_duration};
use serde::Serialize;
use walkdir::WalkDir;

#[derive(Debug, Parser)]
#[command(
    name = "frost",
    version,
    about = "Transparent local-hot + Google Drive cold-tier storage manager for macOS"
)]
struct Cli {
    /// Path to YAML configuration file (defaults to ~/.config/frost/config.yaml).
    #[arg(long, global = true)]
    config: Option<PathBuf>,

    /// Emit machine-readable JSON on stdout (diagnostics go to stderr).
    #[arg(long, global = true)]
    json: bool,

    #[command(subcommand)]
    command: Commands,
}

#[derive(Debug, Subcommand)]
enum Commands {
    /// Show disk pressure, mount health, VFS cache usage, daily quota, and frozen totals.
    Status,

    /// Scan configured rules in read-only mode to list eligible cold-storage candidates.
    Scan {
        /// Restrict scan to named rules.
        #[arg(long = "rule")]
        rules: Vec<String>,
        /// Include only rules with `auto: true`.
        #[arg(long)]
        auto_only: bool,
    },

    /// Preview the exact next automatic sweep plan (equivalent to `scan --auto-only`).
    Plan {
        /// Restrict plan to named rules.
        #[arg(long = "rule")]
        rules: Vec<String>,
    },

    /// Atomically freeze one or more files or directories to Google Drive and leave transparent symlinks.
    Freeze {
        /// File or directory paths to freeze.
        #[arg(required = true)]
        paths: Vec<PathBuf>,
        /// Target mount name (defaults to primary mount).
        #[arg(long)]
        mount: Option<String>,
        /// Allow freezing paths that currently have an active pin.
        #[arg(long)]
        force_unpin: bool,
        /// Skip Git safety barrier (dangerous; only use outside Git repos).
        #[arg(long)]
        ignore_git: bool,
        /// Preview without uploading or swapping files.
        #[arg(long)]
        dry_run: bool,
    },

    /// Atomically thaw frozen symlinks back into real local files and pin them against re-freezing.
    Thaw {
        /// Symlink file or directory paths containing frozen symlinks.
        #[arg(required = true)]
        paths: Vec<PathBuf>,
        /// Pin duration after thaw (e.g. 7d, 48h). Defaults to config limits.default_thaw_pin.
        #[arg(long)]
        pin: Option<String>,
        /// Also delete the remote copy after verified restore (default: keep remote backup).
        #[arg(long)]
        delete_remote: bool,
        /// Preview without downloading or modifying local symlinks.
        #[arg(long)]
        dry_run: bool,
    },

    /// Pin a path so automatic sweeps skip it until expiration.
    Pin {
        path: PathBuf,
        #[arg(long = "for", default_value = "30d")]
        duration: String,
        #[arg(long, default_value = "manual")]
        reason: String,
    },

    /// Remove an active pin from a path.
    Unpin { path: PathBuf },

    /// Run an automatic policy sweep across `auto: true` rules (dry-run unless `--apply` is set).
    Sweep {
        /// Actually upload and replace matched files (omit for dry-run preview).
        #[arg(long)]
        apply: bool,
        /// Restrict sweep to named rules.
        #[arg(long = "rule")]
        rules: Vec<String>,
        /// Stop after freezing at most this many bytes in this run (e.g. 100GiB).
        #[arg(long)]
        max_size: Option<String>,
        /// Send a macOS desktop notification when space is reclaimed or disk is low.
        #[arg(long)]
        notify: bool,
    },

    /// Verify all frozen entries recorded in the ledger.
    Verify {
        /// Also query Google Drive remote metadata via rclone for every entry.
        #[arg(long)]
        remote: bool,
    },

    /// List frozen entries and active pins tracked in the ledger.
    Ledger {
        /// Optional substring filter on local path.
        #[arg(long)]
        filter: Option<String>,
    },

    /// Manage rclone nfsmount lifecycle and VFS cache refreshes.
    Mount {
        #[command(subcommand)]
        action: MountAction,
    },

    /// Run end-to-end environment diagnostics (rclone, remotes, mounts, launchd, disk).
    Doctor,

    /// Initialize, display, or validate YAML configuration.
    Config {
        #[command(subcommand)]
        action: ConfigAction,
    },

    /// Install, uninstall, or inspect macOS launchd LaunchAgents.
    Service {
        #[command(subcommand)]
        action: ServiceAction,
    },
}

#[derive(Debug, Subcommand)]
enum MountAction {
    /// Start mount(s) in background daemon mode (`rclone nfsmount --daemon`).
    Up {
        /// Optional mount name; defaults to all configured mounts.
        name: Option<String>,
    },
    /// Unmount mount point(s) via `umount`.
    Down {
        /// Optional mount name; defaults to all configured mounts.
        name: Option<String>,
    },
    /// Show status of all configured mounts.
    Status,
    /// Trigger `rclone rc vfs/refresh` on mount(s).
    Refresh {
        /// Optional mount name; defaults to all configured mounts.
        name: Option<String>,
        /// Optional relative directory inside remote to refresh.
        #[arg(long)]
        dir: Option<String>,
    },
}

#[derive(Debug, Subcommand)]
enum ConfigAction {
    /// Write recommended default config if not already present (use `--force` to overwrite).
    Init {
        #[arg(long)]
        force: bool,
    },
    /// Print effective YAML configuration.
    Show,
    /// Validate configuration file syntax and invariants.
    Validate,
}

#[derive(Debug, Subcommand)]
enum ServiceAction {
    /// Write LaunchAgent plists and bootstrap mount + periodic sweep services.
    Install,
    /// Bootout and remove frost LaunchAgent plists.
    Uninstall,
    /// Show installation and launchctl load state for all frost services.
    Status,
}

#[derive(Debug, Serialize)]
struct DoctorCheck {
    name: String,
    ok: bool,
    detail: String,
}

#[derive(Debug, Serialize)]
struct DoctorReport {
    ok: bool,
    checks: Vec<DoctorCheck>,
}

fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("warn")),
        )
        .init();

    let cli = Cli::parse();
    let config_path = match cli.config {
        Some(p) => p,
        None => default_config_path()?,
    };

    if let Commands::Config { action } = &cli.command {
        return handle_config(action, &config_path, cli.json);
    }

    let cfg = FrostConfig::load(&config_path).with_context(|| {
        format!(
            "failed to load config at {} (run `frost config init` first)",
            config_path.display()
        )
    })?;
    let rclone = SystemRclone::new();
    let engine = FrostEngine::new(cfg.clone(), rclone.clone())?;

    match cli.command {
        Commands::Config { .. } => unreachable!(),
        Commands::Status => {
            let report = engine.status()?;
            if cli.json {
                print_json(&report)?;
            } else {
                println!(
                    "Disk ({}): {} free / {} total ({:.1}% used) [{}]",
                    report.disk.mount_path.display(),
                    format_bytes(report.disk.available_bytes),
                    format_bytes(report.disk.total_bytes),
                    report.disk.used_percent,
                    report.disk_pressure
                );
                println!(
                    "Frozen: {} files ({}) | Active pins: {} | Uploaded today: {} / {}",
                    report.frozen_entries,
                    format_bytes(report.frozen_total_bytes),
                    report.active_pins,
                    format_bytes(report.uploaded_today_bytes),
                    format_bytes(report.daily_upload_cap_bytes),
                );
                for m in &report.mounts {
                    println!(
                        "Mount '{}': {} -> {} | mounted={} rc={} | cache={} / {}",
                        m.name,
                        m.remote,
                        m.mount_point.display(),
                        m.mounted,
                        m.rc_healthy,
                        format_bytes(m.cache_dir_bytes),
                        format_bytes(m.cache_max_bytes),
                    );
                }
            }
        }
        Commands::Scan { rules, auto_only } => {
            let filter = if rules.is_empty() {
                None
            } else {
                Some(rules.as_slice())
            };
            let report = engine.scan(filter, auto_only, false)?;
            if cli.json {
                print_json(&report)?;
            } else {
                print_scan_report(&report);
            }
        }
        Commands::Plan { rules } => {
            let filter = if rules.is_empty() {
                None
            } else {
                Some(rules.as_slice())
            };
            let report = engine.scan(filter, true, false)?;
            if cli.json {
                print_json(&report)?;
            } else {
                print_scan_report(&report);
            }
        }
        Commands::Freeze {
            paths,
            mount,
            force_unpin,
            ignore_git,
            dry_run,
        } => {
            let _lock = if !dry_run {
                Some(ProcessLock::try_acquire(&engine.state_dir)?)
            } else {
                None
            };
            let targets = expand_freeze_targets(&paths)?;
            let mut outcomes: Vec<FreezeOutcome> = Vec::new();
            let mut errors: Vec<(PathBuf, String)> = Vec::new();

            for file in targets {
                match engine.freeze_file(
                    &file,
                    mount.as_deref(),
                    !ignore_git,
                    force_unpin,
                    None,
                    dry_run,
                ) {
                    Ok(out) => outcomes.push(out),
                    Err(e) => errors.push((file, e.to_string())),
                }
            }

            if cli.json {
                #[derive(Serialize)]
                struct BatchFreeze<'a> {
                    dry_run: bool,
                    frozen: &'a [FreezeOutcome],
                    errors: Vec<serde_json::Value>,
                }
                let payload = BatchFreeze {
                    dry_run,
                    frozen: &outcomes,
                    errors: errors
                        .iter()
                        .map(|(p, e)| serde_json::json!({ "path": p, "error": e }))
                        .collect(),
                };
                print_json(&payload)?;
            } else {
                let total: u64 = outcomes.iter().map(|o| o.size_bytes).sum();
                let verb = if dry_run { "Would freeze" } else { "Frozen" };
                println!(
                    "{verb} {} file(s) ({}):",
                    outcomes.len(),
                    format_bytes(total)
                );
                for o in &outcomes {
                    println!(
                        "  {} ({}) -> {}",
                        o.local_path.display(),
                        format_bytes(o.size_bytes),
                        o.mount_target_path.display()
                    );
                }
                for (p, err) in &errors {
                    eprintln!("  SKIP/ERR {}: {err}", p.display());
                }
            }
            if !errors.is_empty() && outcomes.is_empty() {
                bail!("all {} target(s) failed to freeze", errors.len());
            }
        }
        Commands::Thaw {
            paths,
            pin,
            delete_remote,
            dry_run,
        } => {
            let _lock = if !dry_run {
                Some(ProcessLock::try_acquire(&engine.state_dir)?)
            } else {
                None
            };
            let pin_dur = match pin {
                Some(s) => Some(parse_duration(&s)?),
                None => None,
            };
            let targets = expand_thaw_targets(&paths)?;
            let mut outcomes: Vec<ThawOutcome> = Vec::new();
            let mut errors: Vec<(PathBuf, String)> = Vec::new();

            for link in targets {
                match engine.thaw_file(&link, pin_dur, delete_remote, dry_run) {
                    Ok(out) => outcomes.push(out),
                    Err(e) => errors.push((link, e.to_string())),
                }
            }

            if cli.json {
                #[derive(Serialize)]
                struct BatchThaw<'a> {
                    dry_run: bool,
                    thawed: &'a [ThawOutcome],
                    errors: Vec<serde_json::Value>,
                }
                let payload = BatchThaw {
                    dry_run,
                    thawed: &outcomes,
                    errors: errors
                        .iter()
                        .map(|(p, e)| serde_json::json!({ "path": p, "error": e }))
                        .collect(),
                };
                print_json(&payload)?;
            } else {
                let total: u64 = outcomes.iter().map(|o| o.size_bytes).sum();
                let verb = if dry_run { "Would thaw" } else { "Thawed" };
                println!(
                    "{verb} {} file(s) ({}):",
                    outcomes.len(),
                    format_bytes(total)
                );
                for o in &outcomes {
                    println!(
                        "  {} ({})",
                        o.local_path.display(),
                        format_bytes(o.size_bytes)
                    );
                }
                for (p, err) in &errors {
                    eprintln!("  ERR {}: {err}", p.display());
                }
            }
            if !errors.is_empty() && outcomes.is_empty() {
                bail!("all {} target(s) failed to thaw", errors.len());
            }
        }
        Commands::Pin {
            path,
            duration,
            reason,
        } => {
            let _lock = ProcessLock::try_acquire(&engine.state_dir)?;
            let abs = path.canonicalize().unwrap_or(path);
            let dur = parse_duration(&duration)?;
            let mut ledger = Ledger::load(&engine.state_dir)?;
            let entry = ledger.add_pin(abs, dur, reason, Utc::now());
            ledger.save(&engine.state_dir)?;
            if cli.json {
                print_json(&entry)?;
            } else {
                println!(
                    "Pinned {} until {}",
                    entry.path.display(),
                    entry.expires_at.to_rfc3339()
                );
            }
        }
        Commands::Unpin { path } => {
            let _lock = ProcessLock::try_acquire(&engine.state_dir)?;
            let abs = path.canonicalize().unwrap_or(path);
            let mut ledger = Ledger::load(&engine.state_dir)?;
            let removed = ledger.pins.remove(&abs).is_some();
            ledger.save(&engine.state_dir)?;
            if cli.json {
                print_json(&serde_json::json!({ "path": abs, "removed": removed }))?;
            } else if removed {
                println!("Unpinned {}", abs.display());
            } else {
                println!("No active pin found for {}", abs.display());
            }
        }
        Commands::Sweep {
            apply,
            rules,
            max_size,
            notify,
        } => {
            let _lock = if apply {
                match ProcessLock::try_acquire(&engine.state_dir) {
                    Ok(lock) => Some(lock),
                    Err(FrostError::AlreadyLocked(lock_path)) => {
                        if cli.json {
                            print_json(&serde_json::json!({
                                "skipped": true,
                                "reason": "another frost write operation is already running",
                                "lock_path": lock_path,
                            }))?;
                        } else {
                            println!(
                                "Sweep skipped: another frost operation is already running ({})",
                                lock_path.display()
                            );
                        }
                        return Ok(());
                    }
                    Err(e) => return Err(e.into()),
                }
            } else {
                None
            };
            let filter = if rules.is_empty() {
                None
            } else {
                Some(rules.as_slice())
            };
            let max_bytes = match max_size {
                Some(s) => Some(parse_bytes(&s)?),
                None => None,
            };
            let report = engine.sweep(apply, filter, max_bytes)?;
            if notify && apply {
                let status = engine.status()?;
                if !report.frozen.is_empty() {
                    send_macos_notification(
                        "frost 自动冷存完成",
                        &format!(
                            "本次冻结 {} 个文件，释放 {}；当前剩余 {}",
                            report.frozen.len(),
                            format_bytes(report.reclaimed_bytes),
                            format_bytes(status.disk.available_bytes),
                        ),
                    );
                } else if status.disk_pressure != "ok" {
                    send_macos_notification(
                        "frost 磁盘空间告警",
                        &format!(
                            "本地可用空间仅剩 {}（{}），请检查冷存规则或清理缓存",
                            format_bytes(status.disk.available_bytes),
                            status.disk_pressure
                        ),
                    );
                }
            }
            if cli.json {
                print_json(&report)?;
            } else {
                let mode = if report.dry_run { "DRY-RUN" } else { "APPLIED" };
                println!(
                    "Sweep [{mode}]: {}/{} candidates processed, reclaimed {}, {} failed",
                    report.frozen.len(),
                    report.scanned_candidates,
                    format_bytes(report.reclaimed_bytes),
                    report.failed.len()
                );
                if let Some(reason) = &report.stopped_reason {
                    println!("Stopped early: {reason}");
                }
                for f in &report.failed {
                    eprintln!("  FAIL {}: {}", f.path.display(), f.error);
                }
            }
        }
        Commands::Verify { remote } => {
            let report = engine.verify(remote)?;
            if cli.json {
                print_json(&report)?;
            } else {
                println!(
                    "Verified {} entries: {} healthy, {} issue(s)",
                    report.total_checked,
                    report.healthy,
                    report.issues.len()
                );
                for issue in &report.issues {
                    eprintln!(
                        "  [{}] {}: {}",
                        issue.kind,
                        issue.local_path.display(),
                        issue.detail
                    );
                }
            }
            if !report.issues.is_empty() {
                bail!("verification found {} issue(s)", report.issues.len());
            }
        }
        Commands::Ledger { filter } => {
            let ledger = Ledger::load(&engine.state_dir)?;
            let entries: Vec<_> = ledger
                .entries
                .values()
                .filter(|e| match &filter {
                    Some(pat) => e.local_path.to_string_lossy().contains(pat),
                    None => true,
                })
                .cloned()
                .collect();
            if cli.json {
                print_json(&serde_json::json!({
                    "entries": entries,
                    "pins": ledger.pins.values().collect::<Vec<_>>(),
                    "total_frozen_bytes": ledger.total_frozen_bytes(),
                }))?;
            } else {
                println!(
                    "Frozen entries: {} ({})",
                    entries.len(),
                    format_bytes(entries.iter().map(|e| e.size_bytes).sum())
                );
                for e in &entries {
                    println!(
                        "  {:>10}  {} -> {}",
                        format_bytes(e.size_bytes),
                        e.local_path.display(),
                        e.mount_target_path.display()
                    );
                }
                if !ledger.pins.is_empty() {
                    println!("Active pins: {}", ledger.pins.len());
                    for p in ledger.pins.values() {
                        println!(
                            "  {} (until {}, reason={})",
                            p.path.display(),
                            p.expires_at.to_rfc3339(),
                            p.reason
                        );
                    }
                }
            }
        }
        Commands::Mount { action } => {
            handle_mount(&cfg, &rclone, &engine, action, cli.json)?;
        }
        Commands::Doctor => {
            let report = run_doctor(&cfg, &rclone, &engine, &config_path)?;
            if cli.json {
                print_json(&report)?;
            } else {
                for c in &report.checks {
                    let mark = if c.ok { "OK  " } else { "WARN" };
                    println!("[{mark}] {:20} {}", c.name, c.detail);
                }
            }
        }
        Commands::Service { action } => {
            let frost_bin =
                std::env::current_exe().context("cannot determine frost binary path")?;
            let report = match action {
                ServiceAction::Install => {
                    install_services(&cfg, &frost_bin, &config_path, rclone.binary())?
                }
                ServiceAction::Uninstall => uninstall_services(&cfg)?,
                ServiceAction::Status => service_status(&cfg)?,
            };
            if cli.json {
                print_json(&report)?;
            } else {
                for u in &report.units {
                    println!(
                        "{}: installed={} loaded={} ({})",
                        u.label,
                        u.installed,
                        u.loaded,
                        u.plist_path.display()
                    );
                }
            }
        }
    }

    Ok(())
}

fn handle_config(action: &ConfigAction, config_path: &Path, json: bool) -> Result<()> {
    match action {
        ConfigAction::Init { force } => {
            if config_path.exists() && !force {
                bail!(
                    "config already exists at {} (pass --force to overwrite)",
                    config_path.display()
                );
            }
            if let Some(parent) = config_path.parent() {
                std::fs::create_dir_all(parent)?;
            }
            let cfg = FrostConfig::recommended_default();
            let yaml = cfg.to_yaml()?;
            std::fs::write(config_path, yaml)?;
            if json {
                print_json(&serde_json::json!({ "path": config_path, "initialized": true }))?;
            } else {
                println!("Initialized config at {}", config_path.display());
            }
        }
        ConfigAction::Show => {
            let cfg = FrostConfig::load(config_path)?;
            if json {
                print_json(&cfg)?;
            } else {
                print!("{}", cfg.to_yaml()?);
            }
        }
        ConfigAction::Validate => {
            let cfg = FrostConfig::load(config_path)?;
            if json {
                print_json(&serde_json::json!({
                    "path": config_path,
                    "valid": true,
                    "mounts": cfg.mounts.len(),
                    "rules": cfg.rules.len(),
                }))?;
            } else {
                println!(
                    "Config valid: {} ({} mounts, {} rules)",
                    config_path.display(),
                    cfg.mounts.len(),
                    cfg.rules.len()
                );
            }
        }
    }
    Ok(())
}

fn handle_mount(
    cfg: &FrostConfig,
    rclone: &SystemRclone,
    engine: &FrostEngine<SystemRclone>,
    action: MountAction,
    json: bool,
) -> Result<()> {
    match action {
        MountAction::Up { name } => {
            let names: Vec<String> = match name {
                Some(n) => vec![n],
                None => cfg.mounts.keys().cloned().collect(),
            };
            let mut results = Vec::new();
            for n in names {
                let m = cfg
                    .mounts
                    .get(&n)
                    .with_context(|| format!("unknown mount '{n}'"))?;
                let mp = expand_tilde(&m.mount_point)?;
                if rclone.is_mounted(&mp) {
                    results.push(serde_json::json!({ "name": n, "status": "already_mounted", "mount_point": mp }));
                    continue;
                }
                mount_up_daemon(cfg, &n, rclone.binary())?;
                results
                    .push(serde_json::json!({ "name": n, "status": "mounted", "mount_point": mp }));
            }
            if json {
                print_json(&results)?;
            } else {
                for r in &results {
                    println!(
                        "Mount '{}': {} ({})",
                        r["name"].as_str().unwrap_or_default(),
                        r["status"].as_str().unwrap_or_default(),
                        r["mount_point"].as_str().unwrap_or_default()
                    );
                }
            }
        }
        MountAction::Down { name } => {
            let names: Vec<String> = match name {
                Some(n) => vec![n],
                None => cfg.mounts.keys().cloned().collect(),
            };
            let mut results = Vec::new();
            for n in names {
                mount_down(cfg, &n)?;
                results.push(serde_json::json!({ "name": n, "status": "unmounted" }));
            }
            if json {
                print_json(&results)?;
            } else {
                for r in &results {
                    println!(
                        "Mount '{}': unmounted",
                        r["name"].as_str().unwrap_or_default()
                    );
                }
            }
        }
        MountAction::Status => {
            let status = engine.status()?;
            if json {
                print_json(&status.mounts)?;
            } else {
                for m in &status.mounts {
                    println!(
                        "{}: {} -> {} | mounted={} rc={} | cache={} / {}",
                        m.name,
                        m.remote,
                        m.mount_point.display(),
                        m.mounted,
                        m.rc_healthy,
                        format_bytes(m.cache_dir_bytes),
                        format_bytes(m.cache_max_bytes),
                    );
                }
            }
        }
        MountAction::Refresh { name, dir } => {
            let names: Vec<String> = match name {
                Some(n) => vec![n],
                None => cfg.mounts.keys().cloned().collect(),
            };
            for n in &names {
                let m = cfg
                    .mounts
                    .get(n)
                    .with_context(|| format!("unknown mount '{n}'"))?;
                rclone.rc_vfs_refresh(&m.rc_addr, dir.as_deref())?;
            }
            if json {
                print_json(&serde_json::json!({ "refreshed": names, "dir": dir }))?;
            } else {
                println!("Refreshed VFS cache for: {}", names.join(", "));
            }
        }
    }
    Ok(())
}

fn run_doctor(
    cfg: &FrostConfig,
    rclone: &SystemRclone,
    engine: &FrostEngine<SystemRclone>,
    config_path: &Path,
) -> Result<DoctorReport> {
    let mut checks = Vec::new();
    checks.push(DoctorCheck {
        name: "config".to_string(),
        ok: true,
        detail: format!("loaded {}", config_path.display()),
    });

    match rclone.version() {
        Ok(ver) => checks.push(DoctorCheck {
            name: "rclone".to_string(),
            ok: true,
            detail: format!("{ver} ({})", rclone.binary()),
        }),
        Err(e) => checks.push(DoctorCheck {
            name: "rclone".to_string(),
            ok: false,
            detail: e.to_string(),
        }),
    }

    let remotes = rclone.list_remotes().unwrap_or_default();
    for (name, m) in &cfg.mounts {
        let remote_prefix = m.remote.split(':').next().unwrap_or_default();
        let wanted = format!("{remote_prefix}:");
        let has_remote = remotes.iter().any(|r| r == &wanted);
        checks.push(DoctorCheck {
            name: format!("remote:{name}"),
            ok: has_remote,
            detail: if has_remote {
                format!("configured ({})", m.remote)
            } else {
                format!("missing rclone remote '{wanted}'; run `rclone config create {remote_prefix} drive scope drive`")
            },
        });
        if has_remote {
            let custom_id = rclone.has_custom_client_id(remote_prefix);
            checks.push(DoctorCheck {
                name: format!("oauth:{name}"),
                ok: custom_id,
                detail: if custom_id {
                    "custom Google OAuth client_id configured".to_string()
                } else {
                    format!(
                        "using rclone shared client_id (prone to 403 rate limits); run `rclone config update {remote_prefix} client_id <ID> client_secret <SECRET>`"
                    )
                },
            });
        }
    }

    let status = engine.status()?;
    checks.push(DoctorCheck {
        name: "disk".to_string(),
        ok: status.disk_pressure == "ok",
        detail: format!(
            "{} free / {} total ({:.1}% used, state={})",
            format_bytes(status.disk.available_bytes),
            format_bytes(status.disk.total_bytes),
            status.disk.used_percent,
            status.disk_pressure
        ),
    });

    for m in &status.mounts {
        checks.push(DoctorCheck {
            name: format!("mount:{}", m.name),
            ok: m.mounted && m.rc_healthy,
            detail: format!(
                "{} mounted={} rc={}",
                m.mount_point.display(),
                m.mounted,
                m.rc_healthy
            ),
        });
    }

    let svc = service_status(cfg)?;
    let all_loaded = !svc.units.is_empty() && svc.units.iter().all(|u| u.installed && u.loaded);
    checks.push(DoctorCheck {
        name: "launchd".to_string(),
        ok: all_loaded,
        detail: format!(
            "{}/{} agents loaded",
            svc.units.iter().filter(|u| u.loaded).count(),
            svc.units.len()
        ),
    });

    let ok = checks.iter().all(|c| c.ok);
    Ok(DoctorReport { ok, checks })
}

fn expand_freeze_targets(paths: &[PathBuf]) -> Result<Vec<PathBuf>> {
    let mut files = Vec::new();
    for raw in paths {
        let expanded = expand_tilde(&raw.to_string_lossy())?;
        let meta = std::fs::symlink_metadata(&expanded)
            .with_context(|| format!("path not found: {}", expanded.display()))?;
        if meta.is_dir() && !meta.file_type().is_symlink() {
            for entry in WalkDir::new(&expanded)
                .follow_links(false)
                .into_iter()
                .flatten()
            {
                if entry.file_type().is_file() {
                    files.push(entry.into_path());
                }
            }
        } else {
            files.push(expanded);
        }
    }
    Ok(files)
}

fn expand_thaw_targets(paths: &[PathBuf]) -> Result<Vec<PathBuf>> {
    let mut links = Vec::new();
    for raw in paths {
        let expanded = expand_tilde(&raw.to_string_lossy())?;
        let meta = std::fs::symlink_metadata(&expanded)
            .with_context(|| format!("path not found: {}", expanded.display()))?;
        if meta.is_dir() && !meta.file_type().is_symlink() {
            for entry in WalkDir::new(&expanded)
                .follow_links(false)
                .into_iter()
                .flatten()
            {
                if entry.file_type().is_symlink() {
                    links.push(entry.into_path());
                }
            }
        } else {
            links.push(expanded);
        }
    }
    Ok(links)
}

fn print_scan_report(report: &frost_core::scanner::ScanReport) {
    println!(
        "Candidates: {} file(s), total {}",
        report.candidates.len(),
        format_bytes(report.total_candidate_bytes)
    );
    for (rule, bytes) in &report.by_rule_bytes {
        println!("  rule {:20} {}", rule, format_bytes(*bytes));
    }
    println!(
        "Skipped: symlink={}, small={}, recent={}, excluded={}, blacklist={}, git={}, pinned={}, open={}",
        report.skipped.already_symlink,
        report.skipped.too_small,
        report.skipped.too_recent,
        report.skipped.excluded_pattern,
        report.skipped.blacklisted,
        report.skipped.git_protected,
        report.skipped.pinned,
        report.skipped.open_by_process,
    );
    for c in report.candidates.iter().take(20) {
        println!(
            "  {:>10}  [{}]  {}",
            format_bytes(c.size_bytes),
            c.rule_name,
            c.path.display()
        );
    }
    if report.candidates.len() > 20 {
        println!("  ... and {} more", report.candidates.len() - 20);
    }
}

fn print_json<T: Serialize>(value: &T) -> Result<()> {
    let out = serde_json::to_string_pretty(value)?;
    println!("{out}");
    Ok(())
}
