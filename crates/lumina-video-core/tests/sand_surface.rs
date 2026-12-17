#![cfg(all(target_os = "linux", feature = "hwmedia"))]

use std::io::Write;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::sync::Arc;

use hwmedia::sand::{drm_modifier, Crop, SandLayout};
use lumina_video_core::gpu_video::{ColorParams, VideoRenderer};
use lumina_video_core::video::{
    CpuFrame, DecodedFrame, DmaBufPlane, LinuxGpuSurface, PixelFormat, Plane,
};

const TARGET: wgpu::TextureFormat = wgpu::TextureFormat::Rgba8Unorm;

fn lavapipe(sixteen_bit: bool) -> (wgpu::Device, wgpu::Queue) {
    std::env::set_var("VK_ICD_FILENAMES", "/usr/share/vulkan/icd.d/lvp_icd.json");
    std::env::set_var("__EGL_VENDOR_LIBRARY_FILENAMES", "/nonexistent");
    let instance = wgpu::Instance::new(wgpu::InstanceDescriptor {
        backends: wgpu::Backends::VULKAN,
        ..wgpu::InstanceDescriptor::new_without_display_handle()
    });
    let adapter = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
        force_fallback_adapter: false,
        ..Default::default()
    }))
    .expect("lavapipe adapter");
    assert!(adapter.get_info().name.to_lowercase().contains("llvmpipe"));
    let wanted = if sixteen_bit {
        wgpu::Features::TEXTURE_FORMAT_16BIT_NORM
    } else {
        wgpu::Features::empty()
    };
    pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor {
        required_features: adapter.features() & wanted,
        ..Default::default()
    }))
    .expect("lavapipe device")
}

fn memfd(bytes: &[u8]) -> OwnedFd {
    // SAFETY: memfd_create takes a NUL terminated name and flags and returns a new descriptor or -1.
    let raw = unsafe { libc::memfd_create(c"lumina-sand".as_ptr(), libc::MFD_CLOEXEC) };
    assert!(raw >= 0, "memfd_create");
    // SAFETY: raw is a fresh descriptor that nothing else owns.
    let fd = unsafe { OwnedFd::from_raw_fd(raw) };
    std::fs::File::from(fd.try_clone().expect("dup"))
        .write_all(bytes)
        .expect("fill");
    fd
}

fn gradient(width: usize, rows: usize, depth: u8, salt: usize) -> Vec<u16> {
    let max = (1usize << depth) - 1;
    (0..width * rows)
        .map(|i| (((i % width) * 7 + (i / width) * 3 + salt) % max) as u16)
        .collect()
}

struct Case {
    layout: SandLayout,
    width: u32,
    height: u32,
    luma: Vec<u8>,
    chroma: Vec<u8>,
}

fn case(depth: u8, width: usize, height: usize, col_height: usize) -> Case {
    let layout = SandLayout {
        bit_depth: depth,
        col_height,
    };
    let chroma_rows = height.div_ceil(2);
    let chroma_width = width.div_ceil(2) * 2;
    Case {
        layout,
        width: width as u32,
        height: height as u32,
        luma: layout.tile(width, &gradient(width, height, depth, 5), height, false),
        chroma: layout.tile(
            chroma_width,
            &gradient(chroma_width, chroma_rows, depth, 11),
            chroma_rows,
            true,
        ),
    }
}

fn format_of(layout: SandLayout) -> PixelFormat {
    if layout.wide() {
        PixelFormat::P010
    } else {
        PixelFormat::Nv12
    }
}

fn cpu_frame(c: &Case) -> DecodedFrame {
    let crop = Crop {
        left: 0,
        top: 0,
        width: c.width as usize,
        height: c.height as usize,
    };
    let hwmedia::FrameData::Cpu { planes, .. } = c.layout.detile(&c.luma, &c.chroma, crop) else {
        panic!("cpu frame");
    };
    let bytes = if c.layout.wide() { 2 } else { 1 };
    let stride = c.width as usize * bytes;
    let mut luma = planes.into_iter().next().expect("plane").data;
    let chroma = luma.split_off(stride * c.height as usize);
    DecodedFrame::Cpu(CpuFrame::new(
        format_of(c.layout),
        c.width,
        c.height,
        vec![
            Plane { data: luma, stride },
            Plane {
                data: chroma,
                stride,
            },
        ],
    ))
}

fn sand_frame(c: &Case) -> DecodedFrame {
    let fds = [memfd(&c.luma), memfd(&c.chroma)];
    let planes = fds
        .iter()
        .zip([&c.luma, &c.chroma])
        .map(|(fd, bytes)| DmaBufPlane {
            fd: fd.as_raw_fd(),
            offset: 0,
            stride: (c.layout.col_height * c.layout.column_bytes()) as u32,
            size: bytes.len() as u64,
        })
        .collect();
    // SAFETY: the owner holds both memfds for as long as the surface lives.
    let surface = unsafe {
        LinuxGpuSurface::new(
            planes,
            c.width,
            c.height,
            format_of(c.layout),
            drm_modifier(c.layout.col_height),
            false,
            None,
            Arc::new(fds),
        )
    };
    DecodedFrame::Linux(surface)
}

fn render(
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    renderer: &VideoRenderer,
    frame: &DecodedFrame,
    width: u32,
    height: u32,
) -> (Vec<u8>, bool) {
    let tex = renderer
        .import_frame(device, queue, frame, None)
        .expect("import");
    let zero_copy = tex.is_zero_copy();
    let target = device.create_texture(&wgpu::TextureDescriptor {
        label: None,
        size: wgpu::Extent3d {
            width,
            height,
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
    let row = (width * 4).next_multiple_of(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT);
    let readback = device.create_buffer(&wgpu::BufferDescriptor {
        label: None,
        size: u64::from(row * height),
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
        renderer.draw(&mut pass, &tex);
    }
    enc.copy_texture_to_buffer(
        target.as_image_copy(),
        wgpu::TexelCopyBufferInfo {
            buffer: &readback,
            layout: wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(row),
                rows_per_image: Some(height),
            },
        },
        wgpu::Extent3d {
            width,
            height,
            depth_or_array_layers: 1,
        },
    );
    queue.submit([enc.finish()]);
    let slice = readback.slice(..);
    let (tx, rx) = std::sync::mpsc::channel();
    slice.map_async(wgpu::MapMode::Read, move |r| {
        let _ = tx.send(r);
    });
    device
        .poll(wgpu::PollType::wait_indefinitely())
        .expect("poll");
    rx.recv().expect("map").expect("map ok");
    let pixels = slice.get_mapped_range().expect("mapped").to_vec();
    (pixels, zero_copy)
}

#[test]
fn a_linear_p010_dmabuf_surface_renders_the_same_pixels_as_the_cpu_route() {
    let (width, height) = (64u32, 48u32);
    let stride = width as usize * 2;
    let samples = |rows: usize, salt: usize| -> Vec<u8> {
        gradient(width as usize, rows, 10, salt)
            .into_iter()
            .flat_map(|v| (v << 6).to_le_bytes())
            .collect()
    };
    let luma = samples(height as usize, 5);
    let chroma = samples(height as usize / 2, 11);
    let cpu = DecodedFrame::Cpu(CpuFrame::new(
        PixelFormat::P010,
        width,
        height,
        vec![
            Plane {
                data: luma.clone(),
                stride,
            },
            Plane {
                data: chroma.clone(),
                stride,
            },
        ],
    ));
    let fds = [memfd(&luma), memfd(&chroma)];
    let planes = fds
        .iter()
        .zip([&luma, &chroma])
        .map(|(fd, bytes)| DmaBufPlane {
            fd: fd.as_raw_fd(),
            offset: 0,
            stride: stride as u32,
            size: bytes.len() as u64,
        })
        .collect();
    // SAFETY: the owner holds both memfds for as long as the surface lives.
    let surface = DecodedFrame::Linux(unsafe {
        LinuxGpuSurface::new(
            planes,
            width,
            height,
            PixelFormat::P010,
            0,
            false,
            None,
            Arc::new(fds),
        )
    });
    let (device, queue) = lavapipe(true);
    let renderer = VideoRenderer::new(&device, TARGET).expect("renderer");
    renderer.set_color_params(&queue, ColorParams::default());
    let (from_cpu, _) = render(&device, &queue, &renderer, &cpu, width, height);
    let (from_dmabuf, zero_copy) = render(&device, &queue, &renderer, &surface, width, height);
    assert!(zero_copy, "the P010 DMABuf took a CPU copy");
    assert!(
        from_cpu == from_dmabuf,
        "the P010 DMABuf renders differently from the CPU route"
    );
}

#[test]
fn a_sand_dmabuf_surface_renders_the_same_pixels_as_the_cpu_route() {
    for sixteen_bit in [true, false] {
        let (device, queue) = lavapipe(sixteen_bit);
        let renderer = VideoRenderer::new(&device, TARGET).expect("renderer");
        renderer.set_color_params(&queue, ColorParams::default());
        for (depth, width, height, col_height) in [
            (8u8, 320usize, 240usize, 256usize),
            (10, 200, 70, 96),
            (10, 384, 160, 160),
        ] {
            let c = case(depth, width, height, col_height);
            let (cpu, cpu_zero_copy) = render(
                &device,
                &queue,
                &renderer,
                &cpu_frame(&c),
                c.width,
                c.height,
            );
            let (gpu, gpu_zero_copy) = render(
                &device,
                &queue,
                &renderer,
                &sand_frame(&c),
                c.width,
                c.height,
            );
            assert!(!cpu_zero_copy);
            assert!(gpu_zero_copy, "{depth} bit sand surface took a CPU copy");
            assert!(
                cpu == gpu,
                "{depth} bit {width}x{height} sixteen_bit={sixteen_bit}: the SAND surface renders differently from the CPU route"
            );
        }
    }
}
