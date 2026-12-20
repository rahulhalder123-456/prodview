#!/usr/bin/env sh
set -eu
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
BIN="${1:-$ROOT/target/release/prodview}"
OUT_DIR="${2:-$ROOT/dist}"
mkdir -p "$OUT_DIR"
ASSET="prodview-linux-x86_64.tar.gz"
TMP="$(mktemp -d)"
trap 'rm -rf "$TMP"' EXIT
cp "$BIN" "$TMP/prodview"
cp "$ROOT/LICENSE" "$ROOT/README.md" "$TMP/"
tar -czf "$OUT_DIR/$ASSET" -C "$TMP" prodview LICENSE README.md
sha256sum "$OUT_DIR/$ASSET" | awk -v a="$ASSET" '{print $1 "  " a}' > "$OUT_DIR/$ASSET.sha256"
echo "Packaged $OUT_DIR/$ASSET ($(awk '{print $1}' "$OUT_DIR/$ASSET.sha256"))"
