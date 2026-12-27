#![cfg(all(
    target_os = "linux",
    target_pointer_width = "64",
    feature = "hwmedia",
    feature = "ffmpeg"
))]

mod common;
#[path = "common/playback.rs"]
mod playback;

use std::sync::Arc;

use hwmedia::{EmptyBackend, NvidiaBackend};
use lumina_video_core::capabilities::{open_gpu, GpuSelection};
use lumina_video_core::colour::{ColourInfo, DisplayCaps, Matrix, Primaries, Range, Transfer};
use lumina_video_core::decode_path::DecodePath;
use lumina_video_core::gpu_video::{ColorParams, VideoRenderer};
use lumina_video_core::media_backend::MediaProviders;
use lumina_video_core::media_decoder::MediaVideoDecoder;
use lumina_video_core::video::{CpuFrame, DecodedFrame, PixelFormat, Plane, VideoDecoderBackend};

use playback::{providers_with_backend, render, FRAMES, H, W};

fn open_nvidia(masked: wgpu::Features) -> Option<(wgpu::Device, wgpu::Queue, NvidiaBackend)> {
    let instance = wgpu::Instance::default();
    let adapters = pollster::block_on(instance.enumerate_adapters(wgpu::Backends::VULKAN));
    let (bus, backend) = adapters.iter().find_map(|a| {
        let bus = a.get_info().device_pci_bus_id;
        let target = hwmedia::DeviceTarget {
            uuid: None,
            pci_bus_id: Some(bus.clone()),
            luid: None,
            registry_id: None,
        };
        let backend = NvidiaBackend::probe_device(&target).ok()?;
        Some((bus, backend))
    })?;
    let selection = GpuSelection {
        pci_bus: Some(bus),
        masked,
    };
    let (_, device, queue) = open_gpu(&instance, None, &selection).expect("open the NVIDIA GPU");
    Some((device, queue, backend))
}

fn a_device_that_cannot_share_memory_copies_through_the_pinned_route(
    clip: &str,
    nvdec: Arc<MediaProviders>,
    software: Arc<MediaProviders>,
) {
    let mut hardware = MediaVideoDecoder::open(clip, nvdec).expect("nvdec");
    let frame = hardware.decode_next().expect("decode").expect("a frame");
    let cpu = MediaVideoDecoder::open(clip, software)
        .expect("cpu")
        .decode_next()
        .expect("decode")
        .expect("a frame");
    let DecodedFrame::Cpu(planar) = &cpu.frame else {
        panic!("expected a CPU frame");
    };
    let packed = DecodedFrame::Cpu(as_p010(planar));
    let (device, queue, _) =
        open_nvidia(wgpu::Features::VULKAN_EXTERNAL_MEMORY_FD).expect("the same GPU");
    let renderer = VideoRenderer::new(&device, wgpu::TextureFormat::Rgba8Unorm).expect("renderer");
    let bridged = renderer
        .import_frame(&device, &queue, &frame.frame, None)
        .expect("the pinned route");
    assert!(!bridged.is_zero_copy(), "a copy was reported as zero copy");
    let stats = renderer.cuda_bridge_stats().expect("bridge stats");
    assert_eq!((stats.opaque_frames, stats.pinned_cpu_frames), (0, 1));
    assert!(
        stats
            .last_refusal
            .as_deref()
            .is_some_and(|why| why.contains("VULKAN_EXTERNAL_MEMORY_FD")),
        "{stats:?}"
    );
    let uploaded = renderer
        .import_frame(&device, &queue, &packed, Some(bridged))
        .expect("upload");
    assert!(
        !uploaded.holds_surface_owner(),
        "a CPU frame was written into the bridge's own planes"
    );
}

fn components(format: wgpu::TextureFormat, pixels: &[u8]) -> Vec<u16> {
    if format != wgpu::TextureFormat::Rgb10a2Unorm {
        return pixels.iter().map(|v| u16::from(*v)).collect();
    }
    pixels
        .as_chunks::<4>()
        .0
        .iter()
        .flat_map(|p| {
            let v = u32::from_le_bytes(*p);
            [v, v >> 10, v >> 20].map(|c| (c & 0x3ff) as u16)
        })
        .collect()
}

fn as_p010(planar: &CpuFrame) -> CpuFrame {
    assert_eq!(planar.format, PixelFormat::Yuv420p10);
    let row = |plane: usize, y: u32, width: u32| {
        let p = planar.plane(plane).expect("plane");
        let start = y as usize * p.stride;
        p.data[start..start + width as usize * 2]
            .as_chunks::<2>()
            .0
            .iter()
            .map(|c| u16::from_le_bytes(*c) << 6)
    };
    let (width, height) = (planar.width, planar.height);
    let (cw, ch) = (width.div_ceil(2), height.div_ceil(2));
    let luma = (0..height)
        .flat_map(|y| row(0, y, width))
        .flat_map(u16::to_le_bytes)
        .collect();
    let chroma = (0..ch)
        .flat_map(|y| row(1, y, cw).zip(row(2, y, cw)))
        .flat_map(|(u, v)| [u, v])
        .flat_map(u16::to_le_bytes)
        .collect();
    CpuFrame::new(
        PixelFormat::P010,
        width,
        height,
        vec![
            Plane {
                data: luma,
                stride: width as usize * 2,
            },
            Plane {
                data: chroma,
                stride: cw as usize * 4,
            },
        ],
    )
}

fn difference(format: wgpu::TextureFormat, a: &[u8], b: &[u8]) -> (u16, usize) {
    components(format, a)
        .into_iter()
        .zip(components(format, b))
        .fold((0, 0), |(worst, off), (a, b)| {
            (worst.max(a.abs_diff(b)), off + usize::from(a != b))
        })
}

#[test]
fn ten_bit_nvdec_frames_stay_on_the_gpu_and_look_like_the_software_path() {
    let Some((device, queue, backend)) = open_nvidia(wgpu::Features::empty()) else {
        eprintln!("no NVIDIA GPU here, skipping");
        return;
    };
    if !common::ffmpeg_available() {
        return;
    }
    let nvdec = providers_with_backend(Arc::new(backend));
    let software = providers_with_backend(Arc::new(EmptyBackend::new("none")));
    let colour = ColourInfo {
        primaries: Primaries::Bt2020,
        transfer: Transfer::Pq,
        matrix: Matrix::Bt2020NonConstant,
        range: Range::Limited,
        bit_depth: 10,
        mastering: None,
        content_light: None,
        dynamic: None,
        dolby_vision: None,
        width: W,
    };
    let outputs = [
        (
            "SDR tone mapped",
            wgpu::TextureFormat::Rgba8Unorm,
            DisplayCaps::sdr(),
        ),
        (
            "HDR10",
            wgpu::TextureFormat::Rgb10a2Unorm,
            DisplayCaps::hdr10(1000.0),
        ),
    ];
    let dir = common::scratch_dir("nvdec-ten-bit");
    for (name, encoder) in [
        ("hevc.mkv", "libx265"),
        ("vp9.webm", "libvpx-vp9"),
        ("av1.mkv", "libsvtav1"),
    ] {
        let clip = dir.join(name);
        let status = std::process::Command::new("ffmpeg")
            .args(["-v", "error", "-y", "-f", "lavfi", "-i"])
            .arg(format!("testsrc2=size={W}x{H}:rate=30"))
            .args(["-frames:v", &FRAMES.to_string(), "-vf"])
            .arg("format=yuv420p10le,setparams=color_primaries=bt2020:color_trc=smpte2084:colorspace=bt2020nc:range=tv")
            .args(["-c:v", encoder])
            .arg(&clip)
            .status()
            .expect("ffmpeg");
        assert!(status.success(), "{encoder} failed");
        let clip = clip.to_string_lossy().into_owned();
        for (label, format, display) in outputs {
            let renderer = VideoRenderer::new(&device, format).expect("renderer");
            renderer.set_color_params(
                &queue,
                ColorParams::from_colour(&colour, &display).expect("colour plan"),
            );
            let upload = |frame: &DecodedFrame| {
                renderer
                    .import_frame(&device, &queue, frame, None)
                    .expect("upload")
            };
            let mut hardware = MediaVideoDecoder::open(&clip, nvdec.clone()).expect("nvdec");
            let mut reference = MediaVideoDecoder::open(&clip, software.clone()).expect("cpu");
            assert!(
                matches!(hardware.decode_path().path, DecodePath::Hardware { .. }),
                "{name}: {:?}",
                hardware.decode_path()
            );
            let (mut frames, mut worst, mut off, mut layouts) = (0, 0u16, 0usize, 0u16);
            while let Some(frame) = hardware.decode_next().expect("nvdec decode") {
                let expected = reference
                    .decode_next()
                    .expect("cpu decode")
                    .expect("the software path ended early");
                assert_eq!(frame.pts, expected.pts, "{name}");
                assert!(
                    matches!(frame.frame, DecodedFrame::Cuda(_)),
                    "{name}: {:?}",
                    hardware.decode_path()
                );
                assert_eq!(frame.frame.format(), PixelFormat::P010, "{name}");
                let DecodedFrame::Cpu(planar) = &expected.frame else {
                    panic!("{name}: expected a CPU frame");
                };
                let bridged = renderer
                    .import_frame(&device, &queue, &frame.frame, None)
                    .expect("bridge");
                assert!(bridged.is_zero_copy(), "{name} took a CPU copy");
                let packed = DecodedFrame::Cpu(as_p010(planar));
                let [got, want, own] = [&bridged, &upload(&packed), &upload(&expected.frame)]
                    .map(|t| render(&device, &queue, &renderer, format, t));
                let (frame_worst, frame_off) = difference(format, &got, &want);
                worst = worst.max(frame_worst);
                off += frame_off;
                layouts = layouts.max(difference(format, &want, &own).0);
                frames += 1;
            }
            let stats = renderer.cuda_bridge_stats().expect("bridge stats");
            println!(
                "{name} {label}: {frames} frames, worst difference {worst}, {off} values differ, the CPU path's own P010 and planar layouts differ by up to {layouts}, {stats:?}"
            );
            assert_eq!(frames, FRAMES, "{name}");
            assert_eq!(stats.opaque_frames as usize, FRAMES, "{name}");
            assert_eq!(stats.pinned_cpu_frames, 0, "{name}");
            assert_eq!(off, 0, "{name} {label}: {worst} code values apart");
        }
    }
    a_device_that_cannot_share_memory_copies_through_the_pinned_route(
        &dir.join("hevc.mkv").to_string_lossy(),
        nvdec,
        software,
    );
    std::fs::remove_dir_all(dir).ok();
}
