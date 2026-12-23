# Frost

**English** · [简体中文](README.zh-CN.md) · [Website](https://tyrchen.github.io/frost/) · [Releases](https://github.com/tyrchen/frost/releases)

**Frost** is a transparent local-hot + Google Drive cold-tier storage manager for macOS (Apple Silicon & Intel), written in pure Rust.

When a Mac SSD fills up with rendered videos, intermediate build artifacts, archives, or cold ML weights, moving everything into a sync client breaks Git repositories, stalls `mmap` inference, or lets macOS File Provider caches quietly balloon back onto your disk. Frost takes a tiered approach: **keep hot files and `.git` on fast local APFS, automatically freeze cold large files to Google Drive via `rclone`, and leave transparent symlinks in place so every tool, player, and script continues to work at the original path.**

Built as the disk-tiering sibling to [Ballast](https://github.com/tyrchen/ballast) (memory pressure supervisor), Frost is designed for both humans and autonomous AI agents with `--json` structured output across every command.

---

## Why Frost?

| Pain Point | Naive Cloud Sync / File Provider | Frost (`rclone nfsmount` + Rust Control Plane) |
| --- | --- | --- |
| **Local cache bloat** | OS-controlled cache cannot be hard-capped; unpinned files often linger on SSD | Hard `--vfs-cache-max-size 20GiB` cap + idle eviction (`72h`) |
| **Git safety** | Moving repo folders corrupts `.git` or dirties tracked metadata files | Built-in `GitGuard` (`git ls-files`) skips `.git` and every tracked file automatically |
| **Large media access** | Often hydrates entire multi-GB files before opening | VFS Range-Request streaming via `rclone nfsmount` — `ffprobe` & players open instantly |
| **Zero kext / SIP intact** | Native File Provider, but brittle with Unix symlinks & CLI tools | Uses macOS built-in NFS client (`rclone nfsmount`) — no macFUSE, no SIP changes |
| **Crash & concurrency safety** | Partial syncs or overlapping scripts can lose data | 5-step atomic freeze state machine, remote MD5 check, OS `flock` (`frost.lock`), idempotent resume |
| **Agent readiness** | GUI-only status, opaque cache state | First-class `--json` on every subcommand (`status`, `scan`, `plan`, `freeze`, `thaw`, `sweep`, `verify`) |

---

## Architecture

```text
  Human / AI Agent (--json)       macOS launchd (KeepAlive mount + 6h sweep)
              \                                    /
               v                                  v
            +----------------------------------------+
            |           frost CLI & core             |
            |  GitGuard · ProcessLock · Ledger/Pins  |
            |  5-Step Atomic Freeze / Thaw Engine    |
            +-------------------+--------------------+
                                |
           +--------------------+--------------------+
           v                                         v
  Direct high-speed transfers              Zero-kext local mount
  `rclone copyto` + `lsjson --hash`        `rclone nfsmount` -> ~/GDrive
  (650 GiB/day cap, MD5 verified)          (20 GiB VFS cache, RC refresh)
           \                                         /
            +---------> Google Drive (TB+) <--------+
                                ^
                                | transparent symlink
            ~/projects/.../out/film-uhd.mp4 (git status clean)
```

### 5-Step Crash-Safe Freeze State Machine

Every file frozen by Frost passes through five guarded stages. Interrupting at any point leaves the local source untouched:

1. **Preflight & Safety Barriers**: Verify regular file, not inside mount, not blacklisted (`.git`, `target`, `node_modules`, `*.sqlite*`, `*.lock`), not tracked by Git, not pinned, not open by another process (`lsof`), and within the daily upload cap (default `650 GiB/day` to stay safely below Google Drive's `750 GiB/day` hard limit).
2. **Idempotent Direct Upload**: Query remote via `rclone lsjson --hash --stat`. If an identical file (size + MD5) already exists on Google Drive, skip re-uploading; otherwise upload directly with `rclone copyto --drive-chunk-size 128M`.
3. **Remote Verification**: Re-stat the uploaded object and verify exact byte length and MD5 digest.
4. **Mount Visibility & NFS Cache Bust**: Call `rclone rc vfs/refresh` up the ancestor chain and force macOS NFS parent directory refresh until `stat` confirms the file is readable at `~/GDrive/...` with matching size.
5. **Single-Syscall Atomic Swap**: Create a temporary symlink alongside the source file and `rename(tmp_link, source)` atomically, then persist `~/.frost/ledger.json` and append to `~/.frost/history.jsonl`.

---

## Quick Start

### Prerequisites

- macOS (Apple Silicon or Intel)
- `rclone` installed via Homebrew (`brew install rclone`)
- A configured Google Drive remote in `rclone` (recommended: with your own free Google Cloud OAuth Desktop `client_id` / `client_secret` to avoid shared-client `403` rate limits)

```sh
brew install rclone
rclone config create gdrive drive scope drive
```

### Install Frost

**Option A — One-line installer (macOS arm64 / source fallback):**

```sh
curl -fsSL https://tyrchen.github.io/frost/install.sh | sh
```

**Option B — Build from source:**

```sh
git clone https://github.com/tyrchen/frost.git
cd frost
make install
```

Make sure `~/.local/bin` is on your `PATH`.

### Initialize & Enable Background Automation

```sh
# 1. Generate ~/.config/frost/config.yaml and customize your rules
frost config init

# 2. Install & start macOS launchd agents (KeepAlive mount + periodic sweep)
frost service install

# 3. Verify rclone, OAuth, mount, launchd, and disk pressure
frost doctor
frost status
```

Once installed, Frost runs automatically in the background across reboots:
- `com.tyrchen.frost.mount.gdrive` keeps `~/GDrive` mounted with a strict `20 GiB` VFS cache cap.
- `com.tyrchen.frost.sweep` runs every 6 hours, safely freezes newly aged files matching `auto: true` rules, and sends macOS desktop notifications.

---

## Command Reference

Every command accepts global `--config <path>` and `--json`.

| Command | Description |
| --- | --- |
| `frost status` | Show local disk pressure, mount health, VFS cache size, daily upload quota, and frozen totals |
| `frost doctor` | Check config, `rclone`, remote presence, custom OAuth `client_id`, disk watermark, mount, and `launchd` |
| `frost scan [--rule <name>] [--auto-only]` | Read-only scan of rules with full skip breakdown (symlink, small, recent, excluded, git, pinned) |
| `frost plan [--rule <name>]` | Preview the exact candidate list for the next automatic sweep |
| `frost freeze <path>... [--dry-run] [--mount <name>]` | Manually freeze files or directories (recursively respects Git safety barriers) |
| `frost thaw <path>... [--pin 7d] [--delete-remote]` | Atomically restore frozen symlinks back to real local files and pin against re-freezing |
| `frost pin <path> --for 30d` / `frost unpin <path>` | Protect hot files/directories from automatic sweeps |
| `frost sweep [--apply] [--max-size 100GiB] [--notify]` | Execute one policy sweep (dry-run by default; guarded by `~/.frost/frost.lock`) |
| `frost verify [--remote]` | Check every ledger entry's symlink integrity, mount target readability, and optional remote metadata |
| `frost ledger [--filter <substr>]` | Inspect all tracked frozen files and active pins |
| `frost mount {up\|down\|status\|refresh}` | Manage `rclone nfsmount` lifecycle and on-demand `vfs/refresh` |
| `frost config {init\|show\|validate}` | Initialize, display, or validate `~/.config/frost/config.yaml` |
| `frost service {install\|uninstall\|status}` | Manage macOS `launchd` LaunchAgents in `~/Library/LaunchAgents/` |

### Agent Integration (`--json`)

Autonomous coding and media agents can query storage health or thaw archived assets without scraping text:

```sh
frost status --json
frost plan --json
frost thaw ~/projects/demo/videos/ep-01/out --pin 14d --json
```

---

## Configuration (`~/.config/frost/config.yaml`)

```yaml
state_dir: ~/.frost
mounts:
  gdrive:
    remote: gdrive:MacColdStore
    mount_point: ~/GDrive
    cache_dir: null
    vfs_cache_max_size: 20GiB
    vfs_cache_max_age: 72h
    rc_addr: 127.0.0.1:5572
    encrypted: false
limits:
  daily_upload_cap: 650GiB
  min_free_disk_warn: 100GiB
  min_free_disk_urgent: 50GiB
  default_thaw_pin: 7d
  mount_visibility_timeout_secs: 45
rules:
  - name: video-exports
    roots:
      - ~/projects/*/videos/*/out
    target: gdrive
    mode: symlink-files
    min_size: 20MiB
    min_age: 7d
    respect_git: true
    exclude:
      - publish/**
      - "**/*.copy.json"
    auto: true
  - name: cold-models
    roots:
      - ~/models/cold
    target: gdrive
    mode: symlink-files
    min_size: 200MiB
    min_age: 30d
    respect_git: true
    exclude: []
    auto: false
sweep_interval_secs: 21600
```

Edit `config.yaml` and run `frost config validate` — rule changes take effect automatically on the next scheduled sweep without restarting services. You can also add an encrypted `rclone crypt` mount (e.g., `vault:` with `encrypted: true`) alongside the plaintext mount.

---

## Development

```sh
make build    # Build workspace
make lint     # rustfmt --check + clippy -D warnings
make test     # Run unit & state-machine integration tests (mock rclone)
make install  # Build release binary and atomically install to ~/.local/bin/frost
make dist     # Package arm64 tarball + sha256 checksum
```

## License

[MIT + NO CLAUDE (MITNC-1.0)](LICENSE)
