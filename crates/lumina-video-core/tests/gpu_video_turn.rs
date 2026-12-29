#![cfg(target_os = "linux")]

use lumina_video_core::gpu_video::{ColorParams, Placement, Turn, VideoRenderer};
use lumina_video_core::media_info::AspectMode;
use lumina_video_core::video::{CpuFrame, DecodedFrame, PixelFormat, Plane};

const TARGET: wgpu::TextureFormat = wgpu::TextureFormat::Rgba8Unorm;
const SIZE: u32 = 64;

fn headless_device() -> Option<(wgpu::Device, wgpu::Queue)> {
    std::env::set_var("VK_ICD_FILENAMES", "/usr/share/vulkan/icd.d/lvp_icd.json");
    let instance = wgpu::Instance::new(wgpu::InstanceDescriptor {
        backends: wgpu::Backends::VULKAN,
        ..wgpu::InstanceDescriptor::new_without_display_handle()
    });
    let adapter =
        pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions::default()))
            .ok()?;
    pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor::default())).ok()
}

fn draw(
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    draw: impl FnOnce(&mut wgpu::RenderPass<'_>),
) -> Vec<u8> {
    let target = device.create_texture(&wgpu::TextureDescriptor {
        label: None,
        size: wgpu::Extent3d {
            width: SIZE,
            height: SIZE,
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: TARGET,
        usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
        view_formats: &[],
    });
    let view = target.create_view(&Default::default());
    let buffer = device.create_buffer(&wgpu::BufferDescriptor {
        label: None,
        size: u64::from(SIZE * SIZE * 4),
        usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
        mapped_at_creation: false,
    });
    let mut encoder = device.create_command_encoder(&Default::default());
    {
        let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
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
        draw(&mut pass);
    }
    encoder.copy_texture_to_buffer(
        target.as_image_copy(),
        wgpu::TexelCopyBufferInfo {
            buffer: &buffer,
            layout: wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(SIZE * 4),
                rows_per_image: Some(SIZE),
            },
        },
        target.size(),
    );
    queue.submit([encoder.finish()]);
    buffer.slice(..).map_async(wgpu::MapMode::Read, |_| {});
    device.poll(wgpu::PollType::wait_indefinitely()).unwrap();
    buffer.slice(..).get_mapped_range().unwrap().to_vec()
}

#[test]
fn a_turned_picture_is_drawn_upright_and_placed_by_its_turned_shape() {
    let Some((device, queue)) = headless_device() else {
        eprintln!("no lavapipe adapter, skipping");
        return;
    };
    let renderer = VideoRenderer::new(&device, TARGET).expect("renderer");
    let (w, h) = (64u32, 32u32);
    let colours: [[u8; 4]; 4] = [
        [255, 0, 0, 255],
        [0, 255, 0, 255],
        [0, 0, 255, 255],
        [255, 255, 255, 255],
    ];
    let mut data = Vec::new();
    for y in 0..h {
        for x in 0..w {
            data.extend_from_slice(&colours[(y / (h / 2) * 2 + x / (w / 2)) as usize]);
        }
    }
    let frame = DecodedFrame::Cpu(CpuFrame::new(
        PixelFormat::Rgba,
        w,
        h,
        vec![Plane {
            data,
            stride: w as usize * 4,
        }],
    ));
    let tex = renderer
        .import_frame(&device, &queue, &frame, None)
        .expect("import");
    let [red, green, blue, white] = colours;
    for (degrees, corners) in [
        (0, [red, green, blue, white]),
        (90, [blue, red, white, green]),
        (180, [white, blue, green, red]),
        (270, [green, white, red, blue]),
        (-90, [green, white, red, blue]),
    ] {
        let turn = Turn::from_clockwise_degrees(degrees);
        let drawn = draw(&device, &queue, |pass| {
            renderer.draw_placed(
                &queue,
                pass,
                &tex,
                ColorParams {
                    full_range: true,
                    turn,
                    ..ColorParams::default()
                },
                Placement {
                    mode: AspectMode::Fit,
                    pixel_aspect: 1.0,
                    target_width: SIZE as f32,
                    target_height: SIZE as f32,
                },
            )
        });
        let pixel = |x: u32, y: u32| {
            let at = ((y * SIZE + x) * 4) as usize;
            [drawn[at], drawn[at + 1], drawn[at + 2], drawn[at + 3]]
        };
        let (across, down) = if turn.swaps_sides() {
            (SIZE / 2, SIZE)
        } else {
            (SIZE, SIZE / 2)
        };
        let (left, top) = ((SIZE - across) / 2, (SIZE - down) / 2);
        let at = |x: u32, y: u32| pixel(left + across * x / 4, top + down * y / 4);
        assert_eq!(
            [at(1, 1), at(3, 1), at(1, 3), at(3, 3)],
            corners,
            "turned {degrees}"
        );
        let bar = if turn.swaps_sides() {
            pixel(left / 2, SIZE / 2)
        } else {
            pixel(SIZE / 2, top / 2)
        };
        assert_eq!(bar, [0, 0, 0, 255], "turned {degrees}");
    }
}
