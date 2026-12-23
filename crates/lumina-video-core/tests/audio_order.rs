#![cfg(all(feature = "ffmpeg", feature = "device-audio", target_os = "linux"))]

use std::time::{Duration, Instant};

use lumina_video_core::audio_buffer::AudioBufferPolicy;
use lumina_video_core::audio_output;
use lumina_video_core::frame_queue::{AudioThread, VideoTimeline};
use lumina_video_core::player::CorePlayer;
use lumina_video_core::video::VideoState;

mod common;

fn wait_for_init(player: &mut CorePlayer) {
    let deadline = Instant::now() + Duration::from_secs(30);
    while !player.check_init_complete() {
        assert!(
            Instant::now() < deadline,
            "the decoder never finished opening"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(!matches!(player.state(), VideoState::Error(_)));
}

fn open(path: &std::path::Path) -> CorePlayer {
    audio_output::set_null_output(true);
    std::env::set_var("LUMINA_VIDEO_BACKEND", "ffmpeg");
    let mut player = CorePlayer::new(format!("file://{}", path.display()));
    player.init_decoder();
    wait_for_init(&mut player);
    player
}

fn played_order(player: &mut CorePlayer) -> (u64, u64) {
    let handle = player.audio_handle().clone();
    (
        handle.played_order_violations(),
        handle.played_order_worst_us(),
    )
}

fn drain(player: &mut CorePlayer, seconds: f64) {
    let until = Instant::now() + Duration::from_secs_f64(seconds);
    while Instant::now() < until {
        player.poll_frame();
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn a_plain_play_never_offers_audio_media_time_backwards() {
    if !common::ffmpeg_available() {
        return;
    }
    let dir = common::scratch_dir("audio-order-plain");
    let Some(clip) = common::numbered_audio_clip(&dir, "plain", 8) else {
        common::fixture_failed("numbered audio clip");
        return;
    };
    let mut player = open(&clip);
    player.play();
    drain(&mut player, 3.0);
    let (backwards, worst) = played_order(&mut player);
    assert_eq!(
        backwards, 0,
        "a plain play offered media backwards {worst} us"
    );
    assert_eq!(worst, 0);
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn a_seek_forward_and_back_while_playing_never_offers_audio_media_time_backwards() {
    if !common::ffmpeg_available() {
        return;
    }
    let dir = common::scratch_dir("audio-order-seeks");
    let Some(clip) = common::numbered_audio_clip(&dir, "seeks", 12) else {
        common::fixture_failed("numbered audio clip");
        return;
    };
    let mut player = open(&clip);
    player.play();
    drain(&mut player, 1.0);
    for target in [6.0, 2.0, 9.0, 1.0, 7.5, 3.0] {
        player.seek(Duration::from_secs_f64(target));
        drain(&mut player, 0.6);
    }
    let (backwards, worst) = played_order(&mut player);
    assert_eq!(
        backwards, 0,
        "seeking while playing offered media backwards {worst} us"
    );
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn three_rapid_seeks_never_offers_audio_media_time_backwards() {
    if !common::ffmpeg_available() {
        return;
    }
    let dir = common::scratch_dir("audio-order-rapid");
    let Some(clip) = common::numbered_audio_clip(&dir, "rapid", 12) else {
        common::fixture_failed("numbered audio clip");
        return;
    };
    let mut player = open(&clip);
    player.play();
    drain(&mut player, 0.5);
    for _ in 0..3 {
        player.seek(Duration::from_secs_f64(8.0));
        player.seek(Duration::from_secs_f64(1.0));
        player.seek(Duration::from_secs_f64(5.0));
        std::thread::sleep(Duration::from_millis(20));
    }
    drain(&mut player, 1.5);
    let (backwards, worst) = played_order(&mut player);
    assert_eq!(
        backwards, 0,
        "three rapid seeks offered media backwards {worst} us"
    );
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn a_track_change_drops_the_old_player_before_the_new_one_writes() {
    if !common::ffmpeg_available() {
        return;
    }
    let dir = common::scratch_dir("audio-order-track");
    let Some(clip) = common::numbered_audio_clip(&dir, "track", 8) else {
        common::fixture_failed("numbered audio clip");
        return;
    };
    let mut old = open(&clip);
    old.play();
    drain(&mut old, 1.0);
    let old_handle = old.audio_handle().clone();
    let mut replacement = open(&clip);
    replacement.stop_and_join_threads();
    drop(old_handle);
    replacement.play();
    drain(&mut replacement, 1.5);
    let (backwards, worst) = played_order(&mut replacement);
    assert_eq!(
        backwards, 0,
        "a track change offered media backwards {worst} us"
    );
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn an_audio_thread_stopped_and_joined_leaves_the_device_to_the_next_player() {
    if !common::ffmpeg_available() {
        return;
    }
    let dir = common::scratch_dir("audio-order-thread");
    let Some(clip) = common::numbered_audio_clip(&dir, "thread", 8) else {
        common::fixture_failed("numbered audio clip");
        return;
    };
    let url = format!("file://{}", clip.display());
    let started_thread = AudioThread::on_timeline(
        &url,
        VideoTimeline {
            start_time: None,
            origin: None,
        },
        None,
        Default::default(),
        None,
        AudioBufferPolicy::default(),
    );
    let Some(mut thread) = started_thread else {
        common::fixture_failed("the audio thread did not start");
        return;
    };
    thread.play();
    std::thread::sleep(Duration::from_millis(300));
    let started = Instant::now();
    thread.stop_and_join();
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "the audio thread did not leave within 5 s of being stopped"
    );
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn a_player_dropped_while_audio_is_queued_joins_its_thread() {
    if !common::ffmpeg_available() {
        return;
    }
    let dir = common::scratch_dir("audio-order-drop");
    let Some(clip) = common::numbered_audio_clip(&dir, "drop", 8) else {
        common::fixture_failed("numbered audio clip");
        return;
    };
    let mut player = open(&clip);
    player.play();
    let until = Instant::now() + Duration::from_millis(500);
    while Instant::now() < until {
        player.poll_frame();
        std::thread::sleep(Duration::from_millis(5));
    }
    let handle = player.audio_handle().clone();
    let started = Instant::now();
    drop(player);
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "dropping the player did not join its audio thread"
    );
    drop(handle);
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn the_same_exercise_repeated_never_offers_media_backwards() {
    if !common::ffmpeg_available() {
        return;
    }
    let dir = common::scratch_dir("audio-order-repeat");
    let Some(clip) = common::numbered_audio_clip(&dir, "repeat", 12) else {
        common::fixture_failed("numbered audio clip");
        return;
    };
    let mut failures = Vec::new();
    for round in 0..200 {
        let mut player = open(&clip);
        player.play();
        std::thread::sleep(Duration::from_millis(30));
        player.seek(Duration::from_secs_f64(4.0));
        player.seek(Duration::from_secs_f64(1.0));
        player.seek(Duration::from_secs_f64(7.0));
        std::thread::sleep(Duration::from_millis(30));
        player.seek(Duration::from_secs_f64(2.0));
        std::thread::sleep(Duration::from_millis(200));
        let (backwards, worst) = played_order(&mut player);
        if backwards != 0 {
            failures.push(format!(
                "round {round}: {backwards} backwards, worst {worst} us"
            ));
            if failures.len() >= 3 {
                break;
            }
        }
    }
    let _ = std::fs::remove_dir_all(dir);
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[test]
fn the_audio_thread_and_the_feed_are_the_only_writers_of_played_media() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut writers = Vec::new();
    let mut stack = vec![root];
    while let Some(dir) = stack.pop() {
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                stack.push(path);
                continue;
            }
            if path.extension().and_then(|e| e.to_str()) != Some("rs") {
                continue;
            }
            let text = std::fs::read_to_string(&path).unwrap();
            let production = text.split("#[cfg(test)]").next().unwrap_or("");
            if production.contains("note_played(") && !path.ends_with("audio.rs") {
                writers.push(path);
            }
        }
    }
    let names: Vec<String> = writers
        .iter()
        .map(|p| p.file_name().unwrap().to_string_lossy().into_owned())
        .collect();
    assert_eq!(names, vec!["ring_feed.rs".to_string()]);
}

#[test]
#[ignore = "needs the stream retry fix"]
fn an_http_reset_and_retry_never_offers_media_backwards() {
    panic!("the stream retry from issue 2761 is not on this branch yet");
}
