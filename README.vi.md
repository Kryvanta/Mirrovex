# Mirrovex

[![Windows / macOS USB Mirror](https://img.shields.io/badge/Windows%20%2F%20macOS-USB%20Mirror-F97316?style=flat-square)](#cài-đặt)
[![Release](https://img.shields.io/github/v/release/Kryvanta/Mirrovex?style=flat-square)](https://github.com/Kryvanta/Mirrovex/releases)
[![License](https://img.shields.io/badge/License-AGPL--3.0-8B5CF6?style=flat-square)](LICENSE)

**Phản chiếu và điều khiển iPhone hoặc điện thoại Android từ Windows hay macOS.** Cắm cáp USB rồi chọn loại thiết bị trong Cài đặt. iPhone hỗ trợ điều khiển game đa điểm; Android hiện hỗ trợ phản chiếu và thao tác chuột một ngón qua ADB.

[English](README.md) - Phát triển bởi [Kryvanta](https://github.com/Kryvanta) - Xem thêm: [iDesk](https://github.com/Kryvanta/iDesk), [Olyvexis](https://github.com/Kryvanta/Olyvexis), [Trilith](https://github.com/Kryvanta/Trilith)

> **Thử nghiệm.** Mirrovex cần **iOS 27+** và bật Developer Mode khi dùng với iPhone. App dùng dịch vụ màn hình và cảm ứng mà iOS 27 cung cấp qua USB, nên không cài gì lên iPhone và không cần jailbreak. Đã thử với iPhone 16 Pro trên macOS; bản Windows vẫn đang được kiểm thử.

| Trình sửa phím | Phản chiếu qua USB |
| --- | --- |
| ![Trình sửa phím Mirrovex trên game](docs/screenshots/key-editor.jpg) | ![Phản chiếu iPhone 60 fps qua USB trên Mirrovex](docs/screenshots/gameplay.jpg) |

## Tính năng

- **Phản chiếu**: luồng HEVC tới 60 fps, giải mã phần cứng (VideoToolbox / D3D11VA), các mức độ nét Nhanh / Thấp / Vừa / Gốc, tự xoay theo iPhone. Mức Nhanh ưu tiên tốc độ; các mức Thấp và Vừa dùng bộ lọc thu nhỏ sắc nét hơn.
- **Cảm ứng**: click, kéo và vuốt trên hình; tối đa 5 điểm chạm cùng lúc; nút Home thật.
- **Chế độ game**: khóa chuột trong cửa sổ. Chuột xoay camera, `WASD` điều khiển joystick, phím và nút chuột bấm các nút trên màn hình.
- **Trình sửa phím**: bấm chỗ trống để thêm nút rồi nhấn phím, kéo để di chuyển, đặt vùng joystick và camera. Profile là file JSON.
- **Macro**: trong **Sửa phím**, chọn **+ Macro**, gán phím rồi thêm tối đa 32 bước chạm. Mỗi bước có tọa độ X/Y và thời gian chờ sau khi nhả bước trước (ms). Macro chạy một lần cho mỗi lần nhấn phím.

## Bắt đầu nhanh (iPhone)

1. Bật **Chế độ nhà phát triển** trên iPhone (`Cài đặt > Quyền riêng tư & Bảo mật > Chế độ nhà phát triển`) và khởi động lại nếu được hỏi.
2. Cắm cáp USB, mở khóa iPhone và bấm **Tin cậy**.
3. Giữ kết nối mạng ở lần mở đầu tiên để Mirrovex tự tải và ký Developer Disk Image (DDI). Trên Windows, cài ứng dụng **Apple Devices** (hoặc iTunes) để có driver USB.
4. Nhấn `` ` `` để bật/tắt **Chế độ game**, hoặc bấm **Sửa phím** để chỉnh nút, joystick, camera và macro.

## Yêu cầu

| Nền tảng | Cần có |
| --- | --- |
| iPhone | iOS 27+, bật **Developer Mode**, tin cậy máy tính này, có mạng lần đầu để tự tải và ký Developer Disk Image (lưu đệm ở `%APPDATA%\Mirrovex\ddi` trên Windows hoặc `~/Library/Application Support/Mirrovex/ddi` trên macOS; không cần Mac hay Xcode) |
| Android | Bật Gỡ lỗi USB, chấp nhận máy tính, cài Android Platform Tools (`adb`) trong `PATH` |
| macOS | macOS 14+ (`Mirrovex.app` tích hợp sẵn `ffmpeg`; chạy từ source tự tìm `/opt/homebrew/bin/ffmpeg` qua `brew install ffmpeg`) |
| Windows | Windows 10/11, app **Apple Devices** (hoặc iTunes) để có driver USB (`ffmpeg.exe` tích hợp sẵn trong bản zip) |

## Điều khiển

Bản cài mới mở giao diện tiếng Anh. Chọn **Settings > Language / Ngôn ngữ** để đổi giữa tiếng Anh và tiếng Việt. Cấu hình đã lưu trước đây tiếp tục dùng tiếng Việt cho đến khi bạn đổi.

Với Android, chọn **Android** trong Cài đặt rồi mở lại Mirrovex. ADB `screenrecord` cung cấp video H.264; ADB `input` gửi thao tác chạm hoặc vuốt khi thả chuột. Cách này có độ trễ cao hơn, chưa hỗ trợ chạm đồng thời hoặc chế độ game. Sau khi xoay điện thoại có thể cần mở lại Mirrovex.

Nếu chưa có hình, mở khóa điện thoại và kiểm tra cáp USB. Trên iPhone, bấm **Tin cậy** và xác nhận Developer Mode; trên Windows, kiểm tra driver USB của Apple. Trên Android, cho phép Gỡ lỗi USB và kiểm tra `adb devices` có đúng một thiết bị USB đã cấp quyền. Nếu Mirrovex báo thiếu bộ giải mã, cài `ffmpeg` khi chạy từ mã nguồn hoặc dùng bản đóng gói đã kèm theo.

| Phím | Tác dụng |
| --- | --- |
| Click / kéo trên hình | Chạm / vuốt |
| `` ` `` | Bật / tắt chế độ game |
| `Esc` | Thoát chế độ game |
| `F1` | Hiện vị trí phím |
| `R` | Xoay hình |
| `H` | Home |

Mặc định cho Free Fire (HUD của iPhone 16 Pro): `WASD` di chuyển, `Alt` đi bộ, chuột ngắm, chuột trái bắn, chuột phải ngắm scope, `Space` nhảy, `C` ngồi, `R` nạp đạn, `Q` / `E` / `Z` / `2` / `5` / `Tab` các nút khác. App cũng kèm sẵn preset cho **PUBG Mobile** và **Call of Duty: Mobile**, và bạn có thể chỉnh bất kỳ phím nào bằng **Sửa phím**.

Profile đã lưu nằm ở `%APPDATA%\Mirrovex\profiles` (Windows) hoặc `~/Library/Application Support/Mirrovex/profiles` (macOS).

## Cài đặt

Tải `Mirrovex-<phiên bản>-macos.zip` hoặc `Mirrovex-<phiên bản>-windows-x64.zip` tại [Releases](https://github.com/Kryvanta/Mirrovex/releases).

Build và chạy từ mã nguồn (cần Rust stable, edition 2024):

```bash
git clone https://github.com/Kryvanta/Mirrovex.git && cd Mirrovex
cargo run --release -p mirrovex
```

Đóng gói:

```bash
scripts/bundle-macos.sh       # xuất ra target/Mirrovex.app
scripts/package-windows.sh    # build chéo từ Mac ra target/dist/Mirrovex-<version>-windows-x64.zip
```

Build chéo cho Windows cần `rustup target add x86_64-pc-windows-gnu` và `brew install mingw-w64`.

## Phát triển

| Thư mục | Vai trò |
| --- | --- |
| `app/` | Giao diện (egui), bộ giải mã ffmpeg, trình sửa phím |
| `crates/mv-device/` | Kết nối iPhone: tunnel USB, video, cảm ứng, xoay, Home |
| `app/src/android.rs` | Kết nối Android: video ADB, chạm một ngón, Home |
| `crates/mv-keymap/` | Profile và bộ chuyển phím sang chạm |
| `crates/mv-touch/` | Điểm chạm, hướng màn hình, tọa độ |
| `profiles/` | Profile game có sẵn |

```bash
cargo fmt --all --check && cargo clippy --workspace --all-targets && cargo test --workspace
```

- Đẩy tag `v*` (ví dụ `v0.2.3`) để GitHub Actions tự build bản zip cho macOS và Windows.

[AGPL-3.0](LICENSE) - Kryvanta - Mirrovex không liên quan tới Apple hay nhà phát triển game nào.
