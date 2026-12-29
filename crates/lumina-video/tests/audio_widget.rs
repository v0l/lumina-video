#![cfg(any(target_os = "linux", target_os = "macos", target_os = "windows"))]

use std::process::Command;
use std::time::{Duration, Instant};

use egui::{pos2, vec2, Event, Modifiers, PointerButton, Pos2, RawInput, Rect};
use lumina_video::{VideoControlsConfig, VideoPlayer, VideoState};

const SIZE: egui::Vec2 = vec2(390.0, 220.0);

fn tone(dir: &std::path::Path) -> Option<String> {
    let path = dir.join("tone.m4a");
    let made = Command::new("ffmpeg")
        .args(["-v", "error", "-y", "-f", "lavfi", "-i"])
        .args(["sine=frequency=440:duration=8", "-c:a", "aac"])
        .arg(&path)
        .status()
        .is_ok_and(|s| s.success());
    assert!(
        made || std::env::var("LUMINA_REQUIRE_FIXTURES").as_deref() != Ok("1"),
        "ffmpeg could not make the audio file"
    );
    made.then(|| path.to_string_lossy().into_owned())
}

struct Window {
    ctx: egui::Context,
    player: VideoPlayer,
}

impl Window {
    fn frame(&mut self, events: Vec<Event>) {
        let input = RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, SIZE)),
            events,
            ..Default::default()
        };
        let player = &mut self.player;
        let mut output = self.ctx.run_ui(input, |ui| {
            ui.spacing_mut().item_spacing = egui::Vec2::ZERO;
            player.show(ui, SIZE);
        });
        output.textures_delta.clear();
        std::thread::sleep(Duration::from_millis(5));
    }

    fn click(&mut self, at: Pos2) {
        let button = |pressed| Event::PointerButton {
            pos: at,
            button: PointerButton::Primary,
            pressed,
            modifiers: Modifiers::NONE,
        };
        self.frame(vec![Event::PointerMoved(at)]);
        self.frame(vec![button(true)]);
        self.frame(vec![button(false)]);
    }

    fn until(&mut self, what: &str, done: impl Fn(&VideoPlayer) -> bool) {
        let deadline = Instant::now() + Duration::from_secs(20);
        while !done(&self.player) {
            assert!(
                Instant::now() < deadline,
                "{what}: state {:?}, position {:?}",
                self.player.state(),
                self.player.position()
            );
            self.frame(Vec::new());
        }
    }
}

#[test]
fn audio_only_plays_pauses_seeks_and_mutes_from_the_widget_at_phone_width() {
    let dir = tempfile::tempdir().expect("dir");
    let Some(url) = tone(dir.path()) else {
        return;
    };
    lumina_video_core::audio_output::set_null_output(true);
    let mut window = Window {
        ctx: egui::Context::default(),
        player: VideoPlayer::new(url).with_loop(true),
    };
    window.until("ready", |p| matches!(p.state(), VideoState::Ready));

    let bar = VideoControlsConfig::default().bar_height;
    let button = bar - 16.0;
    let row = SIZE.y - bar / 2.0;
    let play = pos2(8.0 + button / 2.0, row);
    let mute_left = SIZE.x - 2.0 * button - 12.0;
    let mute = pos2(mute_left + button / 2.0, row);
    let seek_left = 16.0 + button;
    let seek_right = mute_left - button - 4.0 - 80.0 - 16.0;

    window.click(play);
    window.until("play", |p| p.position() > Duration::from_millis(300));

    window.click(play);
    assert!(!window.player.is_playing());
    let held = window.player.position();
    window.frame(Vec::new());
    assert_eq!(window.player.position(), held);

    window.click(pos2(seek_left + (seek_right - seek_left) * 0.75, row));
    let landed = window.player.position();
    assert!(
        (Duration::from_millis(5500)..Duration::from_millis(6500)).contains(&landed),
        "{landed:?}"
    );

    window.click(mute);
    assert!(window.player.is_muted());

    window.click(play);
    for round in ["first loop", "second loop"] {
        window.until(round, |p| p.position() > Duration::from_secs(7));
        window.until(round, |p| {
            (Duration::from_millis(100)..Duration::from_secs(3)).contains(&p.position())
        });
    }
}
