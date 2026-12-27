#![cfg(all(target_os = "linux", feature = "hwmedia", feature = "ffmpeg"))]

use std::os::fd::AsRawFd;
use std::path::PathBuf;
use std::sync::Arc;

use lumina_video_core::capabilities::{open_gpu, GpuSelection};
use lumina_video_core::decode_open::{hardware_candidates, providers};
use lumina_video_core::decode_path::{DecodePath, DecodePathReason};
use lumina_video_core::gpu_video::VideoRenderer;
use lumina_video_core::media_decoder::MediaVideoDecoder;
use lumina_video_core::video::{DecodedFrame, DmaBufPlane, LinuxGpuSurface, VideoDecoderBackend};

const FRAMES: usize = 30;

fn open() -> MediaVideoDecoder {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/counter_h264.mkv");
    let providers = Arc::new(
        providers(hardware_candidates(), Arc::default()).expect("hardware decode candidates"),
    );
    MediaVideoDecoder::open(&path.to_string_lossy(), providers).expect("open")
}

#[test]
fn a_dmabuf_the_gpu_cannot_import_leaves_playback_running_through_cpu_frames() {
    if std::env::var_os("HWMEDIA_VAAPI_TESTS").is_none() {
        eprintln!("skipped: set HWMEDIA_VAAPI_TESTS=1 on a machine with a VA-API device");
        return;
    }
    let instance = wgpu::Instance::default();
    let (_adapter, device, queue) =
        open_gpu(&instance, None, &GpuSelection::default()).expect("gpu");
    let renderer = VideoRenderer::new(&device, wgpu::TextureFormat::Rgba8Unorm).expect("renderer");

    let mut decoder = open();
    let first = decoder.decode_next().expect("decode").expect("a frame");
    let DecodedFrame::Linux(surface) = &first.frame else {
        panic!("the first frame is not a DMABuf");
    };
    let not_a_dmabuf = Arc::new(std::fs::File::open("/dev/null").expect("dev null"));
    let planes = surface
        .planes
        .iter()
        .map(|p| DmaBufPlane {
            fd: not_a_dmabuf.as_raw_fd(),
            ..p.clone()
        })
        .collect();
    // SAFETY: the owner keeps the file descriptor open for as long as the surface lives.
    let broken = unsafe {
        LinuxGpuSurface::new(
            planes,
            surface.width,
            surface.height,
            surface.format,
            surface.modifier,
            surface.is_single_fd,
            None,
            not_a_dmabuf.clone(),
        )
    };
    assert!(renderer
        .import_frame(&device, &queue, &DecodedFrame::Linux(broken), None)
        .is_err());

    let mut shown = vec![first.pts];
    while let Some(frame) = decoder.decode_next().expect("playback continues") {
        assert!(matches!(frame.frame, DecodedFrame::Cpu(_)));
        shown.push(frame.pts);
    }
    let info = decoder.decode_path();
    assert_eq!(info.path, DecodePath::Software);
    assert!(
        matches!(&info.reason, DecodePathReason::HardwareFailedDuringPlayback(why) if why.contains("DMABuf")),
        "{:?}",
        info.reason
    );
    shown.dedup();
    assert_eq!(shown.len(), FRAMES);

    let mut next = open();
    assert!(matches!(
        next.decode_path().path,
        DecodePath::Hardware { .. }
    ));
    let frame = next.decode_next().expect("decode").expect("a frame");
    assert!(matches!(frame.frame, DecodedFrame::Cpu(_)));
}
