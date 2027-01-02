use std::collections::VecDeque;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

#[cfg(not(target_arch = "wasm32"))]
use std::thread;
#[cfg(not(target_arch = "wasm32"))]
use std::time::Instant;

#[cfg(any(target_os = "linux", target_os = "macos", target_os = "ios"))]
use hwmedia::NativeKind;
use hwmedia::{
    Backend, Chunk, Codec, ConfigInfo, Direction, Event, FlushId, FrameData, Media, NativeFrame,
    OutputPreference, Packaging, PixelFormat as HwFormat, Plane as HwPlane, SideData, SubmitError,
    VideoDecoder, VideoDecoderConfig, VideoFrame as HwFrame,
};

use crate::media_backend::{
    ticks_to_duration, DecodedVideo, DecoderOptions, MediaError, Packet, RawCodec, RawVideoDecoder,
    RawVideoSpec, Receive, StreamInfo, VideoDecode, VideoDecoderProvider,
};
use crate::playback_plan::{frame_route, FrameRoute, CUDA_DEVICE};
#[cfg(any(target_os = "macos", target_os = "ios"))]
use crate::video::MacOSGpuSurface;
use crate::video::{CpuFrame, DecodedFrame, PixelFormat, Plane};
#[cfg(target_os = "linux")]
use crate::video::{CudaSurface, DmaBufPlane, LinuxGpuSurface};

#[cfg(not(target_arch = "wasm32"))]
const POLL_IDLE: Duration = Duration::from_micros(200);
#[cfg(not(target_arch = "wasm32"))]
const STALL_LIMIT: Duration = Duration::from_secs(5);
#[cfg(not(target_arch = "wasm32"))]
const PENDING_LIMIT: usize = 32;

const ROUTE_FRAME_FORMATS: [(u8, HwFormat); 2] = [(8, HwFormat::Nv12), (10, HwFormat::P010)];

fn route_format_for(depth: u8) -> Result<(u8, HwFormat), String> {
    ROUTE_FRAME_FORMATS
        .iter()
        .copied()
        .find(|(bits, _)| depth <= *bits)
        .ok_or_else(|| {
            let offered = ROUTE_FRAME_FORMATS
                .iter()
                .map(|(bits, format)| format!("{format:?} ({bits} bit)"))
                .collect::<Vec<_>>()
                .join(" and ");
            format!("hwmedia route turns frames into {offered}, this stream is {depth} bit")
        })
}

fn cpu_format_for(bit_depth: u8) -> HwFormat {
    route_format_for(bit_depth).map_or(HwFormat::P010, |(_, format)| format)
}

#[cfg(any(target_os = "macos", target_os = "ios"))]
fn output_for(bit_depth: u8, _native_frames: bool) -> OutputPreference {
    let sixteen_bit_planes =
        crate::capabilities::opened_gpu().is_some_and(|g| g.texture_format_16bit_norm);
    if bit_depth > 8 && !sixteen_bit_planes {
        return OutputPreference::Cpu(cpu_format_for(bit_depth));
    }
    OutputPreference::Native
}
#[cfg(not(any(target_os = "macos", target_os = "ios")))]
fn output_for(bit_depth: u8, native_frames: bool) -> OutputPreference {
    if native_frames {
        return OutputPreference::Native;
    }
    OutputPreference::Cpu(cpu_format_for(bit_depth))
}

use crate::annexb::{headers_of, AnnexB, NalCodec as Kind};

fn hw_codec(kind: Kind) -> Codec {
    match kind {
        Kind::Avc => Codec::H264,
        Kind::Hevc => Codec::Hevc,
    }
}

struct Plan {
    config: VideoDecoderConfig,
    annex_b: Option<AnnexB>,
}

fn raw_stream(codec: RawCodec, spec: &RawVideoSpec) -> StreamInfo {
    let name = match codec {
        RawCodec::H264 => "h264",
        RawCodec::H265 => "hevc",
        RawCodec::Av1 => "av1",
        RawCodec::Vp9 => "vp9",
    };
    StreamInfo {
        index: 0,
        kind: crate::media_backend::StreamKind::Video,
        codec: name.into(),
        extradata: spec.extradata.clone(),
        native: crate::media_backend::NativeHandle::default(),
        profile: None,
        bit_depth: None,
        language: None,
        title: None,
        default: true,
        forced: false,
        hearing_impaired: false,
        bitmap_subtitle: false,
        width: spec.width.max(1),
        height: spec.height.max(1),
        frame_rate: None,
        pixel_aspect_ratio: None,
        channels: 0,
        sample_rate: 0,
        bit_rate: 0,
        time_base: (1, 1_000_000),
        start_time: None,
    }
}

struct HwmediaPacket(Vec<u8>);

impl crate::media_backend::PacketPayload for HwmediaPacket {
    fn bytes(&self) -> &[u8] {
        &self.0
    }
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
    fn as_any_mut(&mut self) -> &mut dyn std::any::Any {
        self
    }
}

struct HwmediaPacketFactory {
    reusable: Option<Packet>,
    allocations: std::sync::atomic::AtomicU64,
}

impl HwmediaPacketFactory {
    fn new() -> Self {
        Self {
            reusable: None,
            allocations: std::sync::atomic::AtomicU64::new(0),
        }
    }
}

impl crate::media_backend::PacketFactory for HwmediaPacketFactory {
    fn packet(&self, data: &[u8], pts_us: u64, keyframe: bool) -> Packet {
        let ts = i64::try_from(pts_us).ok();
        Packet {
            stream: 0,
            pts: ts,
            dts: ts,
            duration: 0,
            keyframe,
            payload: Box::new(HwmediaPacket(data.to_vec())),
        }
    }

    fn fill(&mut self, data: &[u8], pts_us: u64, keyframe: bool) -> &Packet {
        let ts = i64::try_from(pts_us).ok();
        let reused = match self.reusable.as_mut() {
            Some(packet) => match packet.payload.as_any_mut().downcast_mut::<HwmediaPacket>() {
                Some(payload) => {
                    payload.0.clear();
                    payload.0.extend_from_slice(data);
                    packet.pts = ts;
                    packet.dts = ts;
                    packet.keyframe = keyframe;
                    true
                }
                None => false,
            },
            None => false,
        };
        if reused {
            match self.reusable.as_ref() {
                Some(packet) => return packet,
                None => unreachable!(),
            }
        }
        self.reusable = Some(Packet {
            stream: 0,
            pts: ts,
            dts: ts,
            duration: 0,
            keyframe,
            payload: Box::new(HwmediaPacket(data.to_vec())),
        });
        self.allocations
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        match self.reusable.as_ref() {
            Some(packet) => packet,
            None => unreachable!(),
        }
    }

    fn buffer_allocations(&self) -> u64 {
        self.allocations.load(std::sync::atomic::Ordering::Relaxed)
    }
}

fn av1_sequence_header(extradata: &[u8]) -> Vec<u8> {
    match extradata {
        [0x81, _, _, _, obus @ ..] => obus.to_vec(),
        other => other.to_vec(),
    }
}

fn chroma_refusal(stream: &StreamInfo) -> Option<String> {
    let other = match stream.codec.as_str() {
        "vp9" => matches!(stream.profile.as_deref(), Some("VP9(_1)" | "VP9(_3)")),
        "av1" => {
            matches!(stream.extradata[..], [0x81, _, layout, ..] if layout & 0x1c != 0x0c)
        }
        _ => false,
    };
    other.then(|| format!("hwmedia route plays {} in 4:2:0 only", stream.codec))
}

fn plan_for(stream: &StreamInfo) -> Result<Plan, String> {
    let nal = Kind::of(&stream.codec);
    let codec = match (nal, stream.codec.as_str()) {
        (Some(kind), _) => hw_codec(kind),
        (None, "vp9") => Codec::Vp9,
        (None, "av1") => Codec::Av1,
        _ => {
            return Err(format!(
                "hwmedia route plays H.264, HEVC, VP9 and AV1, not {}",
                stream.codec
            ))
        }
    };
    let headers = nal.and_then(|kind| headers_of(kind, &stream.extradata));
    let depth = headers
        .as_ref()
        .map_or(0, |h| h.bit_depth)
        .max(stream.bit_depth.unwrap_or(8));
    if let Some(why) = chroma_refusal(stream) {
        return Err(why);
    }
    let (bit_depth, _) = route_format_for(depth)?;
    let side_data = match (&headers, &codec) {
        (Some(h), _) if !h.sets.is_empty() => vec![SideData::ParameterSets(h.sets.clone())],
        (None, Codec::Av1) if !stream.extradata.is_empty() => {
            vec![SideData::SequenceHeader(av1_sequence_header(
                &stream.extradata,
            ))]
        }
        _ => Vec::new(),
    };
    let config = VideoDecoderConfig {
        codec,
        width: stream.width,
        height: stream.height,
        bit_depth,
        packaging: Packaging::AnnexB,
        side_data,
        output: output_for(bit_depth, false),
        allow_not_hardware: false,
        ..Default::default()
    };
    Ok(Plan {
        config,
        annex_b: nal.map(|kind| AnnexB::new(kind, headers.as_ref())),
    })
}

fn map_frame(frame: HwFrame) -> Result<DecodedVideo, MediaError> {
    let pts = Duration::from_micros(frame.pts_us.max(0) as u64);
    let (width, height) = (frame.width, frame.height);
    #[cfg(target_os = "linux")]
    if matches!(&frame.data, FrameData::Native(n) if n.kind == NativeKind::CudaDevice) {
        return Ok(DecodedVideo {
            pts,
            frame: DecodedFrame::Cuda(CudaSurface { frame }),
            side: Default::default(),
        });
    }
    let format = match &frame.data {
        FrameData::Native(native) => {
            return Ok(DecodedVideo {
                pts,
                frame: native_surface(native, width, height)?,
                side: Default::default(),
            })
        }
        FrameData::Cpu { format, .. } => *format,
    };
    let FrameData::Cpu { planes, .. } = frame.data else {
        return Err(MediaError::Unsupported("unexpected frame kind".into()));
    };
    let mut planes = planes.into_iter();
    let first = planes
        .next()
        .ok_or_else(|| MediaError::Decode("hwmedia frame has no plane".into()))?;
    let cpu = match format {
        HwFormat::Rgba8 => CpuFrame::new(
            PixelFormat::Rgba,
            frame.width,
            frame.height,
            vec![Plane {
                data: first.data,
                stride: first.stride,
            }],
        ),
        HwFormat::Nv12 | HwFormat::P010 => {
            let (luma, chroma) = match planes.next() {
                Some(chroma) => (first, chroma),
                None => split_contiguous(first, frame.height as usize)?,
            };
            let target = if format == HwFormat::P010 {
                PixelFormat::P010
            } else {
                PixelFormat::Nv12
            };
            CpuFrame::new(
                target,
                frame.width,
                frame.height,
                vec![
                    Plane {
                        data: luma.data,
                        stride: luma.stride,
                    },
                    Plane {
                        data: chroma.data,
                        stride: chroma.stride,
                    },
                ],
            )
        }
        other => {
            return Err(MediaError::Unsupported(format!(
                "hwmedia frame format {other:?}"
            )))
        }
    };
    Ok(DecodedVideo {
        pts,
        frame: DecodedFrame::Cpu(cpu),
        side: Default::default(),
    })
}

#[cfg(target_os = "linux")]
fn drm_pixel_format(fourcc: u32, modifier: u64) -> Option<PixelFormat> {
    if let Some(sand) = hwmedia::sand::SandLayout::from_drm(fourcc, modifier) {
        return Some(if sand.wide() {
            PixelFormat::P010
        } else {
            PixelFormat::Nv12
        });
    }
    match &fourcc.to_le_bytes() {
        b"NV12" => Some(PixelFormat::Nv12),
        b"P010" => Some(PixelFormat::P010),
        b"YU12" => Some(PixelFormat::Yuv420p),
        b"AR24" | b"XR24" => Some(PixelFormat::Bgra),
        b"AB24" | b"XB24" => Some(PixelFormat::Rgba),
        _ => None,
    }
}

fn native_surface(
    native: &NativeFrame,
    width: u32,
    height: u32,
) -> Result<DecodedFrame, MediaError> {
    match native.kind {
        #[cfg(target_os = "linux")]
        NativeKind::DmaBuf => {
            let format =
                drm_pixel_format(native.drm_fourcc, native.drm_modifier).ok_or_else(|| {
                    MediaError::Unsupported(format!(
                        "DMABuf fourcc {:#x} with modifier {:#x} has no lumina pixel format",
                        native.drm_fourcc, native.drm_modifier
                    ))
                })?;
            let owner = native
                .owner
                .clone()
                .ok_or_else(|| MediaError::Decode("DMABuf frame without an owner".into()))?;
            let planes: Vec<DmaBufPlane> = native
                .dma_planes
                .iter()
                .map(|p| DmaBufPlane {
                    fd: p.fd,
                    offset: u64::from(p.offset),
                    stride: p.stride,
                    size: 0,
                })
                .collect();
            let single_fd = planes.len() > 1 && planes.iter().all(|p| p.fd == planes[0].fd);
            // SAFETY: the owner holds the exported surface and its file descriptors for as long as the surface lives.
            let surface = unsafe {
                LinuxGpuSurface::new(
                    planes,
                    width,
                    height,
                    format,
                    native.drm_modifier,
                    single_fd,
                    None,
                    owner,
                )
            };
            Ok(DecodedFrame::Linux(surface))
        }
        #[cfg(any(target_os = "macos", target_os = "ios"))]
        NativeKind::IoSurface | NativeKind::CvPixelBuffer => {
            let surface = hwmedia::apple::io_surface_handle(native)
                .filter(|h| *h != 0)
                .ok_or_else(|| MediaError::Decode("frame has no IOSurface behind it".into()))?;
            let owner = native
                .owner
                .clone()
                .ok_or_else(|| MediaError::Decode("native frame without an owner".into()))?;
            // SAFETY: the owner keeps the CVPixelBuffer, and with it the IOSurface, alive for the surface's lifetime.
            let surface = unsafe {
                let format =
                    io_surface_pixel_format(&*(surface as *const objc2_io_surface::IOSurfaceRef))?;
                MacOSGpuSurface::new(
                    surface as *mut std::ffi::c_void,
                    width,
                    height,
                    format,
                    None,
                    owner,
                )
            };
            Ok(DecodedFrame::MacOS(surface))
        }
        kind => Err(MediaError::Unsupported(format!(
            "hwmedia {kind:?} frames ({width}x{height}) are not imported on this platform yet"
        ))),
    }
}

#[cfg(any(target_os = "macos", target_os = "ios"))]
fn io_surface_pixel_format(
    surface: &objc2_io_surface::IOSurfaceRef,
) -> Result<PixelFormat, MediaError> {
    use objc2_core_video::{
        kCVPixelFormatType_420YpCbCr10BiPlanarFullRange as P010_FULL,
        kCVPixelFormatType_420YpCbCr10BiPlanarVideoRange as P010_VIDEO,
        kCVPixelFormatType_420YpCbCr8BiPlanarFullRange as NV12_FULL,
        kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange as NV12_VIDEO,
    };
    let code = surface.pixel_format();
    [
        (NV12_VIDEO, PixelFormat::Nv12),
        (NV12_FULL, PixelFormat::Nv12),
        (P010_VIDEO, PixelFormat::P010),
        (P010_FULL, PixelFormat::P010),
    ]
    .into_iter()
    .find_map(|(known, format)| (known == code).then_some(format))
    .ok_or_else(|| {
        MediaError::Unsupported(format!(
            "IOSurface pixel format {:?} has no lumina pixel format",
            String::from_utf8_lossy(&code.to_be_bytes())
        ))
    })
}

fn media_error(what: &str, e: &hwmedia::Error) -> MediaError {
    let text = format!("{what}: {e}");
    match e.kind {
        hwmedia::ErrorKind::Unsupported => MediaError::Unsupported(text),
        _ => MediaError::Decode(text),
    }
}

fn split_contiguous(mut first: HwPlane, height: usize) -> Result<(HwPlane, HwPlane), MediaError> {
    let luma_len = first.stride * height;
    if first.data.len() < luma_len {
        return Err(MediaError::Decode("short NV12 frame".into()));
    }
    let chroma = HwPlane {
        data: first.data.split_off(luma_len),
        stride: first.stride,
    };
    Ok((first, chroma))
}

pub struct HwmediaVideoProvider {
    backend: OnceLock<Arc<dyn Backend>>,
    gpu: Option<crate::playback_plan::GpuCaps>,
}

impl HwmediaVideoProvider {
    pub fn new() -> Self {
        Self {
            backend: OnceLock::new(),
            gpu: None,
        }
    }

    pub fn with_backend(backend: Arc<dyn Backend>) -> Self {
        let cell = OnceLock::new();
        let _ = cell.set(backend);
        Self {
            backend: cell,
            gpu: None,
        }
    }

    pub fn with_gpu_caps(mut self, gpu: crate::playback_plan::GpuCaps) -> Self {
        self.gpu = Some(gpu);
        self
    }

    fn backend(&self) -> &Arc<dyn Backend> {
        self.backend.get_or_init(hwmedia::default_backend)
    }

    fn gpu(&self) -> Option<crate::playback_plan::GpuCaps> {
        self.gpu.clone().or_else(crate::capabilities::opened_gpu)
    }

    fn capable(&self, plan: &Plan) -> Result<(), String> {
        self.backend()
            .capabilities()
            .check(Media::Video, Direction::Decode, &plan.config)
            .map_err(|e| format!("hwmedia: {e}"))?;
        if plan.annex_b.is_some() {
            return Ok(());
        }
        let decoder = self.chosen_decoder(plan)?;
        if decoder.native.iter().any(|k| k == CUDA_DEVICE) {
            Ok(())
        } else {
            Err(format!(
                "hwmedia route plays VP9 and AV1 through CUDA frames only, {} gives none",
                decoder.name
            ))
        }
    }

    fn chosen_entry(&self, plan: &Plan) -> Option<(hwmedia::CodecCaps, String)> {
        let caps = self.backend().capabilities();
        let entry = caps
            .find(Media::Video, Direction::Decode, plan.config.codec())
            .into_iter()
            .find(|e| {
                e.implementation == hwmedia::Implementation::Hardware && plan.config.fits(e).is_ok()
            })?
            .clone();
        let provider = if entry.provider.is_empty() {
            caps.backend.clone()
        } else {
            entry.provider.clone()
        };
        Some((entry, provider))
    }

    fn frame_route(&self, plan: &Plan) -> Result<FrameRoute, String> {
        let decoder = self.chosen_decoder(plan)?;
        let gpu = self
            .gpu()
            .ok_or("no GPU has been opened yet, so the frame import routes were not read")?;
        frame_route(&decoder, &gpu, plan.config.bit_depth)
    }

    fn route_note(&self, plan: &Plan) -> String {
        match self.frame_route(plan) {
            Ok(route) => format!("frames {route:?}"),
            Err(why) => format!("frames {:?}: {why}", FrameRoute::CpuCopy),
        }
    }

    fn chosen_decoder(&self, plan: &Plan) -> Result<crate::playback_plan::DecoderCaps, String> {
        let Some((mut entry, provider)) = self.chosen_entry(plan) else {
            return Err("no hardware entry fits the stream".into());
        };
        entry.provider.clone_from(&provider);
        let mut caps = hwmedia::Capabilities::empty(provider);
        caps.entries.push(entry);
        crate::capabilities::hardware_decoders(&caps)
            .into_iter()
            .next()
            .ok_or_else(|| "the entry is not a hardware video decoder".to_string())
    }

    fn offer_for(&self, stream: &StreamInfo) -> Option<crate::playback_plan::DecoderCaps> {
        if let Ok(plan) = plan_for(stream) {
            if let Ok(caps) = self.chosen_decoder(&plan) {
                return Some(caps);
            }
        }
        crate::capabilities::hardware_decoders(&self.backend().capabilities())
            .into_iter()
            .filter(|d| d.hardware)
            .find(|d| d.codec.eq_ignore_ascii_case(&stream.codec))
    }
}

impl Default for HwmediaVideoProvider {
    fn default() -> Self {
        Self::new()
    }
}

impl VideoDecoderProvider for HwmediaVideoProvider {
    fn name(&self) -> &str {
        "hwmedia"
    }

    fn supports(&self, stream: &StreamInfo) -> Result<(), String> {
        let plan = plan_for(stream)?;
        self.capable(&plan)
    }

    fn hardware_label(&self, stream: &StreamInfo) -> Option<String> {
        let plan = plan_for(stream).ok()?;
        let (_, provider) = self.chosen_entry(&plan)?;
        Some(format!("hwmedia:{provider}"))
    }

    fn decoder_caps(&self, stream: &StreamInfo) -> Option<crate::playback_plan::DecoderCaps> {
        self.offer_for(stream)
    }

    fn frame_route_note(&self, stream: &StreamInfo) -> Option<String> {
        let plan = plan_for(stream).ok()?;
        Some(self.route_note(&plan))
    }

    fn supports_raw(&self, codec: RawCodec) -> Result<(), String> {
        let plan = plan_for(&raw_stream(
            codec,
            &RawVideoSpec {
                codec,
                extradata: Vec::new(),
                width: 320,
                height: 240,
                low_latency: false,
            },
        ))?;
        self.backend()
            .capabilities()
            .check(Media::Video, Direction::Decode, &plan.config)
            .map_err(|e| format!("hwmedia: {e}"))
    }

    fn open_raw(&self, spec: &RawVideoSpec) -> Result<RawVideoDecoder, MediaError> {
        let mut plan = plan_for(&raw_stream(spec.codec, spec)).map_err(MediaError::Unsupported)?;
        plan.config.low_latency = spec.low_latency;
        self.capable(&plan).map_err(MediaError::Unsupported)?;
        let route = self.frame_route(&plan);
        plan.config.output = output_for(
            plan.config.bit_depth,
            matches!(route, Ok(FrameRoute::DmaBuf | FrameRoute::CudaBridge)),
        );
        let decoder = self
            .backend()
            .open_video_decoder(plan.config)
            .map_err(|e| MediaError::Open(format!("hwmedia: {e}")))?;
        Ok(RawVideoDecoder {
            decoder: Box::new(HwmediaVideoDecode {
                decoder,
                pending: VecDeque::new(),
                flush: None,
                draining: false,
                annex_b: plan.annex_b,
                time_base: (1, 1_000_000),
                #[cfg(target_os = "linux")]
                shares_dmabuf: matches!(route, Ok(FrameRoute::DmaBuf)),
            }),
            packets: Box::new(HwmediaPacketFactory::new()),
        })
    }

    fn open(
        &self,
        stream: &StreamInfo,
        _options: DecoderOptions,
    ) -> Result<Box<dyn VideoDecode>, MediaError> {
        let mut plan = plan_for(stream).map_err(MediaError::Unsupported)?;
        self.capable(&plan).map_err(MediaError::Unsupported)?;
        let route = self.frame_route(&plan);
        tracing::info!("hwmedia {} {}", stream.codec, self.route_note(&plan));
        plan.config.output = output_for(
            plan.config.bit_depth,
            matches!(route, Ok(FrameRoute::DmaBuf | FrameRoute::CudaBridge)),
        );
        let decoder = self
            .backend()
            .open_video_decoder(plan.config)
            .map_err(|e| MediaError::Open(format!("hwmedia: {e}")))?;
        Ok(Box::new(HwmediaVideoDecode {
            decoder,
            pending: VecDeque::new(),
            flush: None,
            draining: false,
            annex_b: plan.annex_b,
            time_base: stream.time_base,
            #[cfg(target_os = "linux")]
            shares_dmabuf: matches!(route, Ok(FrameRoute::DmaBuf)),
        }))
    }
}

struct HwmediaVideoDecode {
    decoder: Box<VideoDecoder>,
    pending: VecDeque<Chunk>,
    flush: Option<FlushId>,
    draining: bool,
    annex_b: Option<AnnexB>,
    time_base: (i32, i32),
    #[cfg(target_os = "linux")]
    shares_dmabuf: bool,
}

impl HwmediaVideoDecode {
    #[cfg(target_os = "linux")]
    fn import_still_works(&self) -> Result<(), MediaError> {
        match crate::capabilities::import_refusal().filter(|_| self.shares_dmabuf) {
            Some(why) => Err(MediaError::Unsupported(format!(
                "DMABuf import failed: {why}"
            ))),
            None => Ok(()),
        }
    }

    fn chunk_of(&self, packet: &Packet) -> Result<Chunk, MediaError> {
        let ticks = packet.pts.or(packet.dts).unwrap_or(0);
        let pts_us = ticks_to_duration(ticks, self.time_base)
            .map_or(0, |d| d.as_micros().min(i64::MAX as u128) as i64);
        let (data, key) = match &self.annex_b {
            Some(annex_b) => annex_b
                .access_unit(packet.bytes(), packet.keyframe)
                .map_err(MediaError::Decode)?,
            None => (packet.bytes().to_vec(), packet.keyframe),
        };
        Ok(Chunk::new(data, pts_us, key))
    }

    fn pump(&mut self) -> Result<(), MediaError> {
        while let Some(chunk) = self.pending.pop_front() {
            match self.decoder.submit(chunk) {
                Ok(()) => {}
                Err(SubmitError::Full(chunk)) => {
                    self.pending.push_front(chunk);
                    return Ok(());
                }
                Err(SubmitError::Failed(e, _)) => return Err(media_error("hwmedia submit", &e)),
            }
        }
        if self.draining && self.flush.is_none() {
            self.flush = Some(
                self.decoder
                    .flush()
                    .map_err(|e| MediaError::Decode(format!("hwmedia flush: {e}")))?,
            );
        }
        Ok(())
    }
}

impl VideoDecode for HwmediaVideoDecode {
    fn send(&mut self, packet: &Packet) -> Result<(), MediaError> {
        let chunk = self.chunk_of(packet)?;
        self.pending.push_back(chunk);
        self.pump()
    }

    fn drain(&mut self) {
        self.draining = true;
    }

    fn receive(&mut self) -> Result<Receive<DecodedVideo>, MediaError> {
        #[cfg(not(target_arch = "wasm32"))]
        let started = Instant::now();
        loop {
            #[cfg(target_os = "linux")]
            self.import_still_works()?;
            self.pump()?;
            match self.decoder.poll() {
                Some(Event::Output(frame)) => return Ok(Receive::Item(map_frame(frame)?)),
                Some(Event::Flushed(id)) if Some(id) == self.flush => return Ok(Receive::Finished),
                Some(Event::Error(e)) => return Err(media_error("hwmedia", &e)),
                Some(_) => {}
                None => {
                    #[cfg(target_arch = "wasm32")]
                    return Ok(Receive::NeedInput);
                    #[cfg(not(target_arch = "wasm32"))]
                    {
                        let waiting = self.draining || self.pending.len() >= PENDING_LIMIT;
                        if !waiting {
                            return Ok(Receive::NeedInput);
                        }
                        if started.elapsed() > STALL_LIMIT {
                            return Err(MediaError::Decode("hwmedia decoder stalled".into()));
                        }
                        thread::sleep(POLL_IDLE);
                    }
                }
            }
        }
    }

    fn flush(&mut self) {
        let _ = self.decoder.reset();
        self.pending.clear();
        self.flush = None;
        self.draining = false;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::media_backend::StreamKind;
    use hwmedia::fake::{FakeBackend, Script};
    use hwmedia::{Capabilities, CodecCaps, Implementation};

    fn hevc(bit_depth: u8) -> StreamInfo {
        StreamInfo {
            index: 0,
            kind: StreamKind::Video,
            codec: "hevc".into(),
            extradata: Vec::new(),
            native: Default::default(),
            profile: None,
            bit_depth: Some(bit_depth),
            language: None,
            title: None,
            default: true,
            forced: false,
            hearing_impaired: false,
            bitmap_subtitle: false,
            width: 3840,
            height: 1604,
            frame_rate: None,
            pixel_aspect_ratio: None,
            channels: 0,
            sample_rate: 0,
            bit_rate: 0,
            time_base: (1, 90_000),
            start_time: None,
        }
    }

    fn provider_offering(depths: &[u8]) -> HwmediaVideoProvider {
        provider_of("nvdec", Codec::Hevc, depths)
    }

    fn provider_of(name: &str, codec: Codec, depths: &[u8]) -> HwmediaVideoProvider {
        let mut caps = Capabilities::empty("fake");
        let mut entry = CodecCaps::new(
            Media::Video,
            Direction::Decode,
            codec,
            Implementation::Hardware,
        );
        entry.provider = name.into();
        entry.bit_depths = depths.to_vec();
        caps.entries.push(entry);
        HwmediaVideoProvider::with_backend(FakeBackend::shared(Script::new(caps)))
    }

    #[cfg(all(target_os = "linux", target_pointer_width = "64"))]
    #[test]
    fn every_codec_nvdec_decodes_at_ten_bit_plays_on_the_nvdec_route() {
        for (name, codec) in [
            ("hevc", Codec::Hevc),
            ("vp9", Codec::Vp9),
            ("av1", Codec::Av1),
        ] {
            let stream = StreamInfo {
                codec: name.into(),
                ..hevc(10)
            };
            let nvdec = provider_of("nvidia", codec.clone(), &[8, 10]);
            assert_eq!(nvdec.supports(&stream), Ok(()), "{name} on nvdec");
            let other = provider_of("vaapi", codec, &[8, 10]).supports(&stream);
            if name == "hevc" {
                assert_eq!(other, Ok(()), "{name} on vaapi");
            } else {
                let Err(why) = other else {
                    panic!("{name} opened on vaapi");
                };
                assert!(why.contains("CUDA"), "{why}");
            }
        }
    }

    #[cfg(all(target_os = "linux", target_pointer_width = "64"))]
    #[test]
    fn chroma_layouts_other_than_4_2_0_are_refused_before_vp9_or_av1_opens() {
        let av1c = |layout: u8| vec![0x81, 0x04, layout, 0x00];
        for (name, codec, profile, extradata, plays) in [
            ("vp9", Codec::Vp9, Some("VP9(_0)"), Vec::new(), true),
            ("vp9", Codec::Vp9, Some("VP9(_1)"), Vec::new(), false),
            ("vp9", Codec::Vp9, Some("VP9(_2)"), Vec::new(), true),
            ("vp9", Codec::Vp9, Some("VP9(_3)"), Vec::new(), false),
            ("av1", Codec::Av1, None, av1c(0x4c), true),
            ("av1", Codec::Av1, None, av1c(0x48), false),
            ("av1", Codec::Av1, None, av1c(0x40), false),
            ("av1", Codec::Av1, None, av1c(0x5c), false),
        ] {
            let stream = StreamInfo {
                codec: name.into(),
                profile: profile.map(str::to_string),
                extradata: extradata.clone(),
                ..hevc(10)
            };
            let result = provider_of("nvidia", codec, &[8, 10]).supports(&stream);
            assert_eq!(
                result.is_ok(),
                plays,
                "{name} {profile:?} {extradata:x?}: {result:?}"
            );
            if let Err(why) = result {
                assert!(why.contains("4:2:0"), "{why}");
            }
        }
    }

    #[test]
    fn ten_bit_streams_follow_the_backend_capability_table() {
        for (offered, depth, playable) in [
            (&[8u8, 10][..], 10u8, true),
            (&[8, 10], 8, true),
            (&[8], 10, false),
            (&[8], 8, true),
            (&[10], 10, true),
            (&[], 10, true),
        ] {
            let result = provider_offering(offered).supports(&hevc(depth));
            assert_eq!(
                result.is_ok(),
                playable,
                "offered {offered:?}, stream {depth} bit: {result:?}"
            );
            if let Err(why) = result {
                assert!(why.contains("bit depth 10"), "{why}");
            }
        }
    }

    #[test]
    fn route_frame_format_matches_the_planned_depth() {
        for (depth, planned, format) in [
            (8u8, 8u8, HwFormat::Nv12),
            (9, 10, HwFormat::P010),
            (10, 10, HwFormat::P010),
        ] {
            let Ok(plan) = plan_for(&hevc(depth)) else {
                panic!("{depth} bit has no plan");
            };
            assert_eq!(plan.config.bit_depth, planned, "{depth} bit");
            assert_eq!(cpu_format_for(plan.config.bit_depth), format, "{depth} bit");
        }
    }

    fn gpu_with_detile(name: &str, ms_per_megapixel: f64) -> crate::playback_plan::GpuCaps {
        crate::playback_plan::GpuCaps {
            name: name.into(),
            texture_format_16bit_norm: true,
            external_memory_fd: true,
            drm_format_modifier: true,
            rgb10a2_surface: true,
            max_texture_dimension: 8192,
            dmabuf_import: Ok(()),
            sand_detile: true,
            cuda_bridge: true,
            detile_ms_per_megapixel: Some(ms_per_megapixel),
            detile_spread_ms_per_megapixel: Some(0.0),
            upload_8bit_ms_per_megapixel: None,
            upload_8bit_spread_ms_per_megapixel: None,
            upload_10bit_ms_per_megapixel: None,
            upload_10bit_spread_ms_per_megapixel: None,
            draw_ms_per_megapixel: None,
            draw_spread_ms_per_megapixel: None,
            pci_bus_id: None,
        }
    }

    fn dmabuf_provider(detile_ms_per_megapixel: f64) -> HwmediaVideoProvider {
        let mut caps = Capabilities::empty("fake");
        let mut entry = CodecCaps::new(
            Media::Video,
            Direction::Decode,
            Codec::Hevc,
            Implementation::Hardware,
        );
        entry.provider = "v4l2-stateless".into();
        entry.bit_depths = vec![8, 10];
        entry.max_width = 4096;
        entry.max_height = 4096;
        entry.native = vec![hwmedia::NativeKind::DmaBuf];
        caps.entries.push(entry);
        HwmediaVideoProvider::with_backend(FakeBackend::shared(Script::new(caps)))
            .with_gpu_caps(gpu_with_detile("V3D 7.1.7.0", detile_ms_per_megapixel))
    }

    #[test]
    fn a_slow_de_tile_never_makes_supports_refuse_the_hardware_decoder() {
        for ms_per_megapixel in [0.01, 11.464, 100.0] {
            let mut stream = hevc(10);
            stream.frame_rate = Some(23.976);
            let result = dmabuf_provider(ms_per_megapixel).supports(&stream);
            assert_eq!(
                result,
                Ok(()),
                "de-tile {ms_per_megapixel} ms per megapixel: supports refused"
            );
        }
    }

    #[test]
    fn a_depth_beyond_every_route_format_names_the_formats_it_has() {
        let result = provider_offering(&[8, 10, 12]).supports(&hevc(12));
        assert_eq!(
            result,
            Err("hwmedia route turns frames into Nv12 (8 bit) and P010 (10 bit), this stream is 12 bit".to_string())
        );
    }
}
