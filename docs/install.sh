#!/usr/bin/env sh
set -eu

REPO="tyrchen/frost"
PREFIX="${PREFIX:-$HOME/.local}"
BIN_DIR="$PREFIX/bin"

log() {
  printf '[frost-install] %s\n' "$*"
}

die() {
  printf '[frost-install] error: %s\n' "$*" >&2
  exit 1
}

OS="$(uname -s)"
ARCH="$(uname -m)"
[ "$OS" = "Darwin" ] || die "frost currently targets macOS (detected: $OS)"

mkdir -p "$BIN_DIR"

# Prefer prebuilt arm64 GitHub Release when available; fall back to cargo source build.
install_from_release() {
  [ "$ARCH" = "arm64" ] || return 1
  TAG="$(curl -fsSL "https://api.github.com/repos/$REPO/releases/latest" 2>/dev/null \
    | sed -n 's/.*"tag_name"[[:space:]]*:[[:space:]]*"\([^"]*\)".*/\1/p' | head -n 1)"
  [ -n "$TAG" ] || return 1

  VER="${TAG#v}"
  ARCHIVE="frost-v${VER}-aarch64-apple-darwin"
  BASE="https://github.com/$REPO/releases/download/$TAG"
  TMP="$(mktemp -d)"
  trap 'rm -rf "$TMP"' EXIT

  log "downloading $ARCHIVE ($TAG)..."
  curl -fsSL "$BASE/$ARCHIVE.tar.gz" -o "$TMP/$ARCHIVE.tar.gz" || return 1
  curl -fsSL "$BASE/$ARCHIVE.tar.gz.sha256" -o "$TMP/$ARCHIVE.tar.gz.sha256" || return 1
  (cd "$TMP" && shasum -a 256 -c "$ARCHIVE.tar.gz.sha256") || return 1
  tar -xzf "$TMP/$ARCHIVE.tar.gz" -C "$TMP" || return 1
  install -m 755 "$TMP/$ARCHIVE/bin/frost" "$BIN_DIR/.frost.new"
  mv -f "$BIN_DIR/.frost.new" "$BIN_DIR/frost"
  return 0
}

install_from_source() {
  command -v cargo >/dev/null 2>&1 || die "cargo not found and no prebuilt release available; install Rust from https://rustup.rs"
  command -v git >/dev/null 2>&1 || die "git is required to build from source"
  TMP="$(mktemp -d)"
  trap 'rm -rf "$TMP"' EXIT
  log "building frost from source..."
  git clone --depth 1 "https://github.com/$REPO.git" "$TMP/frost"
  (cd "$TMP/frost" && make install PREFIX="$PREFIX")
}

if install_from_release; then
  log "installed prebuilt binary to $BIN_DIR/frost"
else
  install_from_source
  log "installed built binary to $BIN_DIR/frost"
fi

log "next steps:"
log "  1. Ensure $BIN_DIR is in your PATH"
log "  2. brew install rclone && rclone config create gdrive drive scope drive"
log "  3. frost config init && frost service install && frost doctor"
