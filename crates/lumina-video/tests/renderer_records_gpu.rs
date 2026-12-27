#![cfg(all(target_os = "linux", feature = "hwmedia"))]

use lumina_video::media::video_texture::VideoRenderResources;
use lumina_video_core::capabilities::opened_gpu;

#[test]
fn registering_the_widget_records_the_gpu_that_frame_routes_are_planned_for() {
    let instance = wgpu::Instance::default();
    let created = pollster::block_on(egui_wgpu::RenderState::create(
        &egui_wgpu::WgpuConfiguration::default(),
        &instance,
        None,
        egui_wgpu::RendererOptions::default(),
    ));
    let Ok(state) = created else {
        eprintln!("skipped: no GPU adapter on this machine");
        return;
    };
    VideoRenderResources::register(&state, None);
    let gpu = opened_gpu().expect("the widget recorded no GPU");
    assert_eq!(gpu.name, state.adapter.get_info().name);
}
