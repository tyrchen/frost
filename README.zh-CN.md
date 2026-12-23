# Frost

[English](README.md) · **简体中文** · [官方网站](https://tyrchen.github.io/frost/) · [发布版本](https://github.com/tyrchen/frost/releases)

**Frost** 是一款用纯 Rust 编写的 macOS「本地热层 + Google Drive 透明冷层」分级存储管理工具。

当 Mac SSD 被渲染视频、构建中间产物、大型归档或冷门 AI 模型权重塞满时，直接拖进常规网盘客户端往往会弄坏 Git 仓库、拖死大模型 `mmap` 推理，或因 macOS File Provider 缓存失控反噬硬盘。Frost 采用分层思路：**热数据与 `.git` 留在高速本地 APFS，冷门大文件通过 `rclone` 自动冷存至 Google Drive，并在原路径留下透明软链接——播放器、CLI、脚本和 Finder 照常按原路径访问，几乎完全无感。**

Frost 是 [Ballast](https://github.com/tyrchen/ballast)（Apple Silicon 内存压舱守护工具）的磁盘姐妹项目，从设计之初就同时面向人类与 AI Agent，全部子命令均支持 `--json` 结构化输出。

---

## 核心特性

| 痛点 | 传统桌面网盘同步 | Frost（`rclone nfsmount` + Rust 控制面） |
| --- | --- | --- |
| **本地缓存膨胀** | 由 macOS File Provider 接管，无法设硬上限 | 强制 `--vfs-cache-max-size 20GiB` 硬顶 + 空闲自动淘汰（`72h`） |
| **Git 安全屏障** | 整目录同步极易破坏 `.git` 或弄脏追踪文件 | 内置 `GitGuard`（`git ls-files`），自动跳过 `.git` 与所有受控文件 |
| **大视频随机读** | 往往需要整文件下载回本地才能打开 | 基于 `rclone nfsmount` Range 请求分块流式读取，`ffprobe` 与播放器秒开 |
| **零内核扩展** | 软链接在 dataless 状态下 CLI 易报 I/O 错 | 走 macOS 原生 NFS 客户端，免 macFUSE、免降低 Apple Silicon 安全策略 |
| **崩溃与并发安全** | 中途断网或脚本重跑易丢失或覆盖 | 5 步原子冻结状态机 + 远端 MD5 强校验 + 系统级排他锁 `frost.lock` + 同 MD5 幂等跳过重传 |
| **Agent 友好** | 仅 GUI 界面、状态不可脚本化 | 全部查询与变更命令原生支持 `--json` 与 `--dry-run` |

---

## 工作原理

### 5 步崩溃安全原子冻结状态机

每次执行 `freeze` 严格经过五个阶段，任意一步断网、休眠或进程终止都不会损毁本地原文件：

1. **安全预检**：校验常规文件、不在挂载点内、未命中黑名单（`.git`、`target`、`node_modules`、`*.sqlite*`、`*.lock`）、不受 Git 追踪、未被 `pin` 锁定、未被其他进程打开写入（`lsof`），且未超过当日上传安全上限（默认 `650 GiB/天`，远离 Google Drive `750 GiB/天` 硬限）。
2. **直连幂等上传**：先查远端 `rclone lsjson --hash --stat`；若云端已存在大小与 MD5 完全一致的副本，直接跳过重传；否则走原生 `rclone copyto --drive-chunk-size 128M` 高速上传。
3. **远端二次核验**：重新核对远端文件字节数与 MD5 摘要。
4. **挂载可见性确认**：沿祖先目录链调用 `rclone rc vfs/refresh` 并主动刷新 macOS NFS 父目录缓存，直到 `stat` 确认 `~/GDrive/...` 下文件可读且大小匹配。
5. **单次系统调用原子替换**：在同目录创建临时软链接并通过 `rename` 单步原子覆盖原文件，随后持久化 `~/.frost/ledger.json` 并追加审计日志 `~/.frost/history.jsonl`。

---

## 快速开始

### 前置依赖

- macOS（Apple Silicon 或 Intel）
- 通过 Homebrew 安装 `rclone`：`brew install rclone`
- 已在 `rclone` 配置 Google Drive 远端（强烈建议配置你自己的免费 Google Cloud Desktop OAuth `client_id` / `client_secret`，避免公共共享 Client ID 触发 `403` 限流）

```sh
brew install rclone
rclone config create gdrive drive scope drive
```

### 安装 Frost

**方式一：一键脚本安装**

```sh
curl -fsSL https://tyrchen.github.io/frost/install.sh | sh
```

**方式二：从源码编译安装**

```sh
git clone https://github.com/tyrchen/frost.git
cd frost
make install
```

确保 `~/.local/bin` 已加入你的 `PATH`。

### 初始化并启用开机自动守护

```sh
# 1. 生成默认配置 ~/.config/frost/config.yaml 并按需编辑规则
frost config init

# 2. 安装并启动两个 macOS launchd 服务（常驻挂载 + 每 6 小时自动巡检）
frost service install

# 3. 一键体检并查看实时状态
frost doctor
frost status
```

启用后重启电脑也会自动生效：
- `com.tyrchen.frost.mount.gdrive` 常驻保持 `~/GDrive` 挂载且 VFS 缓存不超过 `20 GiB`；
- `com.tyrchen.frost.sweep` 每 6 小时自动扫描 `auto: true` 规则，静默冻结超龄大文件并推送 macOS 通知。

---

## 常用命令

所有子命令均支持全局 `--config <路径>` 与 `--json`。

| 命令 | 说明 |
| --- | --- |
| `frost status` | 查看磁盘压力、挂载状态、VFS 缓存占用、今日上传配额与累计冷存总量 |
| `frost doctor` | 诊断配置、`rclone`、远端、自建 OAuth `client_id`、挂载与 `launchd` 状态 |
| `frost scan [--rule <名>] [--auto-only]` | 只读扫描候选冷文件及跳过原因明细 |
| `frost plan [--rule <名>]` | 预览下一轮自动 `sweep` 的精确执行清单 |
| `frost freeze <路径>... [--dry-run]` | 手动冻结文件或目录（自动遵守 Git 安全屏障） |
| `frost thaw <路径>... [--pin 7d]` | 原子解冻回本地真实文件，默认锁定 7 天防被自动重冻 |
| `frost pin <路径> --for 30d` / `unpin` | 手动热锁或解锁文件/目录 |
| `frost sweep [--apply] [--max-size 100GiB] [--notify]` | 执行一轮自动策略（默认 dry-run；由 `~/.frost/frost.lock` 排他锁防并发） |
| `frost verify [--remote]` | 全量巡检账本中所有软链接与云端对象完整性 |
| `frost ledger [--filter <关键词>]` | 查询已冻结文件台账与活跃热锁 |
| `frost mount {up\|down\|status\|refresh}` | 管理 `rclone nfsmount` 挂载与手动刷新 VFS 缓存 |
| `frost config {init\|show\|validate}` | 初始化、查看或校验 YAML 配置 |
| `frost service {install\|uninstall\|status}` | 管理 `~/Library/LaunchAgents/` 下的 macOS 后台守护 |

---

## 开发与测试

```sh
make build    # 编译工作区
make lint     # rustfmt --check + clippy -D warnings
make test     # 运行全部单元测试与 mock rclone 状态机测试
make install  # Release 编译并原子安装至 ~/.local/bin/frost
make dist     # 打包 Apple Silicon 归档与 sha256 校验和
```

## 许可证

[MIT + NO CLAUDE (MITNC-1.0)](LICENSE)
