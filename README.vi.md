# Mirrovex

[![Windows / macOS USB Mirror](https://img.shields.io/badge/Windows%20%2F%20macOS-USB%20Mirror-F97316?style=flat-square)](#cài-đặt)
[![Release](https://img.shields.io/github/v/release/Kryvanta/Mirrovex?style=flat-square)](https://github.com/Kryvanta/Mirrovex/releases)
[![License](https://img.shields.io/badge/License-AGPL--3.0-8B5CF6?style=flat-square)](LICENSE)

**Mirror và điều khiển iPhone hoặc Android từ Windows / macOS.** Kết nối qua USB hoặc Wi-Fi với 60 fps mirroring, đa điểm, tay cầm Gamepad và Game mode.

[English](README.md) - [Kryvanta](https://github.com/Kryvanta)

> **Thử nghiệm.** Mirror iPhone yêu cầu **iOS 27+** và bật Developer Mode (không cần jailbreak hay cài app trên iPhone).

| Key mapping editor | USB mirroring |
| --- | --- |
| ![Mirrovex key mapping editor](docs/screenshots/key-editor.jpg) | ![Mirrovex 60 fps USB mirroring](docs/screenshots/gameplay.jpg) |

## Tổng quan

- Mirror 60 fps với hardware decode HEVC (iPhone và tùy chọn H.265 Android) và H.264, kèm RTCP Frame ACK/RCTL chống vỡ hình trên iOS.
- Kết nối USB và Wi-Fi cho cả iPhone lẫn Android (tích hợp ghép nối Android Wireless Debugging và quét LAN mDNS trong app).
- Game mode với mouse look, `WASD` joystick, hỗ trợ tay cầm Xbox/PlayStation/Switch Pro, tự căn nút theo tỉ lệ màn hình và JSON keymap profiles.
- Đồng bộ clipboard 2 chiều (iPhone & Android), phím cứng (`Lock`, `Vol+`, `Vol-`), chụp PNG, quay MP4 và kéo thả cài APK / gửi file.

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
