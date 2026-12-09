#!/usr/bin/env bash
# Build target/Mirrovex.app around the release binary (unsigned, for local use).
set -euo pipefail
cd "$(dirname "$0")/.."
cargo build --release -p mirrovex --locked
APP=target/Mirrovex.app
rm -rf "$APP"
mkdir -p "$APP/Contents/MacOS" "$APP/Contents/Resources"
cp target/release/mirrovex "$APP/Contents/MacOS/mirrovex"
ARCH=$(uname -m)
case "$ARCH" in
  arm64) FF_ARCH=arm64 ;;
  x86_64) FF_ARCH=x64 ;;
  *) FF_ARCH="" ;;
esac
if [ -n "$FF_ARCH" ]; then
  CACHE_DIR="target/vendor-ffmpeg"
  CACHE_BIN="$CACHE_DIR/ffmpeg-darwin-$FF_ARCH"
  mkdir -p "$CACHE_DIR"
  if [ ! -x "$CACHE_BIN" ]; then
    FF_URL="https://github.com/eugeneware/ffmpeg-static/releases/download/b6.1.1/ffmpeg-darwin-${FF_ARCH}.gz"
    echo "fetching static ffmpeg ($FF_ARCH)..."
    GZ_TMP="$CACHE_BIN.gz.tmp"
    BIN_TMP="$CACHE_BIN.tmp"
    if curl -fsSL "$FF_URL" -o "$GZ_TMP" && gzip -dc "$GZ_TMP" > "$BIN_TMP"; then
      chmod +x "$BIN_TMP"
      mv "$BIN_TMP" "$CACHE_BIN"
    else
      echo "warning: could not fetch bundled ffmpeg; relying on Homebrew/PATH" >&2
    fi
    rm -f "$GZ_TMP" "$BIN_TMP"
  fi
  if [ -x "$CACHE_BIN" ]; then
    cp "$CACHE_BIN" "$APP/Contents/MacOS/ffmpeg"
    chmod +x "$APP/Contents/MacOS/ffmpeg"
  fi
fi
ICONSET_DIR=$(mktemp -d)
trap 'rm -rf "$ICONSET_DIR"' EXIT
ICONSET="$ICONSET_DIR/Mirrovex.iconset"
mkdir -p "$ICONSET"
for s in 16 32 128 256; do
  sips -z $s $s app/assets/icon.png --out "$ICONSET/icon_${s}x${s}.png" >/dev/null
  sips -z $((s * 2)) $((s * 2)) app/assets/icon.png --out "$ICONSET/icon_${s}x${s}@2x.png" >/dev/null
done
iconutil -c icns "$ICONSET" -o "$APP/Contents/Resources/Mirrovex.icns"
CARGO_VERSION=$(sed -nE 's/^version = "([^"]+)".*/\1/p' Cargo.toml | head -n 1)
VERSION=${VERSION:-${CARGO_VERSION:-0.3.3}}
BUILD_NUMBER=${BUILD_NUMBER:-1}
cat > "$APP/Contents/Info.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleIdentifier</key><string>dev.kryvanta.mirrovex</string>
  <key>CFBundleName</key><string>Mirrovex</string>
  <key>CFBundleDisplayName</key><string>Mirrovex</string>
  <key>CFBundleExecutable</key><string>mirrovex</string>
  <key>CFBundleIconFile</key><string>Mirrovex</string>
  <key>CFBundlePackageType</key><string>APPL</string>
  <key>CFBundleShortVersionString</key><string>${VERSION}</string>
  <key>CFBundleVersion</key><string>${BUILD_NUMBER}</string>
  <key>LSMinimumSystemVersion</key><string>14.0</string>
  <key>NSHighResolutionCapable</key><true/>
</dict>
</plist>
PLIST
codesign --force --deep --sign - "$APP" >/dev/null 2>&1 || true
echo "built $APP"
