# iOS

CI only type checks `lumina-video-ios` for the simulator target. Playback on a device is
unverified.

## Prerequisites

- macOS with Xcode 15 or later
- Rust, plus [xcodegen](https://github.com/yonaskolb/XcodeGen) for the test harness

## Layers

```text
Swift app
LuminaVideoBridge (Swift)     ios/lumina-video-bridge/
C ABI (lumina-video-ios)      crates/lumina-video-ios/
lumina-video-core             AVPlayer and VideoToolbox
```

AVPlayer also plays the audio. Frames are IOSurfaces for Metal. FFmpeg is not used, so the
containers are those AVFoundation opens (MP4, MOV, HLS, TS and common audio files), not MKV or
WebM. The C API is polled, see the [FFI contract](ios-ffi-contract.md).

## Build the static library

```bash
./scripts/build-ios.sh          # release
./scripts/build-ios.sh --debug
```

It builds for `aarch64-apple-ios` and `aarch64-apple-ios-sim`, checks the exported symbols and
runs a Swift link test. The output is `target/<target>/<profile>/liblumina_video_ios.a`.

## Add it to an app

In `Package.swift`:

```swift
.package(path: "path/to/lumina-video/ios/lumina-video-bridge")
```

Or in an xcodegen `project.yml`:

```yaml
packages:
  LuminaVideoBridge:
    path: path/to/lumina-video/ios/lumina-video-bridge
targets:
  YourApp:
    dependencies:
      - package: LuminaVideoBridge
    settings:
      base:
        LIBRARY_SEARCH_PATHS:
          - "$(inherited)"
          - "path/to/lumina-video/target/aarch64-apple-ios-sim/release"
          - "path/to/lumina-video/target/aarch64-apple-ios/release"
        EXCLUDED_ARCHS[sdk=iphonesimulator*]: x86_64
```

The static library links against the VideoToolbox, AudioToolbox, CoreGraphics and ImageIO
frameworks. Other linker flags are in `ios/test-harness/project.yml`.

```swift
import LuminaVideoBridge

let player = try LuminaVideoPlayer(url: "https://example.com/video.m3u8")
player.delegate = self
player.play()

func luminaPlayer(_ player: LuminaVideoPlayer, didReceiveFrame frame: LuminaVideoFrame) {
    let texture = device.makeTexture(
        descriptor: texDesc,
        iosurface: frame.ioSurface! as IOSurfaceRef,
        plane: 0
    )
}
```

`LuminaVideoPlayer` is `@MainActor`. `ios/test-harness/LuminaTestHarness/MetalVideoUIView.swift`
has the full Metal drawing code.

## Test harness

```bash
brew install xcodegen
cd ios/test-harness
xcodegen generate
xcodebuild -project LuminaTestHarness.xcodeproj -scheme LuminaTestHarness \
  -destination 'generic/platform=iOS Simulator' build
```

The minimum is iOS 16. Only arm64 devices and simulators are built.

## Troubleshooting

| Error | Fix |
|-------|-----|
| `Undefined symbols: _lumina_player_*` | Run `scripts/build-ios.sh` and check `LIBRARY_SEARCH_PATHS` |
| `No such module 'LuminaVideoBridge'` | Add the package dependency |
| Linking a device library into a simulator build | Build both targets and list both search paths |
| `x86_64` linker errors on simulator | Exclude `x86_64` as above |
