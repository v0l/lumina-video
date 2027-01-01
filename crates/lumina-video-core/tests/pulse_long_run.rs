#![cfg(all(target_os = "linux", feature = "device-audio", feature = "ffmpeg"))]

use std::os::unix::net::UnixStream;
use std::time::Duration;

use lumina_video_core::audio::AudioPlayer;
use lumina_video_core::audio_buffer::{AudioBufferPolicy, BufferChoice};
use lumina_video_core::audio_output;
use lumina_video_core::audio_ring_buffer::RingBufferConfig;
use lumina_video_core::frame_queue::AudioThread;
use lumina_video_core::player::CorePlayer;
use lumina_video_core::pulse_clients::open_connections;

fn open_with(policy: &AudioBufferPolicy) -> Result<(), String> {
    let (mut player, _producer) = AudioPlayer::new_ring_buffer(
        RingBufferConfig::for_vod(48_000, 2),
        None,
        None,
        policy,
    )?;
    player.play();
    std::thread::sleep(Duration::from_millis(50));
    Ok(())
}

fn settled() -> usize {
    std::thread::sleep(Duration::from_secs(1));
    open_connections()
}

#[test]
fn a_long_run_leaves_no_server_connection() {
    let Some(server) = std::env::var_os("LUMINA_TEST_PULSE_LIMITED") else {
        eprintln!("skipped: set LUMINA_TEST_PULSE_LIMITED to a private server's socket path");
        return;
    };
    std::env::set_var("PULSE_SERVER", format!("unix:{}", server.to_string_lossy()));
    let _ = tracing_subscriber::fmt()
        .with_env_filter("lumina_video_core=info")
        .with_test_writer()
        .try_init();
    audio_output::set_host(Some(cpal::HostId::PulseAudio));

    let file = std::env::temp_dir().join(format!("pulse-long-{}.mp4", std::process::id()));
    let made = std::process::Command::new("ffmpeg")
        .args([
            "-loglevel",
            "error",
            "-y",
            "-f",
            "lavfi",
            "-i",
            "testsrc=duration=5:size=160x90",
            "-f",
            "lavfi",
            "-i",
            "sine=duration=5",
            "-shortest",
        ])
        .arg(&file)
        .status()
        .is_ok_and(|s| s.success());
    assert!(made, "ffmpeg could not build the track");
    let url = file.to_string_lossy().into_owned();

    for _ in 0..5 {
        let mut video = CorePlayer::new(url.clone());
        video.init_decoder();
        for _ in 0..100 {
            video.check_init_complete();
            std::thread::sleep(Duration::from_millis(10));
        }
        video.play();
        std::thread::sleep(Duration::from_millis(200));
        video.poll_new_frame();
        assert!(open_connections() > 0, "the video track opened no audio");
        let mut next = AudioThread::new(&url, None, None);
        if let Some(next) = next.as_mut() {
            next.play();
        }
        drop(video);
        std::thread::sleep(Duration::from_millis(200));
        drop(next);
    }
    assert_eq!(settled(), 0, "after video and audio track changes");

    let small = AudioBufferPolicy::forcing(BufferChoice::Fixed(16));
    for n in 0..5 {
        let opened = open_with(&small);
        eprintln!("16 frame plan {n}: {opened:?}");
    }
    assert_eq!(settled(), 0, "after the 16 frame buffer plan");

    let others: Vec<UnixStream> = (0..32)
        .filter_map(|_| UnixStream::connect(&server).ok())
        .collect();
    std::thread::sleep(Duration::from_millis(500));
    let mine = others.len();
    let mut refused = 0;
    for _ in 0..10 {
        if open_with(&AudioBufferPolicy::default()).is_err() {
            refused += 1;
        }
    }
    let during = settled();
    drop(others);
    let _ = std::fs::remove_file(&file);
    eprintln!("refused {refused}/10, open {during}, held by the test {mine}");
    assert_eq!(refused, 10, "the server limit was not reached");
    assert!(during <= mine, "refused opens kept connections");
    assert_eq!(settled(), 0, "after the refusals");
    open_with(&AudioBufferPolicy::default()).expect("the server takes clients again");
}
