use eframe::egui;
use lumina_video::VideoPlayer;

struct App {
    player: Option<VideoPlayer>,
}

impl eframe::App for App {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        if let Some(player) = &mut self.player {
            player.show(ui, ui.available_size());
        }
    }
}

fn main() -> eframe::Result {
    let url = std::env::args().nth(1).unwrap_or_default();
    let mut options = eframe::NativeOptions::default();
    lumina_video::request_video_features(&mut options.wgpu_options.wgpu_setup);
    eframe::run_native(
        "player",
        options,
        Box::new(|cc| {
            let player = cc.wgpu_render_state.as_ref().map(|render_state| {
                VideoPlayer::with_wgpu(url, render_state)
                    .with_autoplay(true)
                    .with_controls(true)
            });
            Ok(Box::new(App { player }))
        }),
    )
}
