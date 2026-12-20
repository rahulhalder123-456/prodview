#!/usr/bin/env sh
set -eu

REPO="${PRODVIEW_REPO:-}"
INSTALL_DIR="${PRODVIEW_INSTALL_DIR:-$HOME/.local/bin}"

if [ -z "$REPO" ]; then
  echo "Building prodview from source..."
  command -v cargo >/dev/null 2>&1 || { echo "error: cargo not found (install Rust from https://rustup.rs)" >&2; exit 1; }
  cargo install --path "$(dirname "$0")" --locked
  exit 0
fi

OS="$(uname -s)"
ARCH="$(uname -m)"
case "$OS-$ARCH" in
  Linux-x86_64)  ASSET="prodview-linux-x86_64.tar.gz" ;;
  Darwin-arm64)  ASSET="prodview-macos-arm64.tar.gz" ;;
  *) echo "error: unsupported prebuilt target $OS-$ARCH; install from source with cargo install --path ." >&2; exit 1 ;;
esac

BASE_URL="https://github.com/$REPO/releases/latest/download"
TMP="$(mktemp -d)"
trap 'rm -rf "$TMP"' EXIT

echo "Downloading $BASE_URL/$ASSET..."
curl -fsSL "$BASE_URL/$ASSET" -o "$TMP/$ASSET"
curl -fsSL "$BASE_URL/$ASSET.sha256" -o "$TMP/$ASSET.sha256"

EXPECTED="$(awk '{print $1}' "$TMP/$ASSET.sha256" | tr -d '\r' | tr '[:upper:]' '[:lower:]')"
if command -v sha256sum >/dev/null 2>&1; then
  ACTUAL="$(sha256sum "$TMP/$ASSET" | awk '{print $1}' | tr '[:upper:]' '[:lower:]')"
elif command -v shasum >/dev/null 2>&1; then
  ACTUAL="$(shasum -a 256 "$TMP/$ASSET" | awk '{print $1}' | tr '[:upper:]' '[:lower:]')"
else
  echo "error: sha256sum or shasum is required to verify download integrity" >&2
  exit 1
fi

if [ -z "$EXPECTED" ] || [ "$ACTUAL" != "$EXPECTED" ]; then
  echo "error: SHA-256 checksum mismatch for $ASSET (expected $EXPECTED, got $ACTUAL)" >&2
  exit 1
fi
echo "Verified SHA-256: $ACTUAL"

tar -xzf "$TMP/$ASSET" -C "$TMP"
mkdir -p "$INSTALL_DIR"
install -m 0755 "$TMP/prodview" "$INSTALL_DIR/prodview"
echo "Installed prodview to $INSTALL_DIR/prodview"
echo "Run 'prodview doctor' to verify Docker and ports."
