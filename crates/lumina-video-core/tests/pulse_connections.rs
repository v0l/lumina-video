#![cfg(all(target_os = "linux", feature = "device-audio"))]

use std::collections::HashSet;
use std::path::PathBuf;

use lumina_video_core::audio::AudioPlayer;
use lumina_video_core::audio_buffer::AudioBufferPolicy;
use lumina_video_core::audio_output;
use lumina_video_core::audio_ring_buffer::RingBufferConfig;

static SERIAL: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn sockets() -> usize {
    std::fs::read_dir("/proc/self/fd")
        .map(|fds| {
            fds.filter_map(|fd| std::fs::read_link(fd.ok()?.path()).ok())
                .filter(|to| to.to_string_lossy().starts_with("socket:"))
                .collect::<HashSet<PathBuf>>()
                .len()
        })
        .unwrap_or(0)
}

fn open_everything() -> Result<(), String> {
    audio_output::output_devices();
    AudioPlayer::device_max_channels()?;
    AudioPlayer::query_device_sample_rate()?;
    let (mut player, producer) = AudioPlayer::new_ring_buffer(
        RingBufferConfig::for_vod(48_000, 2),
        None,
        None,
        &AudioBufferPolicy::default(),
    )?;
    player.play();
    producer.write(&audio_output::tone(0.1, 440.0, 0.1, 48_000, 2));
    std::thread::sleep(std::time::Duration::from_millis(100));
    eprintln!("while held: {} sockets", sockets());
    drop(player);
    Ok(())
}

#[test]
fn reopening_the_output_keeps_one_server_connection() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    if std::env::var_os("LUMINA_TEST_PULSE").is_none() {
        eprintln!("skipped: set LUMINA_TEST_PULSE=1 and PULSE_SERVER to a private server");
        return;
    }
    audio_output::set_host(Some(cpal::HostId::PulseAudio));
    open_everything().expect("first open");
    std::thread::sleep(std::time::Duration::from_millis(200));
    let first = sockets();
    for n in 0..10 {
        open_everything().unwrap_or_else(|e| panic!("open {n}: {e}"));
    }
    std::thread::sleep(std::time::Duration::from_millis(200));
    eprintln!("sockets first {first} after {}", sockets());
    assert_eq!(sockets(), first, "sockets grew over 10 reopens");
}

#[cfg(feature = "ffmpeg")]
#[test]
fn a_track_after_a_track_leaves_no_server_connection() {
    use lumina_video_core::audio_passthrough::AudioOutputCaps;
    use lumina_video_core::frame_queue::{AudioThread, VideoTimeline};
    use std::time::Duration;

    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    if std::env::var_os("LUMINA_TEST_PULSE").is_none() {
        return;
    }
    audio_output::set_host(Some(cpal::HostId::PulseAudio));
    let file = std::env::temp_dir().join(format!("pulse-tracks-{}.wav", std::process::id()));
    let made = std::process::Command::new("ffmpeg")
        .args([
            "-loglevel",
            "error",
            "-y",
            "-f",
            "lavfi",
            "-i",
            "sine=duration=5",
        ])
        .arg(&file)
        .status()
        .is_ok_and(|s| s.success());
    assert!(made, "ffmpeg could not build the track");
    let url = file.to_string_lossy().into_owned();
    let mut held = Vec::new();
    for n in 0..20 {
        let track = AudioThread::prepare(
            &url,
            VideoTimeline::default(),
            None,
            AudioOutputCaps::default(),
            AudioBufferPolicy::from_environment(),
            None,
        )
        .expect("audio thread");
        if n % 2 == 0 {
            track
                .wait_prepared(Duration::from_secs(10))
                .expect("prepared");
            track.start();
            std::thread::sleep(Duration::from_millis(100));
            held.push(sockets());
        }
        drop(track);
    }
    std::thread::sleep(Duration::from_secs(2));
    let _ = std::fs::remove_file(&file);
    eprintln!("per track {held:?} left {}", sockets());
    assert_eq!(sockets(), 0, "connections left after every track closed");
}
