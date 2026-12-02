#!/usr/bin/env bash
# Build target/Mirrovex.app around the release binary (unsigned, for local use).
set -euo pipefail
cd "$(dirname "$0")/.."
cargo build --release -p mirrovex
APP=target/Mirrovex.app
rm -rf "$APP"
mkdir -p "$APP/Contents/MacOS"
cp target/release/mirrovex "$APP/Contents/MacOS/mirrovex"
cat > "$APP/Contents/Info.plist" <<'PLIST'
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleIdentifier</key><string>dev.kryvanta.mirrovex</string>
  <key>CFBundleName</key><string>Mirrovex</string>
  <key>CFBundleDisplayName</key><string>Mirrovex</string>
  <key>CFBundleExecutable</key><string>mirrovex</string>
  <key>CFBundlePackageType</key><string>APPL</string>
  <key>CFBundleShortVersionString</key><string>0.1.0</string>
  <key>CFBundleVersion</key><string>1</string>
  <key>LSMinimumSystemVersion</key><string>14.0</string>
  <key>NSHighResolutionCapable</key><true/>
</dict>
</plist>
PLIST
echo "built $APP"
