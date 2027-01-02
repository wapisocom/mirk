#!/usr/bin/env bash
# Mirk installer for macOS / Linux.
#
# Pinned to a release tag and verified:
#   1. tries the prebuilt binary from the GitHub release and checks it against the
#      release's SHA256SUMS (a mismatch is fatal) and that it starts on this computer;
#   2. otherwise builds from the SAME tag with `cargo install --locked`.
# Rust is never installed without your explicit confirmation.
set -euo pipefail

REPO="wapisocom/mirk"
# Keep in sync with the workspace version in Cargo.toml (bumped at release time).
MIRK_VERSION="${MIRK_VERSION:-v0.12.0}"
# What sets up a server often starts scripts without HOME. Then `~` is the folder of the user.
if [ -z "${HOME:-}" ]; then
  unset HOME
  HOME=~
  export HOME
fi
# Root's programs belong where the whole computer finds them, and where SELinux lets a service start
# them.
if [ "$(id -u)" = 0 ]; then
  INSTALL_DIR="${MIRK_INSTALL_DIR:-/usr/local/bin}"
else
  INSTALL_DIR="${MIRK_INSTALL_DIR:-$HOME/.local/bin}"
fi
FROM_SOURCE=0
ASSUME_YES=0
WITH_SERVICE=0
WITH_WEB=0

usage() {
  cat <<USAGE
Usage: install.sh [options]

  --version <tag>   Release tag to install (default: ${MIRK_VERSION})
  --from-source     Skip the prebuilt binary and build with cargo
  --service         Linux with systemd: also run Mirk in the background and start it with
                    the computer (the same as 'mirk service install' afterwards)
  --web             Linux server: also open Mirk in any browser, at the address of this server
                    and with a password (the same as 'mirk web on' afterwards). Needs root
  --yes             Do not ask before installing Rust (rustup) when it is missing
  --help            Show this help

Environment: MIRK_VERSION, MIRK_INSTALL_DIR (default: ~/.local/bin, for root /usr/local/bin)
USAGE
}

while [ $# -gt 0 ]; do
  case "$1" in
    --version) MIRK_VERSION="${2:?--version needs a tag}"; shift 2 ;;
    --from-source) FROM_SOURCE=1; shift ;;
    --service) WITH_SERVICE=1; shift ;;
    --web) WITH_WEB=1; shift ;;
    --yes|-y) ASSUME_YES=1; shift ;;
    --help|-h) usage; exit 0 ;;
    *) echo "Unknown option: $1" >&2; usage >&2; exit 2 ;;
  esac
done

case "$MIRK_VERSION" in
  v[0-9]*) ;;
  *) echo "Version must be a release tag such as v0.12.0 (got: $MIRK_VERSION)" >&2; exit 2 ;;
esac

if [ "$WITH_WEB" = 1 ]; then
  if [ "$(uname -s)" != Linux ]; then
    echo "--web is for Linux servers. Here, install without it and start 'mirk'." >&2
    exit 2
  fi
  if [ "$(id -u)" != 0 ]; then
    echo "To open Mirk in the browser, an administrator has to set it up. Run:" >&2
    echo "    curl -fsSL https://raw.githubusercontent.com/${REPO}/${MIRK_VERSION}/scripts/install.sh | sudo bash -s -- --web" >&2
    echo "Mirk then works as root. Without that: install it without --web, then run 'mirk web on'." >&2
    exit 1
  fi
  # Two of them with one address: after the next start of the computer, only one would run.
  if [ -n "${SUDO_USER:-}" ] && [ "$SUDO_USER" != root ]; then
    THEIRS="$(getent passwd "$SUDO_USER" 2>/dev/null | cut -d: -f6 || true)"
    if [ -n "$THEIRS" ] && [ -f "$THEIRS/.config/systemd/user/mirk.service" ]; then
      echo "Mirk runs in the background here already, as ${SUDO_USER}. To open that one, without sudo:" >&2
      echo "    mirk web on" >&2
      echo "To use one of root instead, run 'mirk service remove' as ${SUDO_USER} first." >&2
      exit 1
    fi
  fi
fi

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
  # It can be there and still not open, when nobody sits at a terminal.
  if { : >/dev/tty; } 2>/dev/null; then
    printf '%s [y/N] ' "$1" >/dev/tty
    read -r answer </dev/tty || return 1
    case "$answer" in y|Y|yes|YES) return 0 ;; esac
  fi
  return 1
}

case "$(uname -s)-$(uname -m)" in
  Linux-x86_64)                TARGET="x86_64-unknown-linux-gnu" ;;
  Linux-aarch64 | Linux-arm64) TARGET="aarch64-unknown-linux-gnu" ;;
  Darwin-arm64)                TARGET="aarch64-apple-darwin" ;;
  *)                           TARGET="" ;;
esac
# The installed program.
BIN=""

WORK="$(mktemp -d)"
NEW=""
trap 'rm -rf "$WORK"; [ -z "$NEW" ] || rm -f "$NEW"' EXIT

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
  # It is tried next to its place first: a Mirk that works is never replaced by one that does not.
  NEW="$INSTALL_DIR/.mirk-new.$$"
  if ! mkdir -p "$INSTALL_DIR" || ! install -m 0755 "$WORK/$asset" "$NEW"; then
    echo "Cannot write to ${INSTALL_DIR}. Choose another folder with MIRK_INSTALL_DIR." >&2
    exit 1
  fi
  local said
  if ! said="$("$NEW" --version 2>&1)"; then
    rm -f "$NEW"
    echo "==> The prebuilt program does not start on this computer:"
    printf '%s\n' "$said" | head -n 3 | sed 's/^/    /'
    case "$said" in
      *GLIBC_*)
        echo "    Since v0.11.1 it needs glibc 2.28 or newer (Ubuntu 20.04, Debian 10, RHEL 8 or later)."
        echo "    Here: $(getconf GNU_LIBC_VERSION 2>/dev/null || echo 'no glibc')"
        ;;
      *"ermission denied"*)
        echo "Programs may not run in ${INSTALL_DIR}. Choose another folder with MIRK_INSTALL_DIR." >&2
        exit 1
        ;;
    esac
    echo "==> Falling back to a source build."
    return 1
  fi
  mv -f "$NEW" "$INSTALL_DIR/mirk" || exit 1
  BIN="$INSTALL_DIR/mirk"
  echo "==> Installed to $BIN ($said)"
  echo "    (For provenance, you can also run: gh attestation verify $BIN --repo ${REPO})"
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
  BIN="${CARGO_INSTALL_ROOT:-${CARGO_HOME:-$HOME/.cargo}}/bin/mirk"
}

# The Mirk from before, and whether it runs in the background.
OLD="$(command -v mirk || echo "$INSTALL_DIR/mirk")"
HAD_SERVICE=0
if [ -x "$OLD" ] && "$OLD" service status >/dev/null 2>&1; then HAD_SERVICE=1; fi

if [ "$FROM_SOURCE" = 0 ] && [ -n "$TARGET" ]; then
  install_prebuilt || install_from_source
else
  install_from_source
fi

# Before v0.11.1, root got Mirk in a folder of their own. Two versions would be in each other's way.
OWN="$HOME/.local/bin/mirk"
if [ "$BIN" = /usr/local/bin/mirk ] && [ -O "$OWN" ] && [ ! "$OWN" -ef "$BIN" ]; then
  ln -sf "$BIN" "$OWN"
  echo "==> $OWN was the version before. It now leads to $BIN."
fi

echo ""
echo "Mirk ${MIRK_VERSION} installed."
# How to call it from here: by its name only if that is this one.
CALL="$BIN"
FOLDER="$(dirname "$BIN")"
FOUND="$(command -v mirk || true)"
if [ -n "$FOUND" ] && [ "$FOUND" -ef "$BIN" ]; then
  CALL=mirk
elif [ -n "$FOUND" ]; then
  echo "Note: 'mirk' alone starts another one, $FOUND. Remove that one, or put $FOLDER first in your PATH."
elif [ "$(uname -s)" = Linux ] && [ "$BIN" = "$OWN" ]; then
  echo "Note: 'mirk' is not on your PATH yet. Sign in again, or run:"
  echo "    export PATH=\"$FOLDER:\$PATH\""
else
  echo "Note: 'mirk' is not on your PATH yet. Run this, and add it to ~/.profile (macOS: ~/.zprofile):"
  echo "    export PATH=\"$FOLDER:\$PATH\""
fi

if [ "$WITH_WEB" = 1 ] && ! "$BIN" web --help >/dev/null 2>&1; then
  echo "${MIRK_VERSION} has no page for the browser (--web). v0.12.0 and later have one." >&2
  exit 1
fi
if [ "$WITH_WEB" = 1 ]; then
  # The Mirk from before goes on running until it is told.
  if [ "$HAD_SERVICE" = 1 ]; then "$BIN" service restart; fi
  "$BIN" web on
elif ! "$BIN" service --help >/dev/null 2>&1; then
  # A version before v0.11.1.
  if [ "$HAD_SERVICE" = 1 ]; then
    user=" --user"
    [ "$(id -u)" != 0 ] || user=""
    echo "The newer Mirk still runs in the background, and ${MIRK_VERSION} has no command for that. To end it:"
    echo "    systemctl$user disable --now mirk"
  fi
  if [ "$WITH_SERVICE" = 1 ]; then
    echo "${MIRK_VERSION} cannot run in the background by itself (--service). v0.11.1 and later can." >&2
    exit 1
  fi
  echo "Run it with:"
  echo "    $CALL"
elif [ "$WITH_SERVICE" = 1 ]; then
  echo ""
  "$BIN" service install
elif [ "$HAD_SERVICE" = 1 ]; then
  echo "The Mirk in the background is still the one from before. When no chat is working, run:"
  echo "    $CALL service restart"
else
  echo "Run it with:"
  echo "    $CALL"
  if [ "$(uname -s)" = Linux ]; then
    echo "On a server, this opens it in any browser and on the phone, with a password:"
    echo "    $CALL web on"
    echo "Or only keep it running, and open it through ssh:"
    echo "    $CALL service install"
  fi
fi
