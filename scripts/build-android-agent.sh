#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "$0")/.." && pwd)"
SDK_DIR="${ANDROID_HOME:-${ANDROID_SDK_ROOT:-$HOME/Library/Android/sdk}}"

if [[ ! -d "$SDK_DIR" ]]; then
  echo "Android SDK not found. Set ANDROID_HOME or ANDROID_SDK_ROOT." >&2
  exit 1
fi

PLATFORM_DIR="$(ls -d "$SDK_DIR"/platforms/android-* 2>/dev/null | sort -V | tail -n 1 || true)"
BUILD_TOOLS_DIR="$(ls -d "$SDK_DIR"/build-tools/* 2>/dev/null | sort -V | tail -n 1 || true)"

if [[ -z "$PLATFORM_DIR" || ! -f "$PLATFORM_DIR/android.jar" ]]; then
  echo "No android.jar found under $SDK_DIR/platforms" >&2
  exit 1
fi
if [[ -z "$BUILD_TOOLS_DIR" || ! -x "$BUILD_TOOLS_DIR/d8" ]]; then
  echo "No d8 tool found under $SDK_DIR/build-tools" >&2
  exit 1
fi

TMP_DIR="$(mktemp -d)"
trap 'rm -rf "$TMP_DIR"' EXIT

mkdir -p "$TMP_DIR/classes"
javac -source 11 -target 11 \
  -classpath "$PLATFORM_DIR/android.jar" \
  -d "$TMP_DIR/classes" \
  "$ROOT_DIR/android-agent/src/dev/kryvanta/mirrovex/Agent.java"

"$BUILD_TOOLS_DIR/d8" \
  --min-api 26 \
  --lib "$PLATFORM_DIR/android.jar" \
  --output "$ROOT_DIR/app/assets/mirrovex-agent.jar" \
  "$TMP_DIR"/classes/dev/kryvanta/mirrovex/*.class

echo "Built $ROOT_DIR/app/assets/mirrovex-agent.jar"
