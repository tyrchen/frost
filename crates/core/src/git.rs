use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::Command;

/// Caches Git-tracked file sets per repository so scanning thousands of files stays fast.
#[derive(Debug, Default)]
pub struct GitGuard {
    /// Map from canonical repo root -> set of canonicalized tracked file paths and their parent dirs.
    repo_tracked_files: HashMap<PathBuf, HashSet<PathBuf>>,
    repo_tracked_ancestors: HashMap<PathBuf, HashSet<PathBuf>>,
}

impl GitGuard {
    /// Create a new empty Git safety barrier cache.
    pub fn new() -> Self {
        Self::default()
    }

    /// Returns `Some(reason)` if `path` must NOT be frozen due to Git ownership.
    pub fn protection_reason(&mut self, path: &Path) -> Option<String> {
        // Never touch `.git` metadata itself.
        if path.components().any(|c| c.as_os_str() == ".git") {
            return Some("inside .git metadata directory".to_string());
        }

        let repo_root = find_git_root(path)?;
        self.ensure_repo_loaded(&repo_root);

        let normalized = normalize_path(path);
        if let Some(files) = self.repo_tracked_files.get(&repo_root)
            && files.contains(&normalized)
        {
            return Some(format!("Git-tracked file in {}", repo_root.display()));
        }
        if let Some(dirs) = self.repo_tracked_ancestors.get(&repo_root)
            && dirs.contains(&normalized)
        {
            return Some(format!(
                "directory contains Git-tracked files in {}",
                repo_root.display()
            ));
        }

        None
    }

    fn ensure_repo_loaded(&mut self, repo_root: &Path) {
        if self.repo_tracked_files.contains_key(repo_root) {
            return;
        }

        let mut files = HashSet::new();
        let mut ancestors = HashSet::new();

        if let Ok(output) = Command::new("git")
            .arg("-C")
            .arg(repo_root)
            .args(["ls-files", "-z"])
            .output()
            && output.status.success()
        {
            for entry in output.stdout.split(|b| *b == 0) {
                if entry.is_empty() {
                    continue;
                }
                let rel = String::from_utf8_lossy(entry);
                let abs = normalize_path(&repo_root.join(rel.as_ref()));
                let mut cur = abs.parent();
                while let Some(dir) = cur {
                    ancestors.insert(dir.to_path_buf());
                    if dir == repo_root {
                        break;
                    }
                    cur = dir.parent();
                }
                files.insert(abs);
            }
        }

        self.repo_tracked_files
            .insert(repo_root.to_path_buf(), files);
        self.repo_tracked_ancestors
            .insert(repo_root.to_path_buf(), ancestors);
    }
}

/// Find the enclosing Git repository root (supports both `.git` directories and worktree `.git` files).
pub fn find_git_root(path: &Path) -> Option<PathBuf> {
    let mut cur = if path.is_dir() {
        Some(path)
    } else {
        path.parent()
    };
    while let Some(dir) = cur {
        if dir.join(".git").exists() {
            return Some(normalize_path(dir));
        }
        cur = dir.parent();
    }
    None
}

fn normalize_path(path: &Path) -> PathBuf {
    path.canonicalize().unwrap_or_else(|_| path.to_path_buf())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn protects_tracked_files_and_parent_dirs_but_allows_untracked() {
        let tmp = tempfile::tempdir().ok();
        assert!(tmp.is_some());
        let Some(tmp) = tmp else { return };
        let root = tmp.path();

        let status = Command::new("git")
            .args(["init", "-q"])
            .current_dir(root)
            .status()
            .ok();
        assert!(status.is_some_and(|s| s.success()));

        let publish_dir = root.join("out/publish");
        let _ = std::fs::create_dir_all(&publish_dir);
        let tracked = publish_dir.join("meta.copy.json");
        let untracked = root.join("out/video.mp4");
        let _ = std::fs::write(&tracked, b"{}");
        let _ = std::fs::write(&untracked, b"fake video");

        let add_ok = Command::new("git")
            .args(["add", "out/publish/meta.copy.json"])
            .current_dir(root)
            .status()
            .ok();
        assert!(add_ok.is_some_and(|s| s.success()));

        let mut guard = GitGuard::new();
        assert!(guard.protection_reason(&tracked).is_some());
        assert!(guard.protection_reason(&root.join("out")).is_some());
        assert!(guard.protection_reason(&root.join(".git")).is_some());
        assert!(guard.protection_reason(&untracked).is_none());
    }
}
