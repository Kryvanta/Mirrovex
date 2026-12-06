# Mirrovex

[![Windows / macOS USB Mirror](https://img.shields.io/badge/Windows%20%2F%20macOS-USB%20Mirror-F97316?style=flat-square)](#install)
[![Release](https://img.shields.io/github/v/release/Kryvanta/Mirrovex?style=flat-square)](https://github.com/Kryvanta/Mirrovex/releases)
[![License](https://img.shields.io/badge/License-AGPL--3.0-8B5CF6?style=flat-square)](LICENSE)

**Mirror and control an iPhone or Android phone from Windows or macOS.** Connect by USB and choose the device type in Settings. iPhone supports multi-touch game controls; Android currently supports mirroring and one-finger mouse input through ADB.

[Tiếng Việt](README.vi.md) - Developed by [Kryvanta](https://github.com/Kryvanta) - See also: [iDesk](https://github.com/Kryvanta/iDesk), [Olyvexis](https://github.com/Kryvanta/Olyvexis), [Trilith](https://github.com/Kryvanta/Trilith)

> **Experimental.** Mirrovex needs **iOS 27+** with Developer Mode on for iPhone mirroring. It uses the screen and touch services iOS 27 provides over USB, so nothing is installed on the iPhone and no jailbreak is needed. Tested with an iPhone 16 Pro on macOS; Windows builds are still being tested.

| Key mapping editor | USB mirroring |
| --- | --- |
| ![Mirrovex key mapping editor over live game](docs/screenshots/key-editor.jpg) | ![Mirrovex 60 fps iPhone USB mirroring](docs/screenshots/gameplay.jpg) |

## Features

- **Mirroring**: HEVC stream at up to 60 fps, hardware-decoded (VideoToolbox / D3D11VA), Fast / Low / Medium / Native quality presets, follows the iPhone's rotation. Fast favors speed; Low and Medium use a sharper downscaling filter.
- **Touch**: click, drag and swipe on the picture; up to 5 touches at once; real Home button.
- **Game mode**: locks the mouse to the window. The mouse turns the camera, `WASD` drives the joystick, and keys and mouse buttons press on-screen buttons.
- **Key mapping editor**: click an empty spot to add a button and press its key, drag to move, set joystick and camera areas. Profiles are plain JSON.
- **Macros**: in the key mapping editor, choose **+ Macro**, bind a key, then add up to 32 taps. Each step has X/Y coordinates and a delay after the previous tap is released (ms). A macro runs once per key press.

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

For Android, choose **Android** in Settings and reopen Mirrovex. ADB `screenrecord` provides H.264 video and ADB `input` sends a tap or swipe when the mouse is released. This path has higher latency and does not support simultaneous touches or game mode. Changing phone orientation may require reopening Mirrovex.

If no picture appears, unlock the phone and check the USB cable. On iPhone, tap **Trust** and confirm Developer Mode; on Windows, check the Apple USB driver. On Android, allow USB debugging and verify that `adb devices` lists one authorized USB device. If Mirrovex reports a missing decoder, install `ffmpeg` for source builds or use a packaged release that includes it.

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
| `app/` | GUI (egui), ffmpeg decoder, key mapping editor |
| `crates/mv-device/` | iPhone connection: USB tunnel, video, touch, rotation, Home |
| `app/src/android.rs` | Android connection: ADB video, one-finger input, Home |
| `crates/mv-keymap/` | Profiles and the key-to-touch engine |
| `crates/mv-touch/` | Touch slots, orientation, coordinates |
| `profiles/` | Bundled game profiles |

```bash
cargo fmt --all --check && cargo clippy --workspace --all-targets && cargo test --workspace
```

- Push a `v*` tag (for example `v0.2.3`) to build and publish macOS and Windows release zips via GitHub Actions.

[AGPL-3.0](LICENSE) - Kryvanta - Mirrovex is not affiliated with Apple or any game developer.
