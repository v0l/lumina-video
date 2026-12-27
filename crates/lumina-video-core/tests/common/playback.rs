use std::sync::Arc;

use lumina_video_core::gpu_video::{VideoRenderer, VideoTexture};
use lumina_video_core::hwmedia_video::HwmediaVideoProvider;
use lumina_video_core::media_backend::{default_providers, MediaProviders};

pub const W: u32 = 320;
pub const H: u32 = 240;
pub const FRAMES: usize = 30;

pub fn providers() -> Arc<MediaProviders> {
    Arc::new(default_providers().expect("providers"))
}

pub fn providers_with_backend(backend: Arc<dyn hwmedia::Backend>) -> Arc<MediaProviders> {
    let mut p = providers();
    let inner = Arc::get_mut(&mut p).expect("unique providers");
    inner.hardware_video.clear();
    inner
        .hardware_video
        .push(Arc::new(HwmediaVideoProvider::with_backend(backend)));
    p
}

pub fn render(
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    renderer: &VideoRenderer,
    format: wgpu::TextureFormat,
    tex: &VideoTexture,
) -> Vec<u8> {
    let target = device.create_texture(&wgpu::TextureDescriptor {
        label: None,
        size: wgpu::Extent3d {
            width: W,
            height: H,
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format,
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
        wgpu::TexelCopyTextureInfo {
            texture: &target,
            mip_level: 0,
            origin: wgpu::Origin3d::ZERO,
            aspect: wgpu::TextureAspect::All,
        },
        wgpu::TexelCopyBufferInfo {
            buffer: &readback,
            layout: wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(W * 4),
                rows_per_image: Some(H),
            },
        },
        wgpu::Extent3d {
            width: W,
            height: H,
            depth_or_array_layers: 1,
        },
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
