#!/usr/bin/env bash
# Cross-compile Mirrovex for Windows x86_64 from macOS and zip it for testing.
# Needs: rustup target add x86_64-pc-windows-gnu; brew install mingw-w64
set -euo pipefail
cd "$(dirname "$0")/.."
export PATH="$HOME/.cargo/bin:$PATH"
export RUSTC="$(rustup which rustc)"
export CARGO_TARGET_X86_64_PC_WINDOWS_GNU_LINKER=x86_64-w64-mingw32-gcc
export CC_x86_64_pc_windows_gnu=x86_64-w64-mingw32-gcc
export AR_x86_64_pc_windows_gnu=x86_64-w64-mingw32-ar
"$(rustup which cargo)" build --release --target x86_64-pc-windows-gnu -p mirrovex

VERSION=$(grep -m1 '^version' Cargo.toml | cut -d'"' -f2)
OUT=target/dist/Mirrovex-$VERSION-windows-x64
rm -rf "$OUT" "$OUT.zip"
mkdir -p "$OUT/profiles"
x86_64-w64-mingw32-strip -o "$OUT/mirrovex.exe" target/x86_64-pc-windows-gnu/release/mirrovex.exe
cp profiles/*.json "$OUT/profiles/"
cp README.md README.vi.md LICENSE "$OUT/"
(cd target/dist && zip -qr "$(basename "$OUT").zip" "$(basename "$OUT")")
ls -lh "$OUT.zip"
