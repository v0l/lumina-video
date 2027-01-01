//! lumina-video-core: Core video decode and zero-copy pipeline.
//!
//! This crate provides the egui-free foundation for hardware-accelerated video
//! playback. It contains:
//!
//! - Core types: [`video`], [`audio`], [`subtitles`]
//! - Platform decoders: FFmpeg on Linux, macOS and Windows (hardware decode through hwmedia when enabled), Media Foundation on Windows, ExoPlayer on Android, AVFoundation on iOS
//! - Zero-copy GPU import: `zero_copy`
//! - Threading primitives: [`frame_queue`], [`triple_buffer`], [`sync_metrics`]
//! - Network utilities: [`network`]
//!
//! This crate has **zero egui dependency**. It is consumed by:
//! - `lumina-video` (egui integration layer)
//! - `lumina-video-ios` (C FFI for iOS/Swift)

// === Universal modules (compile on all targets including wasm32) ===

pub mod abr;
#[cfg(not(target_arch = "wasm32"))]
pub mod android_audio;
#[cfg(not(target_arch = "wasm32"))]
pub mod android_gpu;
#[cfg(any(target_os = "android", test))]
pub mod android_media;
pub mod annexb;
pub mod audio;
#[cfg(not(target_arch = "wasm32"))]
pub mod audio_buffer;
pub mod audio_desc;
#[cfg(not(target_arch = "wasm32"))]
pub mod audio_only;
#[cfg(not(target_arch = "wasm32"))]
pub mod audio_outlook;
#[cfg(any(
    target_os = "macos",
    target_os = "android",
    target_os = "windows",
    all(target_os = "linux", feature = "device-audio")
))]
pub mod audio_output;
pub mod audio_passthrough;
pub mod audio_policy;
#[cfg(any(
    target_os = "macos",
    target_os = "android",
    target_os = "windows",
    all(target_os = "linux", feature = "device-audio")
))]
pub(crate) mod audio_pump;
pub mod audio_tap;
#[cfg(not(target_arch = "wasm32"))]
pub mod capabilities;
pub mod colour;
pub mod colour_parse;
pub mod colour_pipeline;
pub mod compositor_output;
#[cfg(probe_backend)]
pub mod cue_watch;
#[cfg(not(target_arch = "wasm32"))]
pub mod decode_attempts;
#[cfg(not(target_arch = "wasm32"))]
pub mod decode_open;
pub mod decode_path;
#[cfg(not(target_arch = "wasm32"))]
pub mod device_report;
pub mod display_probe;
pub mod dolby_vision_route;
#[cfg(all(
    ffmpeg_backend,
    any(target_os = "linux", target_os = "macos", target_os = "windows")
))]
pub mod ffmpeg_media;
#[cfg(target_os = "linux")]
pub mod gpu_memory;
#[cfg(not(target_arch = "wasm32"))]
pub mod hls_open;
pub mod hls_playlist;
#[cfg(all(
    ffmpeg_backend,
    any(target_os = "linux", target_os = "macos", target_os = "windows")
))]
pub mod hls_stream;
pub mod media_backend;
#[cfg(not(target_arch = "wasm32"))]
pub mod media_clock;
#[cfg(not(target_arch = "wasm32"))]
pub mod media_decoder;
pub mod media_info;
pub mod media_names;
pub mod merged_demuxer;
#[cfg(not(target_arch = "wasm32"))]
pub mod metrics;
pub mod numbered_audio;
pub mod output_choice;
#[cfg(any(
    target_os = "macos",
    target_os = "linux",
    target_os = "android",
    target_os = "windows"
))]
pub mod packet_audio;
#[cfg(any(
    target_os = "macos",
    target_os = "linux",
    target_os = "android",
    target_os = "windows"
))]
pub mod packet_player;
#[cfg(any(
    target_os = "macos",
    target_os = "linux",
    target_os = "android",
    target_os = "windows"
))]
pub mod platform_audio;
#[cfg(not(target_arch = "wasm32"))]
pub mod play_report;
#[cfg(not(target_arch = "wasm32"))]
pub mod playback_plan;
#[cfg(not(target_arch = "wasm32"))]
pub mod player_api;
#[cfg(not(target_arch = "wasm32"))]
pub mod player_builder;
pub mod present_meter;
#[cfg(all(
    target_os = "linux",
    ffmpeg_backend,
    any(feature = "hwmedia", feature = "tv-pipeline")
))]
pub mod presented;
pub mod presented_pacing;
#[cfg(probe_backend)]
pub mod probe;
#[cfg(all(target_os = "linux", feature = "device-audio"))]
pub mod pulse_clients;
#[cfg(all(
    ffmpeg_backend,
    any(target_os = "linux", target_os = "macos", target_os = "windows")
))]
pub mod ranged_http;
pub mod read_ahead;
#[cfg(not(target_arch = "wasm32"))]
pub mod report;
#[cfg(any(
    target_os = "macos",
    target_os = "linux",
    target_os = "android",
    target_os = "windows"
))]
pub mod ring_feed;
#[cfg(not(target_arch = "wasm32"))]
pub mod stream_probe;
pub mod stream_scan;
pub mod subtitles;
#[cfg(all(
    ffmpeg_backend,
    any(target_os = "linux", target_os = "macos", target_os = "windows")
))]
mod time_stretch;
pub mod tonemap;
pub mod video;

/// Internal bridge API — public only for cross-crate re-export by lumina-video.
/// NOT semver-stable. Do not depend on this module directly from external crates.
/// May change or be removed in any minor version.
#[doc(hidden)]
#[cfg(any(
    target_os = "macos",
    target_os = "linux",
    target_os = "android",
    target_os = "windows"
))]
pub mod audio_ring_buffer;

// === Native-only modules (not available on wasm32) ===

pub mod frame_order;
#[cfg(not(target_arch = "wasm32"))]
pub mod frame_queue;
#[cfg(not(target_arch = "wasm32"))]
pub mod frame_scheduler;
#[cfg(not(target_arch = "wasm32"))]
pub mod handle_table;
#[cfg(not(target_arch = "wasm32"))]
pub mod network;
#[cfg(not(target_arch = "wasm32"))]
#[cfg(all(
    ffmpeg_backend,
    any(
        all(target_os = "linux", feature = "device-audio"),
        target_os = "macos",
        target_os = "windows"
    )
))]
pub mod pcm_pull;
#[cfg(not(target_arch = "wasm32"))]
pub mod player;
#[cfg(not(target_arch = "wasm32"))]
pub mod sync_metrics;
#[cfg(not(target_arch = "wasm32"))]
pub mod triple_buffer;

// === Platform decoders ===

#[cfg(target_os = "ios")]
pub mod apple_media;
#[cfg(any(
    target_os = "macos",
    target_os = "ios",
    target_os = "linux",
    target_os = "windows"
))]
pub mod audio_decoder;
#[cfg(target_os = "ios")]
pub mod macos_video;
#[cfg(any(
    target_os = "macos",
    target_os = "ios",
    target_os = "windows",
    target_os = "linux"
))]
pub mod video_decoder;

#[cfg(all(not(target_arch = "wasm32"), feature = "hwmedia"))]
pub mod hwmedia_video;

#[cfg(target_os = "linux")]
pub mod linux_video;

#[cfg(target_os = "android")]
pub mod android_play;
#[cfg(not(target_arch = "wasm32"))]
pub mod frame_play;

#[cfg(target_os = "android")]
pub mod android_video;
#[cfg(target_os = "android")]
pub mod android_vulkan;
#[cfg(target_os = "android")]
pub mod ndk_image_reader;
#[cfg(any(target_os = "android", target_os = "ios"))]
pub mod video_caps;

#[cfg(all(target_os = "windows", feature = "windows-native-video"))]
pub mod windows_audio;
#[cfg(all(target_os = "windows", feature = "windows-native-video"))]
pub mod windows_media;
#[cfg(all(target_os = "windows", feature = "windows-native-video"))]
pub mod windows_video;

// === Zero-copy GPU import ===

#[cfg(any(
    target_os = "macos",
    target_os = "ios",
    target_os = "linux",
    target_os = "android",
    all(target_os = "windows", feature = "windows-native-video")
))]
pub mod zero_copy;

#[cfg(any(target_os = "android", test))]
mod yuv_layout;

#[cfg(not(target_arch = "wasm32"))]
pub mod deinterlace;
#[cfg(any(
    target_os = "macos",
    target_os = "ios",
    target_os = "linux",
    target_os = "android",
    target_os = "windows"
))]
pub mod gpu_video;

#[cfg(any(
    target_os = "macos",
    target_os = "ios",
    target_os = "linux",
    target_os = "android",
    target_os = "windows"
))]
pub mod hdr_colours;

#[cfg(any(
    target_os = "macos",
    target_os = "ios",
    target_os = "linux",
    target_os = "android",
    target_os = "windows"
))]
pub mod hdr_surface;
