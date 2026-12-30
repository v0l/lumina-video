# Changelog

All notable changes to this project are listed here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/). Releases are made from
[v0l/lumina-video](https://github.com/v0l/lumina-video). The crates are not on crates.io.

What has been tested on each platform is in [docs/PLATFORMS.md](docs/PLATFORMS.md).

## [Unreleased]

## [0.3.0] - 2026-12-30

### Changes you need to make when upgrading from 0.2.2

- egui, eframe and egui-wgpu are now 0.37, wgpu is 30, and Rust 1.95 or newer is needed.
- GStreamer is gone. Linux, macOS and Windows use FFmpeg for demuxing, audio and software
  decoding, so the build needs the FFmpeg development libraries. The `vendored-runtime`
  feature is removed.
- Hardware decode on Linux is now opt in, through the `hwmedia` feature.
- The patched wgpu fork is no longer used.
- `AudioSync` is removed. One media clock now schedules frames on every desktop path.
- Decoding, audio, clocks and the renderer moved into the new `lumina-video-core` crate, which
  does not depend on egui.

### Added

- Hardware decode through [hwmedia](https://github.com/v0l/hwmedia): VA-API, NVDEC and V4L2 on
  Linux, VideoToolbox on macOS, including 10 bit video.
- HDR in the core renderer: HDR10, HDR10+, HLG and Dolby Vision (profile 7 is converted to 8.1),
  with tone mapping and display detection. The egui widget does not tone map.
- Deinterlacing.
- Multichannel audio, and passthrough of compressed formats to a receiver (ALSA on Linux, WASAPI
  on Windows, ExoPlayer on Android). Not yet tested with a receiver.
- PipeWire audio output, output device choice, audio delay, meters and a tap on the decoded audio.
- Audio and subtitle track selection, chapters, HLS quality switching and playback speed with the
  pitch kept, in the core player. What each platform supports differs.
- Playback of audio only files.
- A playback plan that picks decoder, surface and audio route from what the device reports, and
  falls back when one fails to open.
- `lumina-probe`, a command line tool that shows what a device offers, what would be chosen and
  what really played.
- iOS support through a C interface and a Swift package.
- A Flutter plugin in `packages/lumina_video_flutter`.
- Release builds with an LGPL FFmpeg. No GPL FFmpeg is shipped.
- The passthrough crate `lumina-video-passthrough` and a minimal player example.

### Changed

- Android now sends ExoPlayer frames to the renderer as hardware buffers, and opens the next
  decoder when one fails.
- HLS playlists, variants and audio renditions are fetched by the library. Live streams are read
  ahead, and seeking works on live playlists that allow it.
- Audio only starts once the picture is ready, and late audio joins on the video timeline.
- MoQ video is decoded through the same FFmpeg path as other sources.

### Fixed

- Audio underruns, stalls and A/V drift across live and HLS playback.
- Reading network streams retries after errors, and ends a stalled stream with a message.
- Rotated video is drawn the right way up.
- URL credentials are redacted from logs and tool output.
- Android black picture, frames going backwards, a frozen frame while paused and CPU frame reads.
- TLS setup when both rustls crypto backends are built in.
