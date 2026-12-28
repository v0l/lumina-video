# Contributing to lumina-video

## Setup

Install the build packages for your platform as the [README](README.md) lists them, then:

```bash
git clone https://github.com/lumina-video/lumina-video.git
cd lumina-video
cargo test
```

Tests that make their own clips need an `ffmpeg` program with libx264 and AAC on `PATH`. CI sets `LUMINA_REQUIRE_FIXTURES=1` so that they fail instead of skipping.

To build against the same LGPL FFmpeg the releases ship, run `scripts/build-ffmpeg.sh <prefix>` and set `PKG_CONFIG_PATH=<prefix>/lib/pkgconfig` and `LD_LIBRARY_PATH=<prefix>/lib` (`DYLD_LIBRARY_PATH` on macOS). The script needs `nasm`, `pkg-config`, `libgnutls28-dev`, `libdav1d-dev` and `libxml2-dev` (Debian names).

## Before a pull request

```bash
cargo fmt --all -- --check
cargo clippy --all-targets -- -D warnings
cargo test
```

CI in `.github/workflows/ci.yml` also checks the other feature sets and targets. Say in the pull request what you ran it on.

## Code rules

- No `unwrap()` or `expect()` in library code.
- Never block the UI thread.
- Every `unsafe` block states its invariant in a `// SAFETY:` comment.
- Do not copy frames through the CPU on a zero copy path.
- Keep platform code in its own file, such as `macos_video.rs` or `android_video.rs`.
- MoQ work follows [docs/MOQ_BEST_PRACTICES.md](docs/MOQ_BEST_PRACTICES.md).

Commit subjects use a conventional prefix such as `feat:`, `fix:`, `docs:` or `chore:`.

## Where things are

Most of the player is in `crates/lumina-video-core/src`: `player.rs`, `frame_queue.rs`, `audio*.rs`, `video_decoder.rs` (FFmpeg), `gpu_video.rs` (renderer) and `zero_copy.rs`. The egui widget is `crates/lumina-video/src/media/video_player.rs`.

Background: [zero copy](docs/ZERO-COPY.md), [A/V sync](docs/AV-SYNC.md), [Vulkan extensions](docs/VULKAN-REFERENCE.md).

## Reporting bugs

Include the platform, the steps, what you expected, what happened, logs, and the video format. On Linux and macOS add the output of `lumina-probe check --json`.

## License

Contributions are dual licensed under MIT or Apache 2.0.
