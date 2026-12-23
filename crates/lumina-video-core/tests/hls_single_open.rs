#![cfg(all(
    feature = "ffmpeg",
    any(
        all(target_os = "linux", feature = "device-audio"),
        target_os = "macos",
        target_os = "windows"
    )
))]

mod common;

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use lumina_video_core::player::CorePlayer;
use lumina_video_core::video::VideoState;

static NULL_SINK: Mutex<()> = Mutex::new(());

const VARIANT_FPS: [f32; 3] = [30.0, 15.0, 10.0];

struct Played {
    requests: Vec<String>,
    frame_rate: Option<f32>,
    active_variant: Option<u32>,
}

fn play_master() -> Played {
    play_master_at(None)
}

fn play_master_at(variant_height: Option<u32>) -> Played {
    let _sink = NULL_SINK.lock().unwrap_or_else(|p| p.into_inner());
    assert!(common::ffmpeg_available(), "ffmpeg missing");
    let dir = common::scratch_dir("hls-single-open");
    assert!(common::build_hls_rates(&dir, 6), "cannot build hls");
    let stop = Arc::new(AtomicBool::new(false));
    let (port, log) = common::serve_logged(dir.clone(), Arc::clone(&stop));
    lumina_video_core::audio_output::set_null_output(true);
    let mut player = CorePlayer::new(format!("http://127.0.0.1:{port}/master.m3u8"));
    player.set_variant_height(variant_height);
    player.init_decoder();
    let deadline = Instant::now() + Duration::from_secs(40);
    while !player.check_init_complete() {
        assert!(Instant::now() < deadline, "init timed out");
        std::thread::sleep(Duration::from_millis(25));
    }
    assert!(
        !matches!(player.state(), VideoState::Error(_)),
        "{:?}",
        player.state()
    );
    player.play();
    let until = Instant::now() + Duration::from_secs(4);
    while Instant::now() < until {
        player.poll_frame();
        std::thread::sleep(Duration::from_millis(5));
    }
    let frame_rate = player.frame_rate();
    let active_variant = player.media_info().active_variant;
    drop(player);
    stop.store(true, Ordering::Relaxed);
    let requests = log.lock().expect("log").clone();
    std::fs::remove_dir_all(dir).ok();
    Played {
        requests,
        frame_rate,
        active_variant,
    }
}

#[test]
fn a_wanted_height_opens_only_that_variant_and_its_audio() {
    let played = play_master_at(Some(170));
    let playlists: Vec<&String> = played
        .requests
        .iter()
        .filter(|p| p.ends_with(".m3u8"))
        .collect();
    assert!(
        playlists.contains(&&"v_1.m3u8".to_string()),
        "{playlists:?}"
    );
    assert!(
        playlists
            .iter()
            .all(|p| !p.contains("v_0") && !p.contains("v_2")),
        "{playlists:?}"
    );
    assert_eq!(played.frame_rate, Some(15.0));
}

#[test]
fn a_reset_mid_segment_of_a_resolved_hls_stream_keeps_playing_without_a_second_master_fetch() {
    use lumina_video_core::media_backend::{default_providers, AudioOutput};
    use lumina_video_core::media_decoder::MediaAudioDecoder;
    if !common::ffmpeg_available() {
        eprintln!("ffmpeg missing, skipping");
        return;
    }
    let dir = common::scratch_dir("hls-reopen");
    assert!(common::build_hls_rates(&dir, 6), "cannot build hls");
    let stop = Arc::new(AtomicBool::new(false));
    let (port, log) = common::serve_logged_cutting_first_segment(dir.clone(), Arc::clone(&stop));
    let master = format!("http://127.0.0.1:{port}/master.m3u8");
    let resolved = lumina_video_core::hls_open::resolve(&master, None).expect("resolve");
    let mut audio = MediaAudioDecoder::open(
        &resolved.url,
        Arc::new(default_providers().expect("ffmpeg backend")),
        AudioOutput {
            sample_rate: 48_000,
            channels: 2,
        },
        true,
    )
    .expect("open audio");
    let mut frames = 0usize;
    let mut last_pts = Duration::ZERO;
    let deadline = Instant::now() + Duration::from_secs(20);
    while Instant::now() < deadline {
        match audio.decode_next() {
            Ok(Some(s)) => {
                assert!(
                    s.pts >= last_pts,
                    "pts went backwards {:?} after {last_pts:?}",
                    s.pts
                );
                last_pts = s.pts;
                frames += 1;
            }
            Ok(None) => break,
            Err(e) => panic!("audio decode failed after the cut: {e}"),
        }
    }
    drop(audio);
    stop.store(true, Ordering::Relaxed);
    let requests = log.lock().expect("log").clone();
    std::fs::remove_dir_all(dir).ok();
    let masters = requests
        .iter()
        .filter(|p| p.as_str() == "master.m3u8")
        .count();
    assert!(frames > 0, "no audio decoded");
    assert_eq!(
        masters, 1,
        "the master was fetched again after the open: {requests:?}"
    );
}

#[test]
fn the_master_playlist_is_fetched_once_per_play() {
    let played = play_master();
    let masters = played
        .requests
        .iter()
        .filter(|p| p.as_str() == "master.m3u8")
        .count();
    assert_eq!(masters, 1, "requests: {:?}", played.requests);
}

#[test]
fn the_reported_frame_rate_is_the_played_variants() {
    let played = play_master();
    let active = played.active_variant.expect("adaptive master") as usize;
    assert_eq!(
        played.frame_rate,
        VARIANT_FPS.get(active).copied(),
        "{:?}",
        played.requests
    );
}
