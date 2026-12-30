# lumina-video

[![CI](https://github.com/lumina-video/lumina-video/actions/workflows/ci.yml/badge.svg)](https://github.com/lumina-video/lumina-video/actions/workflows/ci.yml)

A video player library in Rust for [egui](https://github.com/emilk/egui) apps. It plays files, HTTP and HLS streams and, with the `moq` feature, Media over QUIC live streams (experimental). Video is drawn with [wgpu](https://github.com/gfx-rs/wgpu). There are also bindings for iOS, Android and Flutter apps.

## Crates

| Path | What it is |
|---|---|
| `crates/lumina-video` | The egui widget, `VideoPlayer` |
| `crates/lumina-video-core` | Decoding, audio, clocks and the renderer, without egui |
| `crates/lumina-video-passthrough` | Sinks that send compressed audio to a receiver (ALSA, WASAPI) |
| `crates/lumina-video-ios` | C API for iOS, header in `include/LuminaVideo.h` |
| `crates/lumina-video-android` | Native library of the Android demo app |
| `crates/lumina-video-demo` | Desktop demo app |
| `crates/lumina-video-web-demo` | Browser demo |

Also: a Swift package in `ios/lumina-video-bridge`, a Kotlin library in `android/lumina-video-bridge` and a Flutter plugin in `packages/lumina_video_flutter`.

## Platforms

| Platform | Video decoder | What CI does |
|---|---|---|
| Linux | FFmpeg in software. VA-API, NVDEC or V4L2 with `hwmedia` | Builds and tests |
| macOS | FFmpeg in software. VideoToolbox with `hwmedia` | Builds and tests, without `hwmedia` |
| Windows | FFmpeg in software. Media Foundation with `windows-native-video`, which has no sound yet | Builds and tests the core crate |
| Android | ExoPlayer | Type checks only, playback unverified |
| iOS | AVFoundation | Type checks only, playback unverified |
| Web | The browser's video element (`WebVideoPlayer`) | Type checks only, playback unverified |

Software decoded frames are copied to the GPU. Frames go to the GPU without a copy on the `hwmedia`, Android and Apple paths where the driver allows it.

The egui widget does not tone map: HDR video is drawn as if it were SDR. Apps that draw their own frames can use the HDR renderer in the core crate, see [docs/hdr.md](docs/hdr.md).

Details: [docs/PLATFORMS.md](docs/PLATFORMS.md).

## Add it to a Rust app

The crates are not on crates.io. The current version is 0.2.2, built on egui 0.36 and wgpu 30, and needs Rust 1.95 or newer. Pin a `rev` if you need repeatable builds.

```toml
[dependencies]
lumina-video = { git = "https://github.com/lumina-video/lumina-video" }
eframe = { version = "0.36.2", default-features = false, features = ["default_fonts", "wgpu", "wayland", "x11"] }
```

| Feature | What it adds |
|---|---|
| `hwmedia` | Hardware decode on Linux and macOS |
| `moq` | `moq://` and `moqs://` live streams |
| `windows-native-video` | Media Foundation decoder on Windows |

FFmpeg is on by default on Linux, macOS and Windows, so the build needs its development libraries (see below).

This is `crates/lumina-video/examples/player.rs`:

```rust
use eframe::egui;
use lumina_video::VideoPlayer;

struct App {
    player: Option<VideoPlayer>,
}

impl eframe::App for App {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        if let Some(player) = &mut self.player {
            player.show(ui, ui.available_size());
        }
    }
}

fn main() -> eframe::Result {
    let url = std::env::args().nth(1).unwrap_or_default();
    let mut options = eframe::NativeOptions::default();
    lumina_video::request_video_features(&mut options.wgpu_options.wgpu_setup);
    eframe::run_native(
        "player",
        options,
        Box::new(|cc| {
            let player = cc.wgpu_render_state.as_ref().map(|render_state| {
                VideoPlayer::with_wgpu(url, render_state)
                    .with_autoplay(true)
                    .with_controls(true)
            });
            Ok(Box::new(App { player }))
        }),
    )
}
```

```bash
cargo run -p lumina-video --example player -- path/or/url/to/video.mp4
```

`request_video_features` asks wgpu for what 10 bit and zero copy frames need. Android needs its own wgpu setup, see [docs/ANDROID.md](docs/ANDROID.md).

## Build

Run the desktop demo with `cargo run -p lumina-video-demo`. With CMake 4, set `CMAKE_POLICY_VERSION_MINIMUM=3.5`.

### Linux

```bash
# Debian and Ubuntu
sudo apt install libavcodec-dev libavformat-dev libavutil-dev libswscale-dev \
    libswresample-dev libavfilter-dev libclang-dev libasound2-dev libpipewire-0.3-dev pkg-config cmake

# Fedora (unverified)
sudo dnf install ffmpeg-free-devel clang-devel alsa-lib-devel pipewire-devel cmake

cargo build
```

`flake.nix` has a Nix dev shell (unverified).

### macOS

```bash
brew install ffmpeg pkg-config cmake
cargo build
```

If the build cannot find system headers, run `export SDKROOT=$(xcrun --sdk macosx --show-sdk-path)`.

### Windows

Install LLVM, unpack a shared FFmpeg 7 or 9 development build, then in PowerShell:

```powershell
$env:FFMPEG_DIR = "C:\path\to\ffmpeg"
$env:LIBCLANG_PATH = "C:\Program Files\LLVM\bin"
$env:PATH = "$env:FFMPEG_DIR\bin;$env:PATH"
cargo build -p lumina-video-demo --features windows-native-video
```

CI does not build the widget or the demo on Windows.

### iOS

On a Mac with Xcode:

```bash
./scripts/build-ios.sh
```

Then use the Swift package, see [docs/IOS.md](docs/IOS.md).

### Android

See [docs/ANDROID.md](docs/ANDROID.md).

### Web

Needs [Trunk](https://trunkrs.dev), Node with npm, and a checkout of MoQ in `moq/` for the browser transport:

```bash
rustup target add wasm32-unknown-unknown
git clone https://github.com/kixelated/moq moq
git -C moq checkout baabd55c7a8dd6c85d6e1e329a776208bd1107ca
cd crates/lumina-video-web-demo
trunk serve --open
```

### Flutter

The plugin supports iOS and Android (unverified on devices). For iOS, run `./scripts/build-ios.sh`, then make the XCFramework with the commands at the top of `packages/lumina_video_flutter/ios/lumina_video_flutter.podspec`. The example app is in `packages/lumina_video_flutter/example`.

## lumina-probe

A command line tool that reports what lumina reads from the machine and the source, what it chooses and what happened. It runs on Linux and macOS.

```bash
cargo run -p lumina-video-core --example lumina-probe -- caps
cargo run -p lumina-video-core --example lumina-probe -- plan video.mp4
cargo run -p lumina-video-core --example lumina-probe -- check video.mp4 --null-audio --seconds 3
```

`plan` shows the decoder, audio and drawing choices. `check` plays and reports decode path, copied frames, A/V offset and errors. `--json` prints JSON, `--features hwmedia` adds hardware decode, and running it with no arguments lists every command and option.

`LUMINA_VIDEO_BACKEND=ffmpeg` turns hardware and native decode off.

## Help

Open an [issue](https://github.com/lumina-video/lumina-video/issues) with your platform, the video format and the `lumina-probe check --json` output. See [CONTRIBUTING.md](CONTRIBUTING.md) to work on the code.

More: [zero copy](docs/ZERO-COPY.md), [A/V sync](docs/AV-SYNC.md), [audio passthrough](docs/audio-passthrough.md), [FFmpeg packaging and licensing](vendor/README.md).

## License

MIT or Apache 2.0, at your option: [LICENSE-MIT](LICENSE-MIT), [LICENSE-APACHE](LICENSE-APACHE).

lumina-video was created for [Damus Notedeck](https://github.com/damus-io/notedeck).
