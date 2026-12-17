# Mirrovex

[![Windows / macOS USB Mirror](https://img.shields.io/badge/Windows%20%2F%20macOS-USB%20Mirror-F97316?style=flat-square)](#install)
[![Release](https://img.shields.io/github/v/release/Kryvanta/Mirrovex?style=flat-square)](https://github.com/Kryvanta/Mirrovex/releases)
[![License](https://img.shields.io/badge/License-AGPL--3.0-8B5CF6?style=flat-square)](LICENSE)

**Mirror and control an iPhone or Android phone from Windows or macOS.** Connect over USB or Wi-Fi for 60 fps mirroring, multi-touch, Gamepad, and Game mode.

[Tiếng Việt](README.vi.md) - [Kryvanta](https://github.com/Kryvanta)

> **Experimental.** iPhone mirroring requires **iOS 27+** with Developer Mode enabled (no jailbreak or phone-side app).

| Key mapping editor | USB mirroring |
| --- | --- |
| ![Mirrovex key mapping editor](docs/screenshots/key-editor.jpg) | ![Mirrovex 60 fps USB mirroring](docs/screenshots/gameplay.jpg) |

## Highlights

- 60 fps mirroring with hardware HEVC (iPhone + optional Android H.265) and H.264 decoding, plus RTCP Frame ACK/RCTL anti-smearing on iOS.
- USB and Wi-Fi for both iPhone and Android (built-in Android Wireless Debugging pairing and LAN mDNS discovery).
- Game mode with mouse look, `WASD` joystick, Xbox/PlayStation/Switch Pro gamepad support, aspect-aware anchor scaling, and JSON keymap profiles.
- Two-way clipboard sync (iPhone and Android), hardware buttons (`Lock`, `Vol+`, `Vol-`), PNG screenshots, MP4 recording, and drag-and-drop APK/file transfer.

## Requirements

- **iPhone**: iOS 27+, Developer Mode enabled, and Apple Devices (or iTunes) driver on Windows.
- **Android**: USB debugging enabled and `adb` on `PATH`.
- **Host**: macOS 14+ or Windows 10/11 (`ffmpeg` required for source builds; bundled in releases).

## Install

Download `Mirrovex-<version>-macos.zip` or `Mirrovex-<version>-windows-x64.zip` from [Releases](https://github.com/Kryvanta/Mirrovex/releases).

Build from source (stable Rust, edition 2024):

```bash
git clone https://github.com/Kryvanta/Mirrovex.git && cd Mirrovex
cargo run --release -p mirrovex
```

[AGPL-3.0](LICENSE) - Kryvanta
