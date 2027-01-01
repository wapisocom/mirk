#!/usr/bin/env bash
# Mirk installer for macOS / Linux.
#
# Pinned to a release tag and verified:
#   1. tries the prebuilt binary from the GitHub release and checks it against the
#      release's SHA256SUMS (a mismatch is fatal);
#   2. otherwise builds from the SAME tag with `cargo install --locked`.
# Rust is never installed without your explicit confirmation.
set -euo pipefail

REPO="wapisocom/mirk"
# Keep in sync with the workspace version in Cargo.toml (bumped at release time).
MIRK_VERSION="${MIRK_VERSION:-v0.10.0}"
INSTALL_DIR="${MIRK_INSTALL_DIR:-$HOME/.local/bin}"
FROM_SOURCE=0
ASSUME_YES=0

usage() {
  cat <<USAGE
Usage: install.sh [options]

  --version <tag>   Release tag to install (default: ${MIRK_VERSION})
  --from-source     Skip the prebuilt binary and build with cargo
  --yes             Do not ask before installing Rust (rustup) when it is missing
  --help            Show this help

Environment: MIRK_VERSION, MIRK_INSTALL_DIR (default: ~/.local/bin)
USAGE
}

while [ $# -gt 0 ]; do
  case "$1" in
    --version) MIRK_VERSION="${2:?--version needs a tag}"; shift 2 ;;
    --from-source) FROM_SOURCE=1; shift ;;
    --yes|-y) ASSUME_YES=1; shift ;;
    --help|-h) usage; exit 0 ;;
    *) echo "Unknown option: $1" >&2; usage >&2; exit 2 ;;
  esac
done

case "$MIRK_VERSION" in
  v[0-9]*) ;;
  *) echo "Version must be a release tag such as v0.10.0 (got: $MIRK_VERSION)" >&2; exit 2 ;;
esac

echo "==> Installing Mirk ${MIRK_VERSION} (macOS / Linux)"

need() { command -v "$1" >/dev/null 2>&1 || { echo "Missing required tool: $1" >&2; exit 1; }; }
need curl

sha256_of() {
  if command -v sha256sum >/dev/null 2>&1; then sha256sum "$1" | cut -d' ' -f1
  elif command -v shasum >/dev/null 2>&1; then shasum -a 256 "$1" | cut -d' ' -f1
  else echo "No sha256sum/shasum available to verify downloads" >&2; exit 1; fi
}

confirm() {
  [ "$ASSUME_YES" = 1 ] && return 0
  if [ -r /dev/tty ]; then
    printf '%s [y/N] ' "$1" >/dev/tty
    read -r answer </dev/tty || return 1
    case "$answer" in y|Y|yes|YES) return 0 ;; esac
  fi
  return 1
}

case "$(uname -s)-$(uname -m)" in
  Linux-x86_64)  TARGET="x86_64-unknown-linux-gnu" ;;
  Darwin-arm64)  TARGET="aarch64-apple-darwin" ;;
  *)             TARGET="" ;;
esac

WORK="$(mktemp -d)"
trap 'rm -rf "$WORK"' EXIT

install_prebuilt() {
  local base="https://github.com/${REPO}/releases/download/${MIRK_VERSION}"
  local asset="mirk-${TARGET}"
  echo "==> Downloading ${asset}"
  if ! curl --proto '=https' --tlsv1.2 -fsSL -o "$WORK/$asset" "${base}/${asset}" \
     || ! curl --proto '=https' --tlsv1.2 -fsSL -o "$WORK/SHA256SUMS" "${base}/SHA256SUMS"; then
    echo "==> No prebuilt release found for ${MIRK_VERSION}; falling back to a source build."
    return 1
  fi
  local expected actual
  expected="$(awk -v a="$asset" '$2 == a || $2 == "*" a { print $1 }' "$WORK/SHA256SUMS")"
  if [ -z "$expected" ]; then
    echo "SHA256SUMS has no entry for ${asset}; refusing to install." >&2
    exit 1
  fi
  actual="$(sha256_of "$WORK/$asset")"
  if [ "$expected" != "$actual" ]; then
    echo "Checksum mismatch for ${asset} (expected ${expected}, got ${actual}). Aborting." >&2
    exit 1
  fi
  echo "==> Checksum OK"
  mkdir -p "$INSTALL_DIR"
  install -m 0755 "$WORK/$asset" "$INSTALL_DIR/mirk"
  echo "==> Installed to $INSTALL_DIR/mirk"
  echo "    (For provenance, you can also run: gh attestation verify $INSTALL_DIR/mirk --repo ${REPO})"
}

install_rustup() {
  local triple
  case "$(uname -s)-$(uname -m)" in
    Linux-x86_64)  triple="x86_64-unknown-linux-gnu" ;;
    Linux-aarch64) triple="aarch64-unknown-linux-gnu" ;;
    Darwin-arm64)  triple="aarch64-apple-darwin" ;;
    Darwin-x86_64) triple="x86_64-apple-darwin" ;;
    *) echo "Unsupported platform for automatic Rust install. See https://rustup.rs" >&2; exit 1 ;;
  esac
  local url="https://static.rust-lang.org/rustup/dist/${triple}/rustup-init"
  curl --proto '=https' --tlsv1.2 -fsSL -o "$WORK/rustup-init" "$url"
  curl --proto '=https' --tlsv1.2 -fsSL -o "$WORK/rustup-init.sha256" "${url}.sha256"
  local expected actual
  expected="$(cut -d' ' -f1 "$WORK/rustup-init.sha256")"
  actual="$(sha256_of "$WORK/rustup-init")"
  if [ "$expected" != "$actual" ]; then
    echo "rustup-init checksum mismatch. Aborting." >&2
    exit 1
  fi
  chmod +x "$WORK/rustup-init"
  if [ "$ASSUME_YES" = 1 ]; then
    "$WORK/rustup-init" -y --profile minimal
  else
    "$WORK/rustup-init" --profile minimal </dev/tty
  fi
  # shellcheck disable=SC1091
  . "$HOME/.cargo/env"
}

install_from_source() {
  if ! command -v cargo >/dev/null 2>&1; then
    echo "==> Rust (cargo) was not found."
    if ! confirm "Install Rust via rustup (checksum-verified) now?"; then
      echo "Install Rust from https://rustup.rs (or re-run with --yes), then run this script again." >&2
      exit 1
    fi
    install_rustup
  fi
  if ! command -v cc >/dev/null 2>&1; then
    echo "Warning: no C compiler/linker (cc) found. Install build-essential (Linux) or Xcode CLT (macOS)." >&2
  fi
  echo "==> Building Mirk ${MIRK_VERSION} from source (locked dependencies)"
  cargo install --locked --force --git "https://github.com/${REPO}.git" --tag "${MIRK_VERSION}" mirk-cli
}

if [ "$FROM_SOURCE" = 0 ] && [ -n "$TARGET" ]; then
  install_prebuilt || install_from_source
else
  install_from_source
fi

if ! command -v mirk >/dev/null 2>&1; then
  echo ""
  echo "Note: 'mirk' is not on your PATH yet. Add the install directory to PATH, e.g.:"
  echo "    export PATH=\"$INSTALL_DIR:\$HOME/.cargo/bin:\$PATH\""
fi

echo ""
echo "Mirk ${MIRK_VERSION} installed. Run it with:"
echo "    mirk"
