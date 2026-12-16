#![cfg(all(
    feature = "ffmpeg",
    any(target_os = "linux", target_os = "macos", target_os = "windows")
))]

mod common;

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use lumina_video_core::frame_queue::{AudioThread, VideoTimeline};

const TARGET: Duration = Duration::from_millis(60_200);

fn sparse_cue_webm(dir: &Path) -> PathBuf {
    lumina_video_core::audio_output::set_null_output(true);
    let out = dir.join("sparse.webm");
    let ok = Command::new("ffmpeg")
        .args(["-hide_banner", "-loglevel", "error", "-y"])
        .args(["-f", "lavfi", "-i", "testsrc=s=320x180:r=25:d=120"])
        .args([
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440:sample_rate=48000:duration=120",
        ])
        .args([
            "-c:v",
            "libvpx-vp9",
            "-b:v",
            "300k",
            "-g",
            "500",
            "-sc_threshold",
            "0",
        ])
        .args(["-c:a", "libopus", "-b:a", "64k"])
        .arg(&out)
        .status()
        .is_ok_and(|s| s.success());
    assert!(ok, "ffmpeg failed to build the sparse cue webm");
    out
}

fn first_position_after_seek(url: &str, target: Duration) -> Duration {
    let thread = AudioThread::on_timeline(
        url,
        VideoTimeline {
            start_time: None,
            origin: None,
        },
        None,
        lumina_video_core::audio_passthrough::AudioOutputCaps::default(),
        None,
        lumina_video_core::audio_buffer::AudioBufferPolicy::default(),
    )
    .expect("audio thread");
    let handle = thread.handle();
    handle.enable_playback_epoch();
    thread.play();
    let began = Instant::now();
    while handle.audio_base_pts().is_none() && began.elapsed() < Duration::from_secs(30) {
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(
        handle.audio_base_pts().is_some(),
        "the audio clock never started within 30 s"
    );
    let base_before = handle.audio_base_pts().unwrap_or_default();
    thread.seek(target);
    let began = Instant::now();
    while handle.audio_base_pts() == Some(base_before) && began.elapsed() < Duration::from_secs(30)
    {
        std::thread::sleep(Duration::from_millis(1));
    }
    assert!(
        handle.audio_base_pts() != Some(base_before),
        "the audio clock never reseeded after the seek within 30 s"
    );
    let after_seek = handle.position();
    drop(thread);
    after_seek
}

fn check(url: &str, route: &str) {
    let first = first_position_after_seek(url, TARGET);
    let bound = TARGET + Duration::from_millis(100);
    assert!(
        first >= TARGET,
        "{route}: the first reported position {first:?} is before the {TARGET:?} target"
    );
    assert!(
        first < bound,
        "{route}: the first reported position {first:?} overshoots the {TARGET:?} target by more than one decoded block ({bound:?})"
    );
}

#[test]
fn a_seek_to_a_point_between_cues_lands_on_the_target_and_not_on_the_cue_before() {
    if !common::ffmpeg_available() {
        return;
    }
    let dir = common::scratch_dir("audio-seek-local");
    let file = sparse_cue_webm(&dir);
    let url = format!("file://{}", file.display());
    check(&url, "local");
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn a_seek_to_a_point_between_cues_over_http_lands_on_the_target_too() {
    if !common::ffmpeg_available() {
        return;
    }
    let dir = common::scratch_dir("audio-seek-http-trim");
    sparse_cue_webm(&dir);
    let stop = Arc::new(AtomicBool::new(false));
    let port = common::serve(PathBuf::from(&dir), stop.clone());
    let url = format!("http://127.0.0.1:{port}/sparse.webm");
    check(&url, "over http");
    stop.store(true, Ordering::Relaxed);
    let _ = std::fs::remove_dir_all(dir);
}
