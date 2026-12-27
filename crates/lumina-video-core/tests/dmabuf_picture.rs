#![cfg(all(target_os = "linux", feature = "hwmedia", feature = "ffmpeg"))]

use std::path::PathBuf;
use std::sync::Arc;

use lumina_video_core::capabilities::{open_gpu, opened_gpu, GpuSelection};
use lumina_video_core::decode_open::{hardware_candidates, providers};
use lumina_video_core::decode_path::DecodePath;
use lumina_video_core::gpu_video::VideoRenderer;
use lumina_video_core::media_decoder::MediaVideoDecoder;
use lumina_video_core::video::{VideoDecoderBackend, VideoFrame};

const W: u32 = 320;
const H: u32 = 240;
const TARGET: wgpu::TextureFormat = wgpu::TextureFormat::Rgba8Unorm;
const ROUNDING_STEPS: u8 = 1;
const STREAMS: [&str; 3] = [
    "counter_h264.mkv",
    "counter_hevc.mkv",
    "counter_hevc_10bit.mkv",
];

fn open(name: &str, hardware_disabled: bool) -> MediaVideoDecoder {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(name);
    let providers = Arc::new(
        providers(hardware_candidates(), Arc::default()).expect("hardware decode candidates"),
    );
    MediaVideoDecoder::open_with(&path.to_string_lossy(), providers, hardware_disabled)
        .expect("open")
}

fn frames(decoder: &mut MediaVideoDecoder) -> impl Iterator<Item = VideoFrame> + '_ {
    std::iter::from_fn(move || decoder.decode_next().expect("decode"))
}

fn render(
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    renderer: &VideoRenderer,
    tex: &lumina_video_core::gpu_video::VideoTexture,
) -> Vec<u8> {
    let size = wgpu::Extent3d {
        width: W,
        height: H,
        depth_or_array_layers: 1,
    };
    let target = device.create_texture(&wgpu::TextureDescriptor {
        label: None,
        size,
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: TARGET,
        usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
        view_formats: &[],
    });
    let view = target.create_view(&Default::default());
    let readback = device.create_buffer(&wgpu::BufferDescriptor {
        label: None,
        size: u64::from(W * 4 * H),
        usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
        mapped_at_creation: false,
    });
    let mut enc = device.create_command_encoder(&Default::default());
    {
        let mut pass = enc.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: None,
            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                view: &view,
                depth_slice: None,
                resolve_target: None,
                ops: wgpu::Operations {
                    load: wgpu::LoadOp::Clear(wgpu::Color::BLACK),
                    store: wgpu::StoreOp::Store,
                },
            })],
            depth_stencil_attachment: None,
            timestamp_writes: None,
            occlusion_query_set: None,
            multiview_mask: None,
        });
        renderer.draw(&mut pass, tex);
    }
    enc.copy_texture_to_buffer(
        target.as_image_copy(),
        wgpu::TexelCopyBufferInfo {
            buffer: &readback,
            layout: wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(W * 4),
                rows_per_image: Some(H),
            },
        },
        size,
    );
    queue.submit([enc.finish()]);
    let slice = readback.slice(..);
    let (tx, rx) = std::sync::mpsc::channel();
    slice.map_async(wgpu::MapMode::Read, move |r| {
        tx.send(r).ok();
    });
    device
        .poll(wgpu::PollType::wait_indefinitely())
        .expect("poll");
    rx.recv().expect("map").expect("map ok");
    slice.get_mapped_range().expect("mapped").to_vec()
}

#[test]
fn hardware_frames_reach_the_gpu_without_a_copy_and_match_the_cpu_picture() {
    if std::env::var_os("HWMEDIA_VAAPI_TESTS").is_none() {
        eprintln!("skipped: set HWMEDIA_VAAPI_TESTS=1 on a machine with a VA-API device");
        return;
    }
    let instance = wgpu::Instance::default();
    for masked in [
        wgpu::Features::empty(),
        wgpu::Features::TEXTURE_FORMAT_16BIT_NORM,
    ] {
        let selection = GpuSelection {
            masked,
            ..GpuSelection::default()
        };
        let (_adapter, device, queue) = open_gpu(&instance, None, &selection).expect("gpu");
        play_every_stream(&device, &queue);
    }
}

fn play_every_stream(device: &wgpu::Device, queue: &wgpu::Queue) {
    let renderer = VideoRenderer::new(device, TARGET).expect("renderer");
    let wide_planes = device
        .features()
        .contains(wgpu::Features::TEXTURE_FORMAT_16BIT_NORM);
    for name in STREAMS {
        let sampled_directly = wide_planes || !name.contains("10bit");
        let mut hardware = open(name, false);
        let info = hardware.decode_path();
        assert!(
            matches!(info.path, DecodePath::Hardware { .. }),
            "{name}: {:?}",
            info.reason
        );
        let mut software = open(name, true);
        let mut reference = frames(&mut software);
        let mut texture = None;
        let mut reference_texture = None;
        let mut shown = 0;
        for frame in frames(&mut hardware) {
            let expected = reference.next().expect("the CPU decode has this frame");
            assert_eq!(frame.pts, expected.pts, "{name} frame {shown}");
            let tex = renderer
                .import_frame(device, queue, &frame.frame, texture.take())
                .unwrap_or_else(|e| panic!("{name} frame {shown}: {e}"));
            assert_eq!(
                tex.is_zero_copy(),
                sampled_directly,
                "{name} frame {shown}, renderer {:?}",
                opened_gpu()
            );
            let cpu = renderer
                .import_frame(device, queue, &expected.frame, reference_texture.take())
                .expect("upload");
            let got = render(device, queue, &renderer, &tex);
            let want = render(device, queue, &renderer, &cpu);
            let worst = got.iter().zip(&want).map(|(a, b)| a.abs_diff(*b)).max();
            assert!(
                worst.is_some_and(|w| w <= ROUNDING_STEPS),
                "{name} frame {shown}: pictures differ by {worst:?}"
            );
            texture = Some(tex);
            reference_texture = Some(cpu);
            shown += 1;
        }
        assert!(
            shown > 0 && reference.next().is_none(),
            "{name}: {shown} frames"
        );
    }
}
