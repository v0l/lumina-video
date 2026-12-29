#![cfg(all(
    feature = "ffmpeg",
    any(
        all(target_os = "linux", feature = "device-audio"),
        target_os = "macos",
        target_os = "windows"
    )
))]

mod common;

use std::path::Path;
use std::process::Command;
use std::time::{Duration, Instant};

use lumina_video_core::player::CorePlayer;
use lumina_video_core::video::VideoState;

fn make(args: &[&str], out: &Path) -> bool {
    let ran = Command::new("ffmpeg")
        .args(["-v", "error", "-y", "-f", "lavfi", "-i"])
        .args(["sine=frequency=440:duration=8"])
        .args(args)
        .arg(out)
        .status()
        .is_ok_and(|s| s.success());
    if !ran {
        common::fixture_failed("audio only file");
    }
    ran
}

fn until(player: &mut CorePlayer, what: &str, done: impl Fn(&CorePlayer) -> bool) {
    let deadline = Instant::now() + Duration::from_secs(20);
    while !done(player) {
        assert!(
            Instant::now() < deadline,
            "{what}: state {:?}, position {:?}",
            player.state(),
            player.position()
        );
        player.poll_frame();
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn plays_pauses_seeks_and_ends(path: &Path) {
    let mut player = CorePlayer::new(path.to_string_lossy().into_owned());
    player.init_decoder();
    let deadline = Instant::now() + Duration::from_secs(20);
    while !player.check_init_complete() {
        assert!(Instant::now() < deadline, "open did not finish");
        std::thread::sleep(Duration::from_millis(5));
    }
    until(&mut player, "ready", |p| {
        matches!(p.state(), VideoState::Ready)
    });
    assert_eq!(player.metadata().map(|m| (m.width, m.height)), Some((0, 0)));
    let duration = player.duration().expect("duration");
    assert!(duration > Duration::from_secs(7), "{duration:?}");

    player.set_volume(40);
    player.play();
    until(&mut player, "play", |p| {
        p.position() > Duration::from_millis(300)
    });
    assert_eq!(player.audio_handle().volume(), 40);
    assert!(!player.is_eos());
    assert_eq!(player.buffering_percent(), 100);

    player.pause();
    let held = player.position();
    std::thread::sleep(Duration::from_millis(200));
    player.poll_frame();
    assert_eq!(player.position(), held);

    player.seek(Duration::from_secs(5));
    assert_eq!(player.position(), Duration::from_secs(5));
    player.play();
    until(&mut player, "seek", |p| {
        p.position() > Duration::from_millis(5300)
    });
    assert!(player.position() < Duration::from_secs(7));

    until(&mut player, "end", |p| p.is_eos());
    assert!(player.position() > Duration::from_millis(7500));
    player.set_state(VideoState::Ended);

    player.seek(Duration::from_secs(1));
    assert!(!player.is_eos());
    assert!(matches!(player.state(), VideoState::Paused { .. }));
    std::thread::sleep(Duration::from_millis(300));
    player.poll_frame();
    assert_eq!(player.position(), Duration::from_secs(1));
    player.play();
    until(&mut player, "seek back after the end", |p| {
        (Duration::from_millis(1300)..Duration::from_secs(3)).contains(&p.position())
    });

    player.seek(Duration::from_secs(7));
    player.play();
    until(&mut player, "end again", |p| p.is_eos());
    player.set_state(VideoState::Ended);
    player.play();
    until(&mut player, "play after the end starts over", |p| {
        (Duration::from_millis(300)..Duration::from_secs(3)).contains(&p.position())
    });
}

#[test]
fn a_file_with_only_audio_plays_pauses_and_seeks_in_the_player() {
    if !common::ffmpeg_available() {
        return;
    }
    lumina_video_core::audio_output::set_null_output(true);
    let dir = tempfile::tempdir().expect("dir");

    let plain = dir.path().join("tone.m4a");
    if !make(&["-c:a", "aac"], &plain) {
        return;
    }
    plays_pauses_seeks_and_ends(&plain);

    let covered = dir.path().join("cover.m4a");
    if !make(
        &[
            "-f",
            "lavfi",
            "-i",
            "color=c=red:s=64x64:r=1:d=1",
            "-map",
            "0:a",
            "-map",
            "1:v",
            "-c:a",
            "aac",
            "-c:v",
            "png",
            "-disposition:v",
            "attached_pic",
        ],
        &covered,
    ) {
        return;
    }
    plays_pauses_seeks_and_ends(&covered);
}
