#![cfg(all(target_os = "linux", feature = "hwmedia"))]

use std::os::fd::AsRawFd;
use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;

use egui_wgpu::CallbackTrait;
use lumina_video::media::video_player::PendingFrame;
use lumina_video::media::video_texture::{VideoRenderCallback, VideoRenderResources};
use lumina_video_core::capabilities::opened_gpu;
use lumina_video_core::decode_open::{hardware_candidates, providers};
use lumina_video_core::media_decoder::MediaVideoDecoder;
use lumina_video_core::triple_buffer::{triple_buffer, TripleBufferWriter};
use lumina_video_core::video::{DecodedFrame, DmaBufPlane, LinuxGpuSurface, VideoDecoderBackend};

const TRIPLE_BUFFER_SLOTS: usize = 3;

fn decoded_surface() -> LinuxGpuSurface {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../lumina-video-core/tests/fixtures/counter_h264.mkv");
    let providers = Arc::new(
        providers(hardware_candidates(), Arc::default()).expect("hardware decode candidates"),
    );
    let mut decoder = MediaVideoDecoder::open(&path.to_string_lossy(), providers).expect("open");
    let frame = decoder.decode_next().expect("decode").expect("a frame");
    match frame.frame {
        DecodedFrame::Linux(surface) => surface,
        _ => panic!("the hardware frame is not a DMABuf"),
    }
}

fn prepare(
    state: &egui_wgpu::RenderState,
    surface: LinuxGpuSurface,
) -> (VideoRenderCallback, TripleBufferWriter<PendingFrame>) {
    let (writer, reader) = triple_buffer();
    let callback = VideoRenderCallback {
        texture: Default::default(),
        pending_frame_reader: reader,
        format: surface.format,
        rect: egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(320.0, 240.0)),
        fallback_logged: Arc::new(AtomicBool::new(false)),
    };
    writer.write(PendingFrame {
        frame: None,
        pixel_format: Some(surface.format),
        linux_surface: Some(surface),
        needs_recreate: true,
    });
    let screen = egui_wgpu::ScreenDescriptor {
        size_in_pixels: [320, 240],
        pixels_per_point: 1.0,
    };
    let mut encoder = state.device.create_command_encoder(&Default::default());
    let mut renderer = state.renderer.write();
    callback.prepare(
        &state.device,
        &state.queue,
        &screen,
        &mut encoder,
        &mut renderer.callback_resources,
    );
    (callback, writer)
}

fn move_on(callback: &VideoRenderCallback, writer: &TripleBufferWriter<PendingFrame>) {
    for _ in 0..TRIPLE_BUFFER_SLOTS {
        writer.write(PendingFrame::default());
        callback.pending_frame_reader.clone().read();
    }
}

#[test]
fn the_widget_keeps_the_surface_while_shown_and_reports_one_it_cannot_import() {
    if std::env::var_os("HWMEDIA_VAAPI_TESTS").is_none() {
        eprintln!("skipped: set HWMEDIA_VAAPI_TESTS=1 on a machine with a VA-API device");
        return;
    }
    let instance = wgpu::Instance::default();
    let state = pollster::block_on(egui_wgpu::RenderState::create(
        &egui_wgpu::WgpuConfiguration::default(),
        &instance,
        None,
        egui_wgpu::RendererOptions::default(),
    ))
    .expect("render state");
    VideoRenderResources::register(&state, None);
    let surface = decoded_surface();

    let held = Arc::new(surface.owner());
    let wrapped = |planes: Vec<DmaBufPlane>, owner: Arc<dyn std::any::Any + Send + Sync>| {
        // SAFETY: every owner passed here keeps the planes' file descriptors open.
        unsafe {
            LinuxGpuSurface::new(
                planes,
                surface.width,
                surface.height,
                surface.format,
                surface.modifier,
                surface.is_single_fd,
                None,
                owner,
            )
        }
    };
    let (shown, writer) = prepare(&state, wrapped(surface.planes.clone(), held.clone()));
    assert!(shown.texture.lock().is_some(), "not imported");
    move_on(&shown, &writer);
    assert!(
        Arc::strong_count(&held) > 1,
        "the surface went back to the decoder while on screen"
    );
    assert!(opened_gpu().expect("gpu").dmabuf_import.is_ok());
    drop(shown);
    assert_eq!(Arc::strong_count(&held), 1);

    let not_a_dmabuf = Arc::new(std::fs::File::open("/dev/null").expect("dev null"));
    let planes = surface
        .planes
        .iter()
        .map(|p| DmaBufPlane {
            fd: not_a_dmabuf.as_raw_fd(),
            ..p.clone()
        })
        .collect();
    let (refused, _writer) = prepare(&state, wrapped(planes, not_a_dmabuf.clone()));
    assert!(refused.texture.lock().is_none());
    assert!(opened_gpu().expect("gpu").dmabuf_import.is_err());
}
