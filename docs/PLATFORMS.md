# Platform support

"CI" below means what `.github/workflows/ci.yml` does. Anything not covered by CI, a test or a
recorded run is marked unverified.

## Support matrix

| Platform | Video decoder | Frames reach the GPU as | hwmedia | CI |
|----------|---------------|-------------------------|---------|----|
| Linux | FFmpeg software. Hardware through the `hwmedia` feature | CPU upload. With `hwmedia`, zero copy where the driver allows | VA-API and NVDEC, live MoQ path on Linux | Builds and tests |
| macOS | FFmpeg software. VideoToolbox through the `hwmedia` feature | CPU upload. With `hwmedia`, IOSurface zero copy | VideoToolbox, file path | Builds and tests, without `hwmedia` |
| Windows | FFmpeg software. Media Foundation through `windows-native-video` | CPU upload. D3D zero copy import is untested | Not wired yet | Builds and tests core |
| Android | ExoPlayer and MediaCodec | AHardwareBuffer into Vulkan, see [ANDROID.md](ANDROID.md) | Not wired yet | Build check only |
| iOS | AVFoundation and VideoToolbox | IOSurface, see [IOS.md](IOS.md) | Not wired yet | Build check only (simulator target) |
| Web | `HTMLVideoElement`, hls.js for HLS outside Safari | `copy_external_image_to_texture` (WebGPU) | Not wired yet | Build check only |

`LUMINA_VIDEO_BACKEND=ffmpeg` turns hardware and native decode off on Linux, macOS and Windows.

## Tracks, chapters, HLS variants and speed

| Platform | State |
|----------|-------|
| Linux | Read through FFmpeg, covered by `tests/media_info.rs` and `tests/hls_variants.rs` |
| macOS | Same FFmpeg path, unverified (those tests are Linux only) |
| Windows with `windows-native-video` | See the Windows section |
| Android | Implemented in the ExoPlayer bridge, unverified on a device. Chapters come from MP3 ID3 `CHAP` frames only |
| iOS | Implemented with AVFoundation, unverified |

Test paths are under `crates/lumina-video-core/`.

## Audio output

| Platform | Multichannel PCM | Compressed passthrough (AC-3, E-AC-3, DTS, TrueHD) |
|----------|------------------|-----------------------------------------------------|
| Linux | Yes, FFmpeg path | `AlsaBitstream` in `lumina-video-passthrough`, no receiver tested |
| Windows | FFmpeg path, unverified on a device | WASAPI exclusive sink, no receiver tested |
| macOS | FFmpeg path, unverified on a device | Packing only, no CoreAudio sink |
| Android | Unverified | Chosen from the device's reported encodings and played by ExoPlayer, no receiver tested |
| iOS, Web | No | No |

Details are in [audio-passthrough.md](audio-passthrough.md).

## Linux

- FFmpeg development libraries from the distro, or the pinned LGPL build from
  `scripts/build-ffmpeg.sh` (CI uses 7.1.6). The other system packages are listed in
  `.github/workflows/ci.yml`.
- Audio goes through cpal: PipeWire, then PulseAudio, then ALSA.
- HDR output on a real display was checked on one NVIDIA and Hyprland setup, see [hdr.md](hdr.md).

### MoQ live streaming (experimental)

One recorded run against a local `moq-relay` built from the `moq` rev pinned in
`crates/lumina-video/Cargo.toml`, with ffmpeg publishing H.264 640x360 at 30 fps plus AAC or Opus,
played by `crates/lumina-video-demo/examples/play_url.rs` over loopback. `PLAY_URL_PAUSE_AT` and
`PLAY_URL_RESUME_AT` (seconds) drove pause and resume. Over 60 s per codec, video to audio offset
stayed between 68 and 97 ms with no underruns, apart from up to 350 ms for under a second after
resume with AAC.

The audio consumer uses a zero latency budget, so a late group is dropped. Real networks, jitter
and loss are untested. A newer relay (v0.17) did not accept the pinned client. Without a sound
server the player runs video only.

## macOS

- Without the `hwmedia` feature, video is decoded in software by FFmpeg and copied to the GPU.
- With `hwmedia`, VideoToolbox decodes zero copy. `crates/lumina-video-core/tests/hwmedia_macos.rs`
  covers it, and CI does not run that test.
- Build setup: `./scripts/setup-macos-ffmpeg.sh`.

## Windows

With `windows-native-video`, Media Foundation is tried first and FFmpeg is used if it cannot open
the file. Without the feature FFmpeg is always used.

With `windows-native-video` there is **no sound**: the decoder reads PCM but nothing feeds it to
`WindowsAudioPlayback`. HEVC may need the HEVC Video Extensions from the Microsoft Store.

`crates/lumina-video-core/tests/windows_media_info.rs` covers the native decoder:

| Feature | Result |
|---------|--------|
| Audio track list and selection | MP4 and Matroska |
| Subtitle tracks, chapters | Not available |
| HLS variants | VOD only. The stream is downloaded to a temporary file (up to 1 GiB) before playback |
| Speed | 0.25 to 4.0 |
| DASH variants | Not available |

## Android

API 26 or later, arm64 in the released APK. Which codecs play in hardware depends on the device.
There is no FFmpeg on Android. See [ANDROID.md](ANDROID.md).

## Web

Needs WebGPU and `requestVideoFrameCallback`. The page has to load hls.js for HLS outside Safari,
as `crates/lumina-video-web-demo/index.html` does. Codecs are whatever the browser plays. Browser
versions are unverified.

## FFmpeg

The `ffmpeg` feature of `lumina-video-core` is on by default on Linux, macOS and Windows. It does
demuxing, audio decode and software video decode. The decoders in the release build are listed in
`scripts/build-ffmpeg.sh`. Shipping it is covered in [vendor/README.md](../vendor/README.md).

## Formats the hwmedia route plays

A stream plays in hardware when the backend lists its codec and bit depth, and frames are NV12
(8 bit) or P010 (10 bit). Anything else plays in FFmpeg, with the reason in `decode_path`.

| Backend | Bit depths offered | Frames reach the GPU as |
|---------|--------------------|-------------------------|
| NVDEC (Linux) | What `cuvidGetDecoderCaps` reports for H.264, HEVC, VP9 and AV1 (VP9 and AV1 4:2:0 only) | CUDA memory shared with Vulkan. Needs `VULKAN_EXTERNAL_MEMORY_FD`, and `TEXTURE_FORMAT_16BIT_NORM` for P010, else CPU upload |
| VA-API (Linux) | H.264 and HEVC 8 and 10, measured on Intel, not on AMD | DMABuf imported without a copy where the driver exports it, else CPU upload |
| V4L2 (Linux) | What the driver lists | DMABuf NV12, P010 or SAND, else CPU upload |
| VideoToolbox (macOS) | H.264 8, HEVC 8 and 10 | IOSurface. P010 needs `TEXTURE_FORMAT_16BIT_NORM`, else CPU upload |
