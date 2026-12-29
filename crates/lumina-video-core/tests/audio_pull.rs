#![cfg(all(target_os = "linux", feature = "device-audio", feature = "ffmpeg"))]

use std::process::Command;
use std::time::{Duration, Instant};

use lumina_video_core::pcm_pull::PcmPull;
use lumina_video_core::player::CorePlayer;

#[test]
fn a_players_sound_is_pulled_by_the_caller_at_its_rate_and_moves_the_clock() {
    let file = std::env::temp_dir().join(format!("lumina-pull-{}.mp4", std::process::id()));
    let path = file.to_str().unwrap();
    let made = Command::new("ffmpeg")
        .args(["-v", "error", "-y", "-f", "lavfi", "-i"])
        .arg("testsrc=size=160x120:rate=30:duration=2")
        .args(["-f", "lavfi", "-i", "sine=frequency=440:duration=2"])
        .args(["-pix_fmt", "yuv420p", "-shortest", path])
        .status()
        .unwrap();
    assert!(made.success());

    lumina_video_core::audio_output::set_null_output(true);
    let pull = PcmPull::new(24_000);
    let mut block = vec![1.0; 800 * 2];
    pull.fill(&mut block);
    assert!(block.iter().all(|s| *s == 0.0));

    let mut player = CorePlayer::new(path);
    player.set_audio_pull(pull.clone());
    player.init_decoder();
    let began = Instant::now();
    while !player.check_init_complete() {
        assert!(began.elapsed() < Duration::from_secs(20));
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(player.attach_audio());
    player.play();

    let mut heard = 0;
    let mut loudest = 0.0f32;
    let mut reached = Duration::ZERO;
    let began = Instant::now();
    while began.elapsed() < Duration::from_secs(4) && reached < Duration::from_secs(1) {
        std::thread::sleep(Duration::from_secs_f64(800.0 / 24_000.0));
        player.poll_new_frame();
        pull.fill(&mut block);
        let peak = block.iter().fold(0.0f32, |a, s| a.max(s.abs()));
        loudest = loudest.max(peak);
        heard += usize::from(peak > 0.0);
        reached = player.position();
    }
    assert!(loudest > 0.05, "loudest {loudest}");
    assert!(reached >= Duration::from_secs(1), "reached {reached:?}");
    assert!(heard >= 25, "blocks with sound {heard}");

    drop(player);
    pull.fill(&mut block);
    assert!(block.iter().all(|s| *s == 0.0));
    std::fs::remove_file(file).ok();
}
