#!/usr/bin/env bash
# Make Ultty.app, the macOS app with its icon, from a built `ultty` binary.
#
# Usage: scripts/macos-app-bundle.sh BINARY OUT_DIR
#
# Writes OUT_DIR/Ultty.app, replacing one made before. On macOS the app is
# signed ad hoc: enough to run on the Mac it is copied to once the download
# quarantine is removed, not a Developer ID signature.
set -euo pipefail

if [ $# -ne 2 ]; then
  echo "usage: $0 BINARY OUT_DIR" >&2
  exit 2
fi
binary="$1"
app="$2/Ultty.app"
root="$(cd "$(dirname "$0")/.." && pwd)"
version="$(sed -n 's/^version = "\(.*\)"/\1/p' "$root/Cargo.toml" | head -n1)"
[ -n "$version" ] || { echo "no version in Cargo.toml" >&2; exit 1; }
[ -f "$binary" ] || { echo "no binary at $binary" >&2; exit 1; }

rm -rf "$app"
mkdir -p "$app/Contents/MacOS" "$app/Contents/Resources"
install -m 755 "$binary" "$app/Contents/MacOS/ultty"
install -m 644 "$root/dist/macos/ultty.icns" "$app/Contents/Resources/ultty.icns"
sed "s/@VERSION@/$version/g" "$root/dist/macos/Info.plist" >"$app/Contents/Info.plist"

if command -v codesign >/dev/null 2>&1; then
  plutil -lint "$app/Contents/Info.plist"
  codesign --force --sign - "$app"
  codesign --verify --strict "$app"
fi
echo "made $app"
