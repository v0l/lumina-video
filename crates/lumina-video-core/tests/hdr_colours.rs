#![cfg(any(target_os = "linux", target_os = "macos"))]

use lumina_video_core::gpu_video::ColorParams;
use lumina_video_core::hdr_colours::{
    colours, cpu_codes, render_codes, solid_frame, tone, PEAK_NITS,
};

fn device() -> Option<(wgpu::Adapter, wgpu::Device, wgpu::Queue)> {
    let instance = wgpu::Instance::new(wgpu::InstanceDescriptor {
        backends: wgpu::Backends::PRIMARY,
        ..wgpu::InstanceDescriptor::new_without_display_handle()
    });
    let adapter = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
        force_fallback_adapter: false,
        ..Default::default()
    }))
    .ok()?;
    let features = adapter.features() & wgpu::Features::TEXTURE_FORMAT_16BIT_NORM;
    let (device, queue) = pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor {
        required_features: features,
        ..Default::default()
    }))
    .ok()?;
    Some((adapter, device, queue))
}

#[test]
fn red_green_blue_and_white_p010_and_nv12_land_on_the_pq_codes_the_cpu_reference_gives() {
    let Some((_adapter, device, queue)) = device() else {
        return;
    };
    let t = tone();
    let params = ColorParams {
        bt2020: true,
        tone: Some(t),
        ..ColorParams::default()
    };
    for bits in [8u8, 10] {
        for (name, y, cb, cr) in colours(bits) {
            let frame = solid_frame(bits, y, cb, cr, 8, 4);
            let got = render_codes(&device, &queue, &frame, params).expect("render");
            let want = cpu_codes(bits, y, cb, cr, &t);
            for k in 0..3 {
                let error = (f64::from(got[k]) - want[k]).abs();
                assert!(
                    error <= 2.0,
                    "{bits} bit {name} channel {k}: got {} want {:.1} (peak {PEAK_NITS})",
                    got[k],
                    want[k]
                );
            }
        }
    }
}
