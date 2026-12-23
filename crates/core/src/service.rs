use std::path::{Path, PathBuf};
use std::process::Command;

use serde::{Deserialize, Serialize};

use crate::config::{FrostConfig, MountConfig, expand_tilde, home_dir};
use crate::error::{FrostError, Result};
use crate::rclone::SystemRclone;

const LABEL_PREFIX: &str = "com.tyrchen.frost";

/// Status of a single managed macOS LaunchAgent.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ServiceUnitStatus {
    pub label: String,
    pub plist_path: PathBuf,
    pub installed: bool,
    pub loaded: bool,
}

/// Result returned by `frost service install/uninstall/status`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ServiceReport {
    pub units: Vec<ServiceUnitStatus>,
}

fn launch_agents_dir() -> Result<PathBuf> {
    Ok(home_dir()?.join("Library/LaunchAgents"))
}

fn current_uid() -> Result<String> {
    let output = Command::new("id")
        .arg("-u")
        .output()
        .map_err(|e| FrostError::Service(format!("failed to run `id -u`: {e}")))?;
    if !output.status.success() {
        return Err(FrostError::Service("`id -u` exited non-zero".to_string()));
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

fn mount_label(name: &str) -> String {
    format!("{LABEL_PREFIX}.mount.{name}")
}

fn sweep_label() -> String {
    format!("{LABEL_PREFIX}.sweep")
}

/// Render a launchd XML plist for a KeepAlive `rclone nfsmount` agent.
pub fn render_mount_plist(
    label: &str,
    rclone_bin: &str,
    mount: &MountConfig,
    mount_point: &Path,
    cache_dir: &Path,
    log_path: &Path,
) -> String {
    let mut args = vec![rclone_bin.to_string()];
    args.extend(SystemRclone::build_nfsmount_args(
        mount,
        mount_point,
        cache_dir,
    ));
    let args_xml: String = args
        .iter()
        .map(|a| format!("        <string>{}</string>", xml_escape(a)))
        .collect::<Vec<_>>()
        .join("\n");

    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Label</key>
    <string>{label}</string>
    <key>ProgramArguments</key>
    <array>
{args_xml}
    </array>
    <key>RunAtLoad</key>
    <true/>
    <key>KeepAlive</key>
    <dict>
        <key>SuccessfulExit</key>
        <false/>
    </dict>
    <key>ThrottleInterval</key>
    <integer>15</integer>
    <key>StandardOutPath</key>
    <string>{log}</string>
    <key>StandardErrorPath</key>
    <string>{log}</string>
    <key>EnvironmentVariables</key>
    <dict>
        <key>PATH</key>
        <string>/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin:/sbin</string>
    </dict>
</dict>
</plist>
"#,
        label = xml_escape(label),
        args_xml = args_xml,
        log = xml_escape(&log_path.to_string_lossy()),
    )
}

/// Render a launchd XML plist for periodic automatic `frost sweep --apply`.
pub fn render_sweep_plist(
    label: &str,
    frost_bin: &Path,
    config_path: &Path,
    interval_secs: u64,
    log_path: &Path,
) -> String {
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Label</key>
    <string>{label}</string>
    <key>ProgramArguments</key>
    <array>
        <string>{frost}</string>
        <string>--config</string>
        <string>{config}</string>
        <string>sweep</string>
        <string>--apply</string>
        <string>--notify</string>
    </array>
    <key>StartInterval</key>
    <integer>{interval}</integer>
    <key>RunAtLoad</key>
    <false/>
    <key>StandardOutPath</key>
    <string>{log}</string>
    <key>StandardErrorPath</key>
    <string>{log}</string>
    <key>EnvironmentVariables</key>
    <dict>
        <key>PATH</key>
        <string>/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin:/sbin</string>
    </dict>
</dict>
</plist>
"#,
        label = xml_escape(label),
        frost = xml_escape(&frost_bin.to_string_lossy()),
        config = xml_escape(&config_path.to_string_lossy()),
        interval = interval_secs.max(300),
        log = xml_escape(&log_path.to_string_lossy()),
    )
}

/// Install and bootstrap mount agents and periodic sweep agent into `~/Library/LaunchAgents`.
pub fn install_services(
    cfg: &FrostConfig,
    frost_bin: &Path,
    config_path: &Path,
    rclone_bin: &str,
) -> Result<ServiceReport> {
    let agents_dir = launch_agents_dir()?;
    std::fs::create_dir_all(&agents_dir).map_err(|source| FrostError::Io {
        path: agents_dir.clone(),
        source,
    })?;
    let logs_dir = cfg.resolved_state_dir()?.join("logs");
    std::fs::create_dir_all(&logs_dir).map_err(|source| FrostError::Io {
        path: logs_dir.clone(),
        source,
    })?;
    let uid = current_uid()?;
    let domain = format!("gui/{uid}");

    let mut labels = Vec::new();

    for (name, mount) in &cfg.mounts {
        let mp = expand_tilde(&mount.mount_point)?;
        std::fs::create_dir_all(&mp).map_err(|source| FrostError::Io {
            path: mp.clone(),
            source,
        })?;
        let cache_dir = cfg.resolved_mount_cache_dir(name, mount)?;
        std::fs::create_dir_all(&cache_dir).map_err(|source| FrostError::Io {
            path: cache_dir.clone(),
            source,
        })?;

        let label = mount_label(name);
        let plist_path = agents_dir.join(format!("{label}.plist"));
        let log_path = logs_dir.join(format!("mount-{name}.log"));
        let xml = render_mount_plist(&label, rclone_bin, mount, &mp, &cache_dir, &log_path);
        std::fs::write(&plist_path, xml).map_err(|source| FrostError::Io {
            path: plist_path.clone(),
            source,
        })?;
        reload_launchd_unit(&domain, &label, &plist_path, Some(&mp))?;
        labels.push((label, plist_path));
    }

    let s_label = sweep_label();
    let s_plist = agents_dir.join(format!("{s_label}.plist"));
    let s_log = logs_dir.join("sweep.log");
    let s_xml = render_sweep_plist(
        &s_label,
        frost_bin,
        config_path,
        cfg.sweep_interval_secs,
        &s_log,
    );
    std::fs::write(&s_plist, s_xml).map_err(|source| FrostError::Io {
        path: s_plist.clone(),
        source,
    })?;
    reload_launchd_unit(&domain, &s_label, &s_plist, None)?;
    labels.push((s_label, s_plist));

    let units = labels
        .into_iter()
        .map(|(label, plist_path)| ServiceUnitStatus {
            loaded: is_unit_loaded(&domain, &label),
            installed: plist_path.exists(),
            label,
            plist_path,
        })
        .collect();
    Ok(ServiceReport { units })
}

/// Unload and remove all frost LaunchAgents.
pub fn uninstall_services(cfg: &FrostConfig) -> Result<ServiceReport> {
    let agents_dir = launch_agents_dir()?;
    let uid = current_uid()?;
    let domain = format!("gui/{uid}");

    let mut labels: Vec<String> = cfg.mounts.keys().map(|k| mount_label(k)).collect();
    labels.push(sweep_label());

    let mut units = Vec::new();
    for label in labels {
        let plist_path = agents_dir.join(format!("{label}.plist"));
        let _ = Command::new("launchctl")
            .args(["bootout", &format!("{domain}/{label}")])
            .output();
        if plist_path.exists() {
            let _ = std::fs::remove_file(&plist_path);
        }
        units.push(ServiceUnitStatus {
            installed: plist_path.exists(),
            loaded: is_unit_loaded(&domain, &label),
            label,
            plist_path,
        });
    }
    Ok(ServiceReport { units })
}

/// Query current launchd status for all frost units.
pub fn service_status(cfg: &FrostConfig) -> Result<ServiceReport> {
    let agents_dir = launch_agents_dir()?;
    let uid = current_uid()?;
    let domain = format!("gui/{uid}");

    let mut labels: Vec<String> = cfg.mounts.keys().map(|k| mount_label(k)).collect();
    labels.push(sweep_label());

    let units = labels
        .into_iter()
        .map(|label| {
            let plist_path = agents_dir.join(format!("{label}.plist"));
            ServiceUnitStatus {
                installed: plist_path.exists(),
                loaded: is_unit_loaded(&domain, &label),
                label,
                plist_path,
            }
        })
        .collect();
    Ok(ServiceReport { units })
}

/// Start one mount directly via `rclone nfsmount --daemon` (for interactive use outside launchd).
pub fn mount_up_daemon(cfg: &FrostConfig, name: &str, rclone_bin: &str) -> Result<()> {
    let mount = cfg
        .mounts
        .get(name)
        .ok_or_else(|| FrostError::Config(format!("unknown mount '{name}'")))?;
    let mp = expand_tilde(&mount.mount_point)?;
    std::fs::create_dir_all(&mp).map_err(|source| FrostError::Io {
        path: mp.clone(),
        source,
    })?;
    let cache_dir = cfg.resolved_mount_cache_dir(name, mount)?;
    std::fs::create_dir_all(&cache_dir).map_err(|source| FrostError::Io {
        path: cache_dir.clone(),
        source,
    })?;
    let logs_dir = cfg.resolved_state_dir()?.join("logs");
    std::fs::create_dir_all(&logs_dir).map_err(|source| FrostError::Io {
        path: logs_dir.clone(),
        source,
    })?;
    let log_file = logs_dir.join(format!("mount-{name}.log"));

    let mut args = SystemRclone::build_nfsmount_args(mount, &mp, &cache_dir);
    args.push("--daemon".to_string());
    args.push("--log-file".to_string());
    args.push(log_file.to_string_lossy().into_owned());

    let output = Command::new(rclone_bin)
        .args(&args)
        .output()
        .map_err(|source| FrostError::Io {
            path: PathBuf::from(rclone_bin),
            source,
        })?;
    if !output.status.success() {
        return Err(FrostError::RcloneFailed {
            command: format!("{rclone_bin} {}", args.join(" ")),
            stderr: String::from_utf8_lossy(&output.stderr).trim().to_string(),
        });
    }
    Ok(())
}

/// Unmount a mount point cleanly on macOS via `umount`.
pub fn mount_down(cfg: &FrostConfig, name: &str) -> Result<()> {
    let mount = cfg
        .mounts
        .get(name)
        .ok_or_else(|| FrostError::Config(format!("unknown mount '{name}'")))?;
    let mp = expand_tilde(&mount.mount_point)?;
    let output = Command::new("umount")
        .arg(&mp)
        .output()
        .map_err(|source| FrostError::Io {
            path: mp.clone(),
            source,
        })?;
    if !output.status.success() {
        return Err(FrostError::Service(format!(
            "umount {} failed: {}",
            mp.display(),
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    Ok(())
}

/// Send a macOS native desktop notification via `osascript` (best-effort).
pub fn send_macos_notification(title: &str, body: &str) {
    let script = format!(
        "display notification \"{}\" with title \"{}\"",
        body.replace('\\', "\\\\").replace('"', "\\\""),
        title.replace('\\', "\\\\").replace('"', "\\\""),
    );
    let _ = Command::new("osascript").args(["-e", &script]).output();
}

fn reload_launchd_unit(
    domain: &str,
    label: &str,
    plist_path: &Path,
    mount_point: Option<&Path>,
) -> Result<()> {
    let _ = Command::new("launchctl")
        .args(["bootout", &format!("{domain}/{label}")])
        .output();

    if let Some(mp) = mount_point {
        let _ = Command::new("umount").arg(mp).output();
    }

    // Wait up to 5s for launchd to finish tearing down the previous instance.
    for _ in 0..25 {
        if !is_unit_loaded(domain, label) {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(200));
    }

    let mut last_err = String::new();
    for attempt in 0..4 {
        let output = Command::new("launchctl")
            .args(["bootstrap", domain])
            .arg(plist_path)
            .output()
            .map_err(|e| FrostError::Service(format!("launchctl bootstrap failed: {e}")))?;
        if output.status.success() {
            return Ok(());
        }
        last_err = String::from_utf8_lossy(&output.stderr).trim().to_string();
        if attempt < 3 {
            std::thread::sleep(std::time::Duration::from_millis(500));
        }
    }

    Err(FrostError::Service(format!(
        "launchctl bootstrap {label} failed: {last_err}"
    )))
}

fn is_unit_loaded(domain: &str, label: &str) -> bool {
    Command::new("launchctl")
        .args(["print", &format!("{domain}/{label}")])
        .output()
        .is_ok_and(|o| o.status.success())
}

fn xml_escape(input: &str) -> String {
    input
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}
