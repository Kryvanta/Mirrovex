#!/usr/bin/env bash
# Compile and dex android-agent into app/assets/mirrovex-agent.jar.
set -euo pipefail

cd "$(dirname "$0")/.."

find_javac() {
  local candidates=()
  if [ -n "${JAVA_HOME:-}" ]; then
    candidates+=("$JAVA_HOME/bin/javac")
  fi
  candidates+=(
    "/opt/homebrew/opt/openjdk@21/bin/javac"
    "/opt/homebrew/opt/openjdk@17/bin/javac"
    "/opt/homebrew/opt/openjdk/bin/javac"
    "/usr/local/opt/openjdk@21/bin/javac"
    "/usr/local/opt/openjdk@17/bin/javac"
    "$(command -v javac || true)"
  )
  for c in "${candidates[@]}"; do
    if [ -n "$c" ] && [ -x "$c" ] && "$c" -version >/dev/null 2>&1; then
      echo "$c"
      return 0
    fi
  done
  return 1
}

find_sdk_root() {
  for d in "${ANDROID_HOME:-}" "${ANDROID_SDK_ROOT:-}" "$HOME/Library/Android/sdk" "$HOME/Android/Sdk"; do
    if [ -n "$d" ] && [ -d "$d/platforms" ]; then
      echo "$d"
      return 0
    fi
  done
  return 1
}

JAVAC=$(find_javac) || {
  echo "error: working javac not found (install JDK 17+ or set JAVA_HOME)" >&2
  exit 1
}
SDK=$(find_sdk_root) || {
  echo "error: Android SDK not found (set ANDROID_HOME or ANDROID_SDK_ROOT)" >&2
  exit 1
}

ANDROID_JAR=$(ls -1 "$SDK"/platforms/android-*/android.jar 2>/dev/null | sort -V | tail -n 1)
if [ -z "$ANDROID_JAR" ] || [ ! -f "$ANDROID_JAR" ]; then
  echo "error: android.jar not found under $SDK/platforms" >&2
  exit 1
fi

D8_BIN=$(ls -1 "$SDK"/build-tools/*/d8 2>/dev/null | sort -V | tail -n 1 || true)
if [ -z "$D8_BIN" ]; then
  D8_BIN=$(command -v d8 || true)
fi
if [ -z "$D8_BIN" ] || [ ! -x "$D8_BIN" ]; then
  echo "error: d8 not found in Android build-tools or PATH" >&2
  exit 1
fi

JAVA_BIN_DIR=$(dirname "$JAVAC")
export PATH="$JAVA_BIN_DIR:$PATH"
if [ -z "${JAVA_HOME:-}" ]; then
  export JAVA_HOME="$(cd "$JAVA_BIN_DIR/.." && pwd)"
fi

TMP_DIR=$(mktemp -d)
trap 'rm -rf "$TMP_DIR"' EXIT

mkdir -p "$TMP_DIR/classes" app/assets
"$JAVAC" \
  --release 11 \
  -encoding UTF-8 \
  -cp "$ANDROID_JAR" \
  -d "$TMP_DIR/classes" \
  android-agent/src/dev/kryvanta/mirrovex/Agent.java

CLASS_FILES=()
while IFS= read -r -d '' f; do
  CLASS_FILES+=("$f")
done < <(find "$TMP_DIR/classes" -name '*.class' -print0)

"$D8_BIN" \
  --min-api 29 \
  --lib "$ANDROID_JAR" \
  --output app/assets/mirrovex-agent.jar \
  "${CLASS_FILES[@]}"

if [ ! -s app/assets/mirrovex-agent.jar ]; then
  echo "error: produced empty app/assets/mirrovex-agent.jar" >&2
  exit 1
fi

ls -lh app/assets/mirrovex-agent.jar
