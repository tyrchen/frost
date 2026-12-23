use std::path::{Path, PathBuf};
use std::process::Command;

use nix::sys::statvfs::statvfs;
use serde::{Deserialize, Serialize};
use walkdir::WalkDir;

use crate::error::{FrostError, Result};

/// Snapshot of local filesystem capacity.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DiskStats {
    pub mount_path: PathBuf,
    pub total_bytes: u64,
    pub available_bytes: u64,
    pub used_bytes: u64,
    pub used_percent: f64,
}

/// Query filesystem capacity via `statvfs` (prefers `/System/Volumes/Data` on macOS).
pub fn query_disk_stats(path: &Path) -> Result<DiskStats> {
    let target = if path.exists() {
        path.to_path_buf()
    } else if Path::new("/System/Volumes/Data").exists() {
        PathBuf::from("/System/Volumes/Data")
    } else {
        PathBuf::from("/")
    };

    let stat = statvfs(&target).map_err(|e| FrostError::Io {
        path: target.clone(),
        source: std::io::Error::from_raw_os_error(e as i32),
    })?;

    let frag = stat.fragment_size() as u64;
    let total_bytes = (stat.blocks() as u64).saturating_mul(frag);
    let available_bytes = (stat.blocks_available() as u64).saturating_mul(frag);
    let free_bytes = (stat.blocks_free() as u64).saturating_mul(frag);
    let used_bytes = total_bytes.saturating_sub(free_bytes);
    let used_percent = if total_bytes > 0 {
        (used_bytes as f64 / total_bytes as f64) * 100.0
    } else {
        0.0
    };

    Ok(DiskStats {
        mount_path: target,
        total_bytes,
        available_bytes,
        used_bytes,
        used_percent,
    })
}

/// Sum apparent file sizes recursively under `dir` without following symlinks.
pub fn dir_size_bytes(dir: &Path) -> u64 {
    if !dir.exists() {
        return 0;
    }
    let mut total = 0u64;
    for entry in WalkDir::new(dir).follow_links(false).into_iter().flatten() {
        if entry.file_type().is_file()
            && let Ok(meta) = entry.metadata()
        {
            total = total.saturating_add(meta.len());
        }
    }
    total
}

/// Check whether `path` is currently held open by another process via `lsof`.
/// Returns `Ok(true)` if an open handle is detected, `Ok(false)` otherwise.
pub fn is_path_open_by_process(path: &Path) -> bool {
    let Ok(output) = Command::new("lsof").arg("-t").arg("--").arg(path).output() else {
        return false;
    };
    output.status.success() && !output.stdout.is_empty()
}

/// Compute lowercase hex MD5 of a local regular file.
pub fn file_md5_hex(path: &Path) -> Result<String> {
    use std::io::Read;

    use md5::{Digest, Md5};

    let mut file = std::fs::File::open(path).map_err(|source| FrostError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    let mut hasher = Md5::new();
    let mut buf = vec![0u8; 1024 * 1024];
    loop {
        let n = file.read(&mut buf).map_err(|source| FrostError::Io {
            path: path.to_path_buf(),
            source,
        })?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(32);
    for byte in digest {
        hex.push_str(&format!("{byte:02x}"));
    }
    Ok(hex)
}
