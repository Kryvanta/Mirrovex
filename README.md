# Mirrovex

[![Windows / macOS USB Mirror](https://img.shields.io/badge/Windows%20%2F%20macOS-USB%20Mirror-F97316?style=flat-square)](#install)
[![Release](https://img.shields.io/github/v/release/Kryvanta/Mirrovex?style=flat-square)](https://github.com/Kryvanta/Mirrovex/releases)
[![License](https://img.shields.io/badge/License-AGPL--3.0-8B5CF6?style=flat-square)](LICENSE)

**Mirror and control an iPhone or Android phone from Windows or macOS.** Connect by USB (or optional ADB Wi-Fi for Android) and choose the device type in Settings. Both iPhone and Android Engine 2.0 support 60 fps mirroring, 5-finger multi-touch, and Game mode.

[Tiếng Việt](README.vi.md) - Developed by [Kryvanta](https://github.com/Kryvanta) - See also: [iDesk](https://github.com/Kryvanta/iDesk), [Olyvexis](https://github.com/Kryvanta/Olyvexis), [Trilith](https://github.com/Kryvanta/Trilith)

> **Experimental.** Mirrovex needs **iOS 27+** with Developer Mode on for iPhone mirroring. It uses the screen and touch services iOS 27 provides over USB, so nothing is installed on the iPhone and no jailbreak is needed. Tested with an iPhone 16 Pro on macOS; Windows builds are still being tested.

| Key mapping editor | USB mirroring |
| --- | --- |
| ![Mirrovex key mapping editor over live game](docs/screenshots/key-editor.jpg) | ![Mirrovex 60 fps iPhone USB mirroring](docs/screenshots/gameplay.jpg) |

## Features

- **Mirroring**: HEVC stream (iPhone) or H.264 MediaCodec stream (Android Engine 2.0) at up to 60 fps, hardware-decoded (VideoToolbox / D3D11VA), Fast / Low / Medium / Native quality presets, follows the phone's rotation and foldable screen changes. Fast favors speed; Low and Medium use a sharper downscaling filter.
- **Touch & navigation**: click, drag and swipe on the picture; up to 5 touches at once; real Home button on iPhone and Back / Home / Recents buttons on Android.
- **Game mode**: locks the mouse to the window. The mouse turns the camera, `WASD` drives the joystick, and keys and mouse buttons press on-screen buttons. Supports ADS / Scope sensitivity scaling (`ads_key`, `ads_scale`) that can share a key with your Scope button.
- **Key mapping editor & profiles**: click an empty spot to add a button and press its key, drag to move, set joystick, camera, and ADS key/scale. Profiles are plain JSON and can be opened, exported, duplicated, or deleted in Settings.
- **Macros**: in the key mapping editor, choose **+ Macro**, bind a key, then add up to 32 taps. Each step has X/Y coordinates and a delay after the previous tap is released (ms). A macro runs once per key press.
- **Capture, Link & updates**: save PNG screenshots (**Shot**) and zero-reencode MP4 screen recordings (**Rec**) into `Pictures/Mirrovex`, forward Olyvexis over USB with one click (**Settings > Kryvanta Link**), copy diagnostics, and check GitHub Releases directly from **Settings > Updates**.

## Quick start (iPhone)

1. Turn on **Developer Mode** on your iPhone (`Settings > Privacy & Security > Developer Mode`) and restart if prompted.
2. Connect the iPhone by USB, unlock it, and tap **Trust**.
3. Keep internet on for the first launch so Mirrovex can fetch and sign Apple's Developer Disk Image (DDI). On Windows, install **Apple Devices** (or iTunes) for the USB driver.
4. Press `` ` `` to toggle **Game mode**, or click **Edit keys** to customize buttons, joystick, camera, and macros.

## Requirements

| Platform | You need |
| --- | --- |
| iPhone | iOS 27+, **Developer Mode** on, trust this computer, internet on first run to fetch and sign the Developer Disk Image (cached in `%APPDATA%\Mirrovex\ddi` on Windows or `~/Library/Application Support/Mirrovex/ddi` on macOS; no Mac or Xcode required) |
| Android | USB debugging enabled and authorized, Android Platform Tools (`adb`) on `PATH` |
| macOS | macOS 14+ (`Mirrovex.app` bundles `ffmpeg`; building from source uses `/opt/homebrew/bin/ffmpeg` via `brew install ffmpeg`) |
| Windows | Windows 10/11, the **Apple Devices** app (or iTunes) for the USB driver (`ffmpeg.exe` is bundled in release zips) |

## Controls

New installs open with English controls. Choose **Settings > Language / Ngôn ngữ** to switch between English and Vietnamese. Existing saved settings keep Vietnamese until changed.

For Android, choose **Android** in Settings. Android Engine 2.0 pushes a small rootless DEX agent (`mirrovex-agent.jar`) over ADB (`app_process` + `adb forward`) with nothing permanently installed, enabling 60 fps H.264 mirroring, auto-rotation, 5-finger multi-touch, Game mode, and Back / Home / Recents buttons. You can optionally enable **Allow ADB over Wi-Fi**, **Prefer Root (su) for Agent & Wi-Fi ADB** (auto-falls back to shell `uid=2000` on startup errors), and **Enable Wi-Fi ADB** in Settings. If an unusual ROM rejects the agent, Mirrovex automatically falls back to legacy ADB `screenrecord` and one-finger `input`.

If no picture appears, unlock the phone and check the USB cable. On iPhone, tap **Trust** and confirm Developer Mode; on Windows, check the Apple USB driver. On Android, allow USB debugging and verify that `adb devices` lists an authorized device. If Mirrovex reports a missing decoder, install `ffmpeg` for source builds or use a packaged release that includes it.

| Key | Does |
| --- | --- |
| Click / drag on the picture | Tap / swipe |
| `` ` `` | Game mode on / off |
| `Esc` | Leave game mode |
| `F1` | Show key positions |
| `R` | Rotate the picture |
| `H` | Home |

Free Fire default (HUD of an iPhone 16 Pro): `WASD` move, `Alt` walk, mouse aim, left click fire, right click scope, `Space` jump, `C` crouch, `R` reload, `Q` / `E` / `Z` / `2` / `5` / `Tab` other buttons. Bundled presets also include **PUBG Mobile** and **Call of Duty: Mobile**, and you can customize any profile with **Edit keys**.

Saved profiles live in `%APPDATA%\Mirrovex\profiles` (Windows) or `~/Library/Application Support/Mirrovex/profiles` (macOS).

## Install

Download `Mirrovex-<version>-macos.zip` or `Mirrovex-<version>-windows-x64.zip` from [Releases](https://github.com/Kryvanta/Mirrovex/releases).

To build and run from source (needs stable Rust, edition 2024):

```bash
git clone https://github.com/Kryvanta/Mirrovex.git && cd Mirrovex
cargo run --release -p mirrovex
```

Packages:

```bash
scripts/bundle-macos.sh       # writes target/Mirrovex.app
scripts/package-windows.sh    # cross-build from a Mac to target/dist/Mirrovex-<version>-windows-x64.zip
```

The Windows cross-build needs `rustup target add x86_64-pc-windows-gnu` and `brew install mingw-w64`.

## Development

| Path | Role |
| --- | --- |
| `app/` | GUI (egui), ffmpeg decoder (`decoder.rs`), capture (`recorder.rs`), update checker (`update.rs`), key editor |
| `android-agent/` | Rootless Java DEX agent (`mirrovex-agent.jar`) for 60 fps Android H.264 + multi-touch |
| `crates/mv-device/` | iPhone connection: USB tunnel, video, touch, rotation, Home, HTTP helper |
| `app/src/android.rs` | Android Engine 2.0 client (agent + Wi-Fi/device selection + legacy `screenrecord` fallback) |
| `crates/mv-keymap/` | Profiles, ADS scaling, and the key-to-touch engine |
| `crates/mv-touch/` | Touch slots, orientation, coordinates |
| `profiles/` | Bundled game profiles |
| `scripts/` | Build Android DEX agent (`build-android-agent.sh`), bundle macOS / Windows packages |

```bash
cargo fmt --all --check && cargo clippy --workspace --all-targets && cargo test --workspace
```

- Push a `v*` tag (for example `v0.3.0`) to build and publish macOS and Windows release zips via GitHub Actions.

[AGPL-3.0](LICENSE) - Kryvanta - Mirrovex is not affiliated with Apple or any game developer.
