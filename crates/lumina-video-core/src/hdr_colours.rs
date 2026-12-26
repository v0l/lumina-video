use serde_json::{json, Value};

use crate::colour::{OutputEncoding, Transfer};
use crate::gpu_video::{ColorParams, VideoRenderer};
use crate::tonemap::ToneParams;
use crate::video::{CpuFrame, DecodedFrame, PixelFormat, Plane};

pub const PEAK_NITS: f32 = 400.0;

pub fn tone() -> ToneParams {
    ToneParams {
        source: Transfer::Pq,
        output: OutputEncoding::Pq,
        tone_map: true,
        gamut: false,
        source_peak: 787.0,
        source_min: 0.005,
        target_peak: PEAK_NITS,
        target_min: 0.0,
        sdr_white: 203.0,
        hlg_gamma: 1.2,
    }
}

pub fn colours(bits: u8) -> Vec<(&'static str, u16, u16, u16)> {
    if bits == 8 {
        vec![
            ("red", 74, 97, 240),
            ("green", 164, 47, 25),
            ("blue", 29, 240, 119),
            ("white", 235, 128, 128),
        ]
    } else {
        vec![
            ("red", 294, 387, 960),
            ("green", 658, 189, 100),
            ("blue", 116, 960, 476),
            ("white", 940, 512, 512),
        ]
    }
}

fn plane_u8(v: &[u8], width: usize) -> Plane {
    Plane {
        data: v.to_vec(),
        stride: width,
    }
}

fn plane_u16(v: &[u16], width: usize) -> Plane {
    Plane {
        data: v.iter().flat_map(|s| s.to_le_bytes()).collect(),
        stride: width * 2,
    }
}

pub fn solid_frame(bits: u8, y: u16, cb: u16, cr: u16, w: u32, h: u32) -> CpuFrame {
    let cw = (w.div_ceil(2) * h.div_ceil(2)) as usize;
    if bits == 8 {
        CpuFrame::new(
            PixelFormat::Nv12,
            w,
            h,
            vec![
                plane_u8(&vec![y as u8; (w * h) as usize], w as usize),
                plane_u8(
                    &(0..cw)
                        .flat_map(|_| [cb as u8, cr as u8])
                        .collect::<Vec<u8>>(),
                    (w / 2) as usize,
                ),
            ],
        )
    } else {
        let big = |v: u16| v << 6;
        CpuFrame::new(
            PixelFormat::P010,
            w,
            h,
            vec![
                plane_u16(&vec![big(y); (w * h) as usize], w as usize),
                plane_u16(
                    &(0..cw)
                        .flat_map(|_| [big(cb), big(cr)])
                        .collect::<Vec<u16>>(),
                    (w / 2) as usize,
                ),
            ],
        )
    }
}

pub fn cpu_codes(bits: u8, y: u16, cb: u16, cr: u16, t: &ToneParams) -> [f64; 3] {
    let (y0, k, c0, m) = if bits == 8 {
        (16.0f64, 219.0f64, 128.0f64, 224.0f64)
    } else {
        (64.0, 876.0, 512.0, 896.0)
    };
    let yn = (f64::from(y) - y0) / k;
    let cbn = (f64::from(cb) - c0) / m;
    let crn = (f64::from(cr) - c0) / m;
    let r = (yn + 1.4746 * crn).clamp(0.0, 1.0);
    let g = (yn - 0.16455 * cbn - 0.57135 * crn).clamp(0.0, 1.0);
    let b = (yn + 1.8814 * cbn).clamp(0.0, 1.0);
    let out = crate::tonemap::convert([r as f32, g as f32, b as f32], t);
    [out[0] as f64, out[1] as f64, out[2] as f64].map(|c| c * 1023.0)
}

pub fn render_codes(
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    frame: &CpuFrame,
    params: ColorParams,
) -> Result<[u32; 3], String> {
    let (w, h) = (frame.width, frame.height);
    let renderer =
        VideoRenderer::new(device, wgpu::TextureFormat::Rgb10a2Unorm).map_err(|e| e.to_string())?;
    renderer.set_color_params(queue, params);
    let tex = renderer
        .import_frame(device, queue, &DecodedFrame::Cpu(frame.clone()), None)
        .map_err(|e| e.to_string())?;
    let target = device.create_texture(&wgpu::TextureDescriptor {
        label: None,
        size: wgpu::Extent3d {
            width: w,
            height: h,
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: wgpu::TextureFormat::Rgb10a2Unorm,
        usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
        view_formats: &[],
    });
    let view = target.create_view(&Default::default());
    let padded = (w * 4).div_ceil(256) * 256;
    let readback = device.create_buffer(&wgpu::BufferDescriptor {
        label: None,
        size: (padded * h) as u64,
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
                bytes_per_row: Some(padded),
                rows_per_image: Some(h),
            },
        },
        wgpu::Extent3d {
            width: w,
            height: h,
            depth_or_array_layers: 1,
        },
    );
    queue.submit([enc.finish()]);
    let slice = readback.slice(..);
    let (tx, rx) = std::sync::mpsc::channel();
    slice.map_async(wgpu::MapMode::Read, move |r| {
        let _ = tx.send(r);
    });
    let _ = device.poll(wgpu::PollType::wait_indefinitely());
    rx.recv()
        .map_err(|e| e.to_string())?
        .map_err(|e| e.to_string())?;
    let data = slice.get_mapped_range().map_err(|e| e.to_string())?;
    let at = (((h / 2) * padded) + (w / 2) * 4) as usize;
    let v = u32::from_le_bytes([data[at], data[at + 1], data[at + 2], data[at + 3]]);
    Ok([v & 0x3ff, (v >> 10) & 0x3ff, (v >> 20) & 0x3ff])
}

pub fn report(
    adapter: &wgpu::Adapter,
    device: &wgpu::Device,
    queue: &wgpu::Queue,
) -> Result<Value, String> {
    let tone = tone();
    let params = ColorParams {
        bt2020: true,
        tone: Some(tone),
        ..ColorParams::default()
    };
    let (w, h) = (8u32, 4u32);
    let mut rows: Vec<Value> = Vec::new();
    let mut worst = 0.0f64;
    let mut ok = true;
    for bits in [8u8, 10] {
        for (name, y, cb, cr) in colours(bits) {
            let frame = solid_frame(bits, y, cb, cr, w, h);
            let got = render_codes(device, queue, &frame, params)?;
            let want = cpu_codes(bits, y, cb, cr, &tone);
            let err = got
                .iter()
                .zip(want.iter())
                .map(|(g, c)| (f64::from(*g) - c).abs())
                .fold(0.0f64, f64::max);
            worst = worst.max(err);
            let row_ok = err <= 2.0;
            ok &= row_ok;
            rows.push(json!({
                "bits": bits,
                "colour": name,
                "y": y,
                "cb": cb,
                "cr": cr,
                "got": got,
                "want": want.iter().map(|c| (c * 10.0).round() / 10.0).collect::<Vec<_>>(),
                "error": (err * 10.0).round() / 10.0,
                "ok": row_ok,
            }));
        }
    }
    let info = adapter.get_info();
    Ok(json!({
        "adapter": info.name,
        "driver": info.driver,
        "target": "Rgb10a2Unorm",
        "encoding": "Bt2100Pq",
        "peak_nits": PEAK_NITS,
        "tolerance": 2.0,
        "worst": (worst * 10.0).round() / 10.0,
        "ok": ok,
        "rows": rows,
    }))
}

pub fn probe(options: &crate::report::ProbeOptions) -> Result<crate::report::Report, String> {
    let instance = wgpu::Instance::default();
    let (adapter, device, queue) =
        crate::capabilities::open_gpu(&instance, None, &options.selection)
            .map_err(|e| format!("gpu: {e}"))?;
    let json = report(&adapter, &device, &queue)?;
    Ok(crate::report::Report { json })
}
