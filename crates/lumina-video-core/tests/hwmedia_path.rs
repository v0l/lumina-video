#![cfg(all(target_os = "linux", feature = "hwmedia", feature = "ffmpeg"))]

mod common;
#[path = "common/playback.rs"]
mod playback;

use std::path::PathBuf;
use std::sync::Arc;

use hwmedia::{Codec, Direction, EmptyBackend, Media};
use lumina_video_core::decode_path::{DecodePath, DecodePathReason};
use lumina_video_core::gpu_video::{ColorParams, VideoRenderer};
use lumina_video_core::hwmedia_video::HwmediaVideoProvider;
use lumina_video_core::media_backend::MediaProviders;
use lumina_video_core::media_decoder::MediaVideoDecoder;
use lumina_video_core::video::{DecodedFrame, PixelFormat, VideoDecoderBackend, VideoState};
use playback::{providers, providers_with_backend, render, FRAMES, H, W};

const TARGET: wgpu::TextureFormat = wgpu::TextureFormat::Rgba8Unorm;

const STREAMS: [(&str, u64); 2] = [
    ("counter_h264.mkv", 0xa5d9_778e_3f64_916e),
    ("counter_hevc.mkv", 0x6834_f659_5a75_7189),
];

fn fixture(name: &str) -> String {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(name)
        .to_string_lossy()
        .into_owned()
}

fn fnv(hash: &mut u64, data: &[u8]) {
    for b in data {
        *hash = (*hash ^ u64::from(*b)).wrapping_mul(0x0100_0000_01b3);
    }
}

fn counter_from_luma(luma: impl Fn(u32, u32) -> u8) -> usize {
    (0..8).fold(0, |n, bit| {
        n | (usize::from(luma(bit * 40 + 20, 16) > 128) << bit)
    })
}

fn hardware_h264_hevc() -> bool {
    ["counter_h264.mkv", "counter_hevc.mkv"].iter().all(|name| {
        MediaVideoDecoder::open(&fixture(name), providers())
            .map(|d| matches!(d.decode_path().path, DecodePath::Hardware { .. }))
            .unwrap_or(false)
    })
}

fn scripted_hevc_backend(bit_depths: Vec<u8>) -> Arc<dyn hwmedia::Backend> {
    use hwmedia::fake::{FakeBackend, Script};
    use hwmedia::{Capabilities, CodecCaps, Implementation};
    let mut caps = Capabilities::empty("fake");
    let mut entry = CodecCaps::new(
        Media::Video,
        Direction::Decode,
        Codec::Hevc,
        Implementation::Hardware,
    );
    entry.provider = "scripted".into();
    entry.bit_depths = bit_depths;
    caps.entries.push(entry);
    FakeBackend::shared(Script::new(caps))
}

fn headless_device() -> Option<(wgpu::Device, wgpu::Queue)> {
    std::env::set_var("VK_ICD_FILENAMES", "/usr/share/vulkan/icd.d/lvp_icd.json");
    let instance = wgpu::Instance::new(wgpu::InstanceDescriptor {
        backends: wgpu::Backends::VULKAN,
        ..wgpu::InstanceDescriptor::new_without_display_handle()
    });
    let adapter = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
        force_fallback_adapter: false,
        ..Default::default()
    }))
    .ok()?;
    assert!(adapter.get_info().name.to_lowercase().contains("llvmpipe"));
    pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor::default())).ok()
}

#[test]
fn hardware_decode_reports_hardware_with_the_provider_name() {
    if !hardware_h264_hevc() {
        eprintln!("no hardware H.264 and HEVC decode here, skipping");
        return;
    }
    for (name, _) in STREAMS {
        let decoder = MediaVideoDecoder::open(&fixture(name), providers()).expect("open");
        let info = decoder.decode_path();
        match info.path {
            DecodePath::Hardware { ref backend } => {
                assert!(backend.starts_with("hwmedia:"), "{backend}")
            }
            DecodePath::Software => panic!("{name} played in software: {:?}", info.reason),
        }
    }
}

#[test]
fn no_hardware_in_the_backend_plays_software_and_says_why() {
    let backend: Arc<dyn hwmedia::Backend> = Arc::new(EmptyBackend::new("none"));
    let mut decoder = MediaVideoDecoder::open(
        &fixture("counter_h264.mkv"),
        providers_with_backend(backend),
    )
    .expect("open");
    let info = decoder.decode_path();
    assert_eq!(info.path, DecodePath::Software);
    assert!(
        matches!(&info.reason, DecodePathReason::CapabilityQuery(why) if why.contains("hwmedia")),
        "{:?}",
        info.reason
    );
    assert!(decoder.decode_next().expect("software decode").is_some());
}

#[test]
fn ten_bit_stream_takes_hardware_when_a_ten_bit_decoder_is_offered() {
    let decoder = MediaVideoDecoder::open(
        &fixture("counter_hevc_10bit.mkv"),
        providers_with_backend(scripted_hevc_backend(vec![8, 10])),
    )
    .expect("opens");
    let info = decoder.decode_path();
    assert!(
        matches!(info.path, DecodePath::Hardware { .. }),
        "{:?}",
        info.reason
    );
}

#[test]
fn ten_bit_stream_plays_software_when_only_eight_bit_is_offered() {
    let decoder = MediaVideoDecoder::open(
        &fixture("counter_hevc_10bit.mkv"),
        providers_with_backend(scripted_hevc_backend(vec![8])),
    )
    .expect("opens");
    let info = decoder.decode_path();
    assert_eq!(info.path, DecodePath::Software);
    assert!(
        matches!(&info.reason, DecodePathReason::CapabilityQuery(why) if why.contains("bit depth 10")),
        "{:?}",
        info.reason
    );
}

#[test]
fn a_ten_bit_stream_follows_the_fake_backend_capability_table_in_the_decode_path() {
    use hwmedia::fake::{FakeBackend, Script};
    use hwmedia::{Capabilities, CodecCaps, Implementation};
    for (offered, hardware) in [(vec![8u8, 10], true), (vec![8], false)] {
        let mut caps = Capabilities::empty("fake");
        let mut entry = CodecCaps::new(
            Media::Video,
            Direction::Decode,
            Codec::Hevc,
            Implementation::Hardware,
        );
        entry.provider = "nvdec".into();
        entry.bit_depths = offered.clone();
        caps.entries.push(entry);
        let decoder = MediaVideoDecoder::open(
            &fixture("counter_hevc_10bit.mkv"),
            providers_with_backend(FakeBackend::shared(Script::new(caps))),
        )
        .expect("open");
        let info = decoder.decode_path();
        if hardware {
            assert_eq!(
                info.path,
                DecodePath::Hardware {
                    backend: "hwmedia:nvdec".into()
                },
                "{offered:?}: {:?}",
                info.reason
            );
            continue;
        }
        assert_eq!(info.path, DecodePath::Software, "{offered:?}");
        assert_eq!(
            info.reason,
            DecodePathReason::CapabilityQuery(
                "hwmedia: Capability refused: Unsupported: bit depth 10 is not in [8]".into()
            )
        );
    }
}

#[test]
fn a_stream_the_hardware_refuses_mid_playback_falls_back_to_software_with_hwmedia_s_reason() {
    use hwmedia::fake::{FakeBackend, Script};
    use hwmedia::{Capabilities, CodecCaps, Error, Implementation, Layer};
    let reason = "explicit weighted prediction is not decoded bit exactly by the stateless V4L2 decoders measured so far, so the stream is refused rather than shown corrupt";
    let mut caps = Capabilities::empty("fake");
    let mut entry = CodecCaps::new(
        Media::Video,
        Direction::Decode,
        Codec::Hevc,
        Implementation::Hardware,
    );
    entry.provider = "v4l2-stateless".into();
    entry.bit_depths = vec![8, 10];
    caps.entries.push(entry);
    let mut script = Script::new(caps);
    script.fail_at_submit = Some(2);
    script.failure = Error::unsupported(Layer::Backend, reason);
    let mut decoder = MediaVideoDecoder::open(
        &fixture("counter_hevc.mkv"),
        providers_with_backend(FakeBackend::shared(script)),
    )
    .expect("open");
    assert!(
        matches!(&decoder.decode_path().path, DecodePath::Hardware { backend } if backend == "hwmedia:v4l2-stateless"),
        "{:?}",
        decoder.decode_path()
    );
    let mut frames = 0;
    while let Some(_frame) = decoder
        .decode_next()
        .expect("playback continues in software")
    {
        frames += 1;
    }
    let info = decoder.decode_path();
    assert_eq!(info.path, DecodePath::Software);
    assert!(
        matches!(&info.reason, DecodePathReason::HardwareFailedDuringPlayback(why) if why.contains("weighted prediction")),
        "{:?}",
        info.reason
    );
    assert_eq!(
        frames, FRAMES,
        "every picture is shown once across the hand over"
    );
}

#[test]
fn host_can_turn_hardware_off() {
    let decoder = MediaVideoDecoder::open_with(&fixture("counter_h264.mkv"), providers(), true)
        .expect("open");
    let info = decoder.decode_path();
    assert_eq!(info.path, DecodePath::Software);
    assert_eq!(info.reason, DecodePathReason::HardwareDisabledByHost);
}

#[test]
fn core_player_plays_through_hwmedia_and_reports_the_decode_path() {
    use lumina_video_core::player::CorePlayer;
    use std::time::{Duration, Instant};

    if !hardware_h264_hevc() {
        eprintln!("no hardware H.264 and HEVC decode here, skipping");
        return;
    }
    std::env::set_var("EGUI_VID_FAKE_AUDIO", "1");
    let mut player = CorePlayer::new(format!("file://{}", fixture("counter_h264.mkv")));
    player.init_decoder();
    let deadline = Instant::now() + Duration::from_secs(20);
    while !player.check_init_complete() {
        assert!(Instant::now() < deadline, "init timed out");
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(
        !matches!(player.state(), VideoState::Error(_)),
        "{:?}",
        player.state()
    );
    let info = player.decode_path().expect("decode path");
    assert!(
        matches!(&info.path, DecodePath::Hardware { backend } if backend.starts_with("hwmedia:")),
        "{info:?}"
    );
    player.play_with_muted(true);
    let mut counters = Vec::new();
    while counters.len() < 5 {
        assert!(Instant::now() < deadline, "no frames, got {counters:?}");
        if let Some(frame) = player.poll_new_frame() {
            let DecodedFrame::Cpu(cpu) = &frame.frame else {
                panic!("expected a CPU frame");
            };
            let y = &cpu.planes[0];
            counters.push(counter_from_luma(|x, yy| {
                y.data[yy as usize * y.stride + x as usize]
            }));
        } else {
            std::thread::sleep(Duration::from_millis(5));
        }
    }
    assert_eq!(counters[0], 0);
    assert!(counters.windows(2).all(|w| w[1] > w[0]), "{counters:?}");
}

#[cfg(target_pointer_width = "64")]
fn codes(frame: &DecodedFrame) -> Vec<u16> {
    let DecodedFrame::Cpu(cpu) = frame else {
        panic!("expected a CPU frame");
    };
    let (bytes, shift) = match cpu.format {
        PixelFormat::Nv12 | PixelFormat::Yuv420p => (1, 0),
        PixelFormat::P010 => (2, 6),
        PixelFormat::Yuv420p10 => (2, 0),
        other => panic!("{other:?}"),
    };
    let plane = |index: usize, width: u32, height: u32| -> Vec<u16> {
        let p = cpu.plane(index).expect("plane");
        (0..height as usize)
            .flat_map(|y| p.data[y * p.stride..][..width as usize * bytes].chunks(bytes))
            .map(|c| c.iter().rev().fold(0u16, |v, b| (v << 8) | u16::from(*b)) >> shift)
            .collect()
    };
    let (cw, ch) = (cpu.width.div_ceil(2), cpu.height.div_ceil(2));
    let mut out = plane(0, cpu.width, cpu.height);
    match cpu.format {
        PixelFormat::Nv12 | PixelFormat::P010 => out.extend(plane(1, cw * 2, ch)),
        _ => out.extend(
            plane(1, cw, ch)
                .into_iter()
                .zip(plane(2, cw, ch))
                .flat_map(|(u, v)| [u, v]),
        ),
    }
    out
}

#[cfg(target_pointer_width = "64")]
#[test]
fn vp9_and_av1_on_nvdec_give_the_software_path_s_pixels_when_no_gpu_was_opened() {
    let Ok(backend) = hwmedia::NvidiaBackend::probe_ordinal(0) else {
        eprintln!("no NVIDIA GPU here, skipping");
        return;
    };
    if !common::ffmpeg_available() {
        return;
    }
    let nvdec = providers_with_backend(Arc::new(backend));
    let software = providers_with_backend(Arc::new(EmptyBackend::new("none")));
    let dir = common::scratch_dir("nvdec-cpu-output");
    for (name, encoder, pix_fmt) in [
        ("vp9-8.webm", "libvpx-vp9", "yuv420p"),
        ("vp9-10.webm", "libvpx-vp9", "yuv420p10le"),
        ("av1-8.mkv", "libsvtav1", "yuv420p"),
        ("av1-10.mkv", "libsvtav1", "yuv420p10le"),
    ] {
        let clip = dir.join(name);
        let status = std::process::Command::new("ffmpeg")
            .args(["-v", "error", "-y", "-f", "lavfi", "-i"])
            .arg(format!("testsrc2=size={W}x{H}:rate=30"))
            .args(["-frames:v", &FRAMES.to_string(), "-pix_fmt", pix_fmt])
            .args(["-c:v", encoder, "-g", "10"])
            .arg(&clip)
            .status()
            .expect("ffmpeg");
        assert!(status.success(), "{name}");
        let clip = clip.to_string_lossy().into_owned();
        let mut hardware = MediaVideoDecoder::open(&clip, nvdec.clone()).expect("nvdec");
        let mut reference = MediaVideoDecoder::open(&clip, software.clone()).expect("cpu");
        let mut frames = 0;
        while let Some(frame) = hardware.decode_next().expect("nvdec decode") {
            let expected = reference
                .decode_next()
                .expect("cpu decode")
                .expect("the software path ended early");
            assert_eq!(frame.pts, expected.pts, "{name}");
            assert!(codes(&frame.frame) == codes(&expected.frame), "{name}");
            frames += 1;
        }
        assert_eq!(frames, FRAMES, "{name}");
        let middle = std::time::Duration::from_millis(500);
        hardware.seek(middle).expect("nvdec seek");
        reference.seek(middle).expect("cpu seek");
        let mut after = 0;
        while let Some(frame) = hardware.decode_next().expect("nvdec decode") {
            let expected = reference
                .decode_next()
                .expect("cpu decode")
                .expect("the software path ended early");
            assert_eq!(frame.pts, expected.pts, "{name} after a seek");
            assert!(
                codes(&frame.frame) == codes(&expected.frame),
                "{name} after a seek"
            );
            after += 1;
        }
        assert!(after >= FRAMES / 2, "{name}: {after} frames after the seek");
        assert!(
            matches!(hardware.decode_path().path, DecodePath::Hardware { .. }),
            "{name}: {:?}",
            hardware.decode_path()
        );
    }
    std::fs::remove_dir_all(dir).ok();
}

#[test]
fn decoded_counter_and_checksum_match_on_hardware_and_lavapipe() {
    if !hardware_h264_hevc() {
        eprintln!("no hardware H.264 and HEVC decode here, skipping");
        return;
    }
    let lavapipe = headless_device();
    for (name, want_hash) in STREAMS {
        let mut dec = MediaVideoDecoder::open(&fixture(name), providers()).expect("open");
        assert!(
            matches!(dec.decode_path().path, DecodePath::Hardware { .. }),
            "{name} must decode in hardware"
        );
        let mut hash = 0xcbf2_9ce4_8422_2325u64;
        let mut seen = Vec::new();
        let mut last_pts = None;
        let mut rendered = Vec::new();
        let renderer = lavapipe
            .as_ref()
            .map(|(d, _)| VideoRenderer::new(d, TARGET).expect("renderer"));
        if let (Some((_, queue)), Some(r)) = (lavapipe.as_ref(), renderer.as_ref()) {
            r.set_color_params(
                queue,
                ColorParams {
                    full_range: false,
                    bt601: false,
                    ..ColorParams::default()
                },
            );
        }
        while let Some(frame) = dec.decode_next().expect("decode") {
            assert!(last_pts.is_none_or(|p| frame.pts > p), "pts must increase");
            last_pts = Some(frame.pts);
            let DecodedFrame::Cpu(cpu) = &frame.frame else {
                panic!("expected a CPU frame");
            };
            assert_eq!((cpu.width, cpu.height), (W, H));
            let (y, uv) = (&cpu.planes[0], &cpu.planes[1]);
            for row in 0..H as usize {
                fnv(
                    &mut hash,
                    &y.data[row * y.stride..row * y.stride + W as usize],
                );
            }
            for row in 0..H as usize / 2 {
                fnv(
                    &mut hash,
                    &uv.data[row * uv.stride..row * uv.stride + W as usize],
                );
            }
            seen.push(counter_from_luma(|x, yy| {
                y.data[yy as usize * y.stride + x as usize]
            }));
            if let (Some((device, queue)), Some(r)) = (lavapipe.as_ref(), renderer.as_ref()) {
                let tex = r
                    .import_frame(device, queue, &frame.frame, None)
                    .expect("import");
                let px = render(device, queue, r, TARGET, &tex);
                rendered.push(counter_from_luma(|x, yy| px[((yy * W + x) * 4) as usize]));
            }
        }
        assert_eq!(
            seen,
            (0..FRAMES).collect::<Vec<_>>(),
            "{name} decoded counter"
        );
        assert_eq!(
            hash, want_hash,
            "{name} NV12 checksum against the ffmpeg reference"
        );
        if lavapipe.is_some() {
            assert_eq!(
                rendered, seen,
                "{name} counter read back from lavapipe pixels"
            );
        }
    }
}
