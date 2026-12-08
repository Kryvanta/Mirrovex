# Mirrovex

[![Windows / macOS USB Mirror](https://img.shields.io/badge/Windows%20%2F%20macOS-USB%20Mirror-F97316?style=flat-square)](#cài-đặt)
[![Release](https://img.shields.io/github/v/release/Kryvanta/Mirrovex?style=flat-square)](https://github.com/Kryvanta/Mirrovex/releases)
[![License](https://img.shields.io/badge/License-AGPL--3.0-8B5CF6?style=flat-square)](LICENSE)

**Mirror và điều khiển iPhone hoặc Android từ Windows / macOS.** Kết nối qua USB (hoặc ADB Wi-Fi trên Android) với 60 fps mirroring, multi-touch và Game mode.

[English](README.md) - [Kryvanta](https://github.com/Kryvanta)

> **Thử nghiệm.** Mirror iPhone yêu cầu **iOS 27+** và bật Developer Mode (không cần jailbreak hay cài app trên iPhone).

| Key mapping editor | USB mirroring |
| --- | --- |
| ![Mirrovex key mapping editor](docs/screenshots/key-editor.jpg) | ![Mirrovex 60 fps USB mirroring](docs/screenshots/gameplay.jpg) |

## Tổng quan

- Mirror 60 fps với hardware decode HEVC (iPhone) và H.264 (Android).
- Game mode với mouse look, `WASD` joystick, multi-touch và JSON key mapping profiles.
- Chụp PNG, quay MP4, kéo thả cài APK / gửi file và Kryvanta Link USB port forwarding.

## Yêu cầu

- **iPhone**: iOS 27+, bật Developer Mode; Windows cần driver Apple Devices (hoặc iTunes).
- **Android**: bật USB debugging và có `adb` trong `PATH`.
- **Host**: macOS 14+ hoặc Windows 10/11 (cần `ffmpeg` khi build từ source; bản release đã đóng gói sẵn).

## Cài đặt

Tải `Mirrovex-<version>-macos.zip` hoặc `Mirrovex-<version>-windows-x64.zip` tại [Releases](https://github.com/Kryvanta/Mirrovex/releases).

Build từ source (Rust stable, edition 2024):

```bash
git clone https://github.com/Kryvanta/Mirrovex.git && cd Mirrovex
cargo run --release -p mirrovex
```

[AGPL-3.0](LICENSE) - Kryvanta
