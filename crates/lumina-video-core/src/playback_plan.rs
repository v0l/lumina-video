use crate::audio_outlook::{BitstreamVerdict, NOTHING_PLAYS};
use crate::audio_passthrough::{AudioOutputCaps, PassthroughRoute};
use crate::audio_policy::{
    plan_audio, AudioCodec, Candidate, Decoders, OutputPreference, SinkCaps, TrackDesc,
};
use crate::colour::{
    plan as plan_colour, ColourInfo, DisplayCaps, DisplayKind, OutputEncoding, RenderPlan,
};
use crate::display_probe::SurfaceHdr;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PlaneFormat {
    R8,
    Rg8,
    R16Unorm,
    Rg16Unorm,
    R16Float,
    Rg16Float,
}

#[derive(Debug, Clone, PartialEq)]
pub struct GpuCaps {
    pub name: String,
    pub texture_format_16bit_norm: bool,
    pub external_memory_fd: bool,
    pub drm_format_modifier: bool,
    pub rgb10a2_surface: bool,
    pub max_texture_dimension: u32,
    pub dmabuf_import: Result<(), String>,
    pub sand_detile: bool,
    pub cuda_bridge: bool,
    pub detile_ms_per_megapixel: Option<f64>,
    pub detile_spread_ms_per_megapixel: Option<f64>,
    pub upload_8bit_ms_per_megapixel: Option<f64>,
    pub upload_8bit_spread_ms_per_megapixel: Option<f64>,
    pub upload_10bit_ms_per_megapixel: Option<f64>,
    pub upload_10bit_spread_ms_per_megapixel: Option<f64>,
    pub draw_ms_per_megapixel: Option<f64>,
    pub draw_spread_ms_per_megapixel: Option<f64>,
    pub pci_bus_id: Option<String>,
}

impl GpuCaps {
    pub fn unread() -> GpuCaps {
        GpuCaps {
            name: String::new(),
            texture_format_16bit_norm: false,
            external_memory_fd: false,
            drm_format_modifier: false,
            rgb10a2_surface: false,
            max_texture_dimension: 0,
            dmabuf_import: Err("no GPU has been opened yet".into()),
            sand_detile: false,
            cuda_bridge: false,
            detile_ms_per_megapixel: None,
            detile_spread_ms_per_megapixel: None,
            upload_8bit_ms_per_megapixel: None,
            upload_8bit_spread_ms_per_megapixel: None,
            upload_10bit_ms_per_megapixel: None,
            upload_10bit_spread_ms_per_megapixel: None,
            draw_ms_per_megapixel: None,
            draw_spread_ms_per_megapixel: None,
            pci_bus_id: None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StageName {
    Decode,
    Upload,
    Detile,
    Draw,
}

impl StageName {
    pub fn label(self) -> &'static str {
        match self {
            StageName::Decode => "decode",
            StageName::Upload => "upload",
            StageName::Detile => "de-tile",
            StageName::Draw => "draw",
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct StageCost {
    pub name: StageName,
    pub ms_per_frame: f64,
    pub spread_ms: f64,
    pub source: String,
}

impl StageCost {
    pub fn text(&self) -> String {
        format!(
            "{} {:.1} ms per frame (\u{00b1}{:.1}), {}",
            self.name.label(),
            self.ms_per_frame,
            self.spread_ms,
            self.source
        )
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct RouteCost {
    pub stages: Vec<StageCost>,
    pub cpu_share: Option<f64>,
}

impl RouteCost {
    pub fn ms_per_frame(&self) -> f64 {
        self.stages.iter().map(|s| s.ms_per_frame).sum()
    }

    pub fn spread_ms(&self) -> f64 {
        self.stages.iter().map(|s| s.spread_ms).sum()
    }

    pub fn text(&self) -> String {
        let stages: Vec<String> = self.stages.iter().map(|s| s.text()).collect();
        format!(
            "{:.1} ms per frame (\u{00b1}{:.1}): {}{}",
            self.ms_per_frame(),
            self.spread_ms(),
            stages.join(" + "),
            self.cpu_text()
        )
    }

    pub fn cpu_text(&self) -> String {
        match self.cpu_share {
            Some(share) => format!(", holds {:.0}% of the cores", share * 100.0),
            None => String::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct DecoderCaps {
    pub name: String,
    pub hardware: bool,
    pub codec: String,
    pub max_width: u32,
    pub max_height: u32,
    pub bit_depths: Vec<u8>,
    pub native: Vec<String>,
    pub pci_bus_id: Option<String>,
    pub decode_ms_per_frame: Option<f64>,
    pub decode_spread_ms: Option<f64>,
    pub decode_source: Option<String>,
    pub cpu_share: Option<f64>,
}

pub const DMABUF: &str = "DmaBuf";
pub const CUDA_DEVICE: &str = "CudaDevice";
pub const SAND_DETILE: &str = "SandDetile";
pub const CUDA_BRIDGE_BIT_DEPTH: u8 = 10;

pub const PIXELS_PER_MEGAPIXEL: f64 = 1_000_000.0;
pub const MS_PER_SECOND: f64 = 1000.0;
pub const HARDWARE_DECODE_CPU_SHARE: f64 = 0.0;

fn megapixels(width: u32, height: u32) -> f64 {
    f64::from(width) * f64::from(height) / PIXELS_PER_MEGAPIXEL
}

fn stage(
    name: StageName,
    rate: Option<f64>,
    spread: Option<f64>,
    width: u32,
    height: u32,
    source: impl FnOnce() -> String,
) -> Option<StageCost> {
    let rate = rate?;
    let mp = megapixels(width, height);
    Some(StageCost {
        name,
        ms_per_frame: rate * mp,
        spread_ms: spread.unwrap_or(0.0) * mp,
        source: source(),
    })
}

fn decode_stage(decoder: &DecoderCaps) -> Option<StageCost> {
    let ms_per_frame = decoder.decode_ms_per_frame?;
    Some(StageCost {
        name: StageName::Decode,
        ms_per_frame,
        spread_ms: decoder.decode_spread_ms.unwrap_or(0.0),
        source: decoder
            .decode_source
            .clone()
            .unwrap_or_else(|| format!("{} decode", decoder.name)),
    })
}

fn gpu_upload_stage(gpu: &GpuCaps, width: u32, height: u32, depth: u8) -> Option<StageCost> {
    let (rate, spread, bits) = if depth <= 8 {
        (
            gpu.upload_8bit_ms_per_megapixel,
            gpu.upload_8bit_spread_ms_per_megapixel,
            "8 bit",
        )
    } else {
        (
            gpu.upload_10bit_ms_per_megapixel,
            gpu.upload_10bit_spread_ms_per_megapixel,
            "10 bit",
        )
    };
    stage(StageName::Upload, rate, spread, width, height, || {
        format!(
            "uploading {width}x{height} {bits} planes at {:.3} ms per megapixel on {}, measured on this GPU",
            rate.unwrap_or_default(),
            gpu.name
        )
    })
}

fn gpu_detile_stage(gpu: &GpuCaps, width: u32, height: u32) -> Option<StageCost> {
    stage(
        StageName::Detile,
        gpu.detile_ms_per_megapixel,
        gpu.detile_spread_ms_per_megapixel,
        width,
        height,
        || {
            format!(
                "de-tiling {width}x{height} frames at {:.3} ms per megapixel on {}, measured on this GPU",
                gpu.detile_ms_per_megapixel.unwrap_or_default(),
                gpu.name
            )
        },
    )
}

fn gpu_draw_stage(gpu: &GpuCaps, width: u32, height: u32) -> Option<StageCost> {
    stage(
        StageName::Draw,
        gpu.draw_ms_per_megapixel,
        gpu.draw_spread_ms_per_megapixel,
        width,
        height,
        || {
            format!(
                "drawing {width}x{height} frames at {:.3} ms per megapixel on {}, measured on this GPU",
                gpu.draw_ms_per_megapixel.unwrap_or_default(),
                gpu.name
            )
        },
    )
}

pub fn candidate_cost(
    decoder: &DecoderCaps,
    width: u32,
    height: u32,
    depth: u8,
    gpu: &GpuCaps,
) -> Option<RouteCost> {
    let mut stages = Vec::new();
    if decoder.hardware {
        match frame_route(decoder, gpu, depth).ok()? {
            FrameRoute::DmaBuf if decoder.native.iter().any(|k| k == SAND_DETILE) => {
                stages.push(gpu_detile_stage(gpu, width, height)?)
            }
            FrameRoute::DmaBuf | FrameRoute::CudaBridge => {}
            FrameRoute::CpuCopy => return None,
        }
    } else {
        stages.push(decode_stage(decoder)?);
        stages.push(gpu_upload_stage(gpu, width, height, depth)?);
    }
    if let Some(draw) = gpu_draw_stage(gpu, width, height) {
        stages.push(draw);
    }
    if stages.is_empty() {
        return None;
    }
    Some(RouteCost {
        stages,
        cpu_share: decoder.cpu_share,
    })
}

pub fn frame_interval_ms(frame_rate: f32) -> Option<f64> {
    (frame_rate > 0.0).then(|| MS_PER_SECOND / f64::from(frame_rate))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FrameRoute {
    CpuCopy,
    DmaBuf,
    CudaBridge,
}

impl FrameRoute {
    pub fn display(self) -> &'static str {
        match self {
            FrameRoute::CpuCopy => "Frames copied through system memory",
            FrameRoute::DmaBuf => "Frames shared with the GPU, no copy",
            FrameRoute::CudaBridge => "Frames stay on the GPU, no copy",
        }
    }
}

fn output_name(output: crate::colour::OutputEncoding) -> &'static str {
    use crate::colour::OutputEncoding;
    match output {
        OutputEncoding::Srgb => "SDR picture",
        OutputEncoding::Pq => "HDR10 picture",
        OutputEncoding::Hlg => "HLG picture",
        OutputEncoding::ScrgbLinear => "HDR picture, linear",
    }
}

fn tone_map_text(tone_map: crate::colour::ToneMap) -> String {
    use crate::colour::ToneMap;
    match tone_map {
        ToneMap::None => "no tone mapping".into(),
        ToneMap::Bt2390 {
            source_peak,
            target_peak,
            ..
        } => format!("tone mapped from {source_peak:.0} to {target_peak:.0} nits"),
        ToneMap::HlgOotf { display_peak } => {
            format!("HLG adapted to a {display_peak:.0} nit display")
        }
    }
}

pub fn on_another_gpu(decoder: Option<&str>, renderer: Option<&str>) -> bool {
    decoder
        .zip(renderer)
        .is_some_and(|(d, r)| !d.eq_ignore_ascii_case(r))
}

pub fn other_gpu_reason(decoder: Option<&str>, renderer: Option<&str>) -> Option<String> {
    let (decoder, renderer) = decoder
        .zip(renderer)
        .filter(|_| on_another_gpu(decoder, renderer))?;
    Some(format!(
        "the decoder is on {decoder} and the renderer on {renderer}"
    ))
}

fn cuda_bridge_refusal(decoder: &DecoderCaps, gpu: &GpuCaps, depth: u8) -> Option<String> {
    if !gpu.cuda_bridge {
        return Some("cuda bridge refused: the renderer does not import CUDA frames".into());
    }
    if depth > CUDA_BRIDGE_BIT_DEPTH {
        return Some(format!(
            "cuda bridge carries up to {CUDA_BRIDGE_BIT_DEPTH} bit P010, the stream is {depth} bit"
        ));
    }
    if depth > 8 && !gpu.texture_format_16bit_norm {
        return Some(format!(
            "cuda bridge refused: {depth} bit planes need 16 bit normalised textures, {} lacks them",
            gpu.name
        ));
    }
    if !gpu.external_memory_fd {
        return Some(format!(
            "cuda bridge refused: {} was opened without VULKAN_EXTERNAL_MEMORY_FD, so frames would be copied",
            gpu.name
        ));
    }
    match (&decoder.pci_bus_id, &gpu.pci_bus_id) {
        (Some(dec), Some(ren)) if dec.eq_ignore_ascii_case(ren) => None,
        (Some(dec), Some(ren)) => Some(format!(
            "cuda bridge refused: the decoder is on {dec} and the renderer on {ren}"
        )),
        (dec, ren) => Some(format!(
            "cuda bridge refused: the device is unknown (decoder {dec:?}, renderer {ren:?})"
        )),
    }
}

fn dmabuf_refusal(decoder: &DecoderCaps, gpu: &GpuCaps, depth: u8) -> Option<String> {
    if let Err(why) = &gpu.dmabuf_import {
        return Some(why.clone());
    }
    if let Some(why) = other_gpu_reason(decoder.pci_bus_id.as_deref(), gpu.pci_bus_id.as_deref()) {
        return Some(why);
    }
    let detiled = decoder.native.iter().any(|k| k == SAND_DETILE);
    if detiled && !gpu.sand_detile {
        return Some("the renderer does not de-tile SAND frames".into());
    }
    if !detiled && !gpu.drm_format_modifier {
        return Some(format!(
            "{} enables no VK_EXT_image_drm_format_modifier, so tiled or offset planes cannot be imported",
            gpu.name
        ));
    }
    (depth > 8 && !gpu.texture_format_16bit_norm && !detiled).then(|| {
        format!(
            "{depth} bit planes need 16 bit normalised textures, which {} lacks",
            gpu.name
        )
    })
}

pub fn frame_route(decoder: &DecoderCaps, gpu: &GpuCaps, depth: u8) -> Result<FrameRoute, String> {
    let mut refused = Vec::new();
    if decoder.native.iter().any(|k| k == CUDA_DEVICE) {
        match cuda_bridge_refusal(decoder, gpu, depth) {
            None => return Ok(FrameRoute::CudaBridge),
            Some(why) => refused.push(why),
        }
    }
    if decoder.native.iter().any(|k| k == DMABUF) {
        match dmabuf_refusal(decoder, gpu, depth) {
            None => return Ok(FrameRoute::DmaBuf),
            Some(why) => refused.push(format!("dmabuf import refused: {why}")),
        }
    }
    if refused.is_empty() {
        return Err(format!(
            "{} delivers no DMABuf or CUDA frames",
            decoder.name
        ));
    }
    Err(refused.join("; "))
}

impl DecoderCaps {
    pub fn accepts_depth(&self, depth: u8) -> bool {
        self.bit_depths.is_empty() || self.bit_depths.contains(&depth)
    }

    pub fn refusal_for(
        &self,
        codec: &str,
        depth: Option<u8>,
        width: u32,
        height: u32,
    ) -> Option<String> {
        let unsupported_depth = depth.filter(|d| !self.accepts_depth(*d));
        if !self.codec.eq_ignore_ascii_case(codec) {
            Some(format!("decodes {}, source is {codec}", self.codec))
        } else if let Some(depth) = unsupported_depth {
            Some(format!("no {depth} bit support"))
        } else if width > self.max_width || height > self.max_height {
            Some(format!(
                "{width}x{height} exceeds {}x{}",
                self.max_width, self.max_height
            ))
        } else {
            None
        }
    }
}

pub const WINDOWED_ON_AN_SDR_OUTPUT: &str = "the picture is in a window";

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SurfaceOffer {
    pub hdr: SurfaceHdr,
    pub formats: Vec<String>,
    pub output_now: Option<crate::display_probe::OutputNow>,
    pub fullscreen: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct DisplayModes {
    pub caps: DisplayCaps,
    pub surface: Option<SurfaceOffer>,
    pub refresh_mhz: Vec<u32>,
    pub link_bit_depths: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SinkRange {
    pub name: String,
    pub caps: SinkCaps,
    pub rates: Option<(u32, u32)>,
    pub buffer_frames: Option<(u32, u32)>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum FieldOrder {
    #[default]
    Unknown,
    Progressive,
    TopFirst,
    BottomFirst,
}

impl FieldOrder {
    pub fn interlaced(self) -> bool {
        matches!(self, FieldOrder::TopFirst | FieldOrder::BottomFirst)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeinterlaceMethod {
    Bob,
    MotionAdaptive,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Deinterlace {
    None,
    Fields {
        method: DeinterlaceMethod,
        bottom_first: bool,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct DeinterlaceCaps {
    pub sampled_textures_per_stage: u32,
    pub adaptive_ms_per_megapixel: Option<f64>,
}

pub use crate::video::{FIELDS_PER_FRAME, FIELD_TEXTURES};

#[derive(Debug, Clone, PartialEq)]
pub struct VideoSource {
    pub codec: String,
    pub width: u32,
    pub height: u32,
    pub frame_rate: f32,
    pub field_order: FieldOrder,
    pub colour: ColourInfo,
}

#[derive(Debug, Clone, PartialEq)]
pub struct AudioSource {
    pub tracks: Vec<TrackDesc>,
    pub sample_rate: u32,
}

#[derive(Debug, Clone, PartialEq)]
pub struct PlaybackInputs {
    pub video: Option<VideoSource>,
    pub audio: Option<AudioSource>,
    pub video_decoders: Vec<DecoderCaps>,
    pub audio_decoders: Vec<AudioCodec>,
    pub gpu: GpuCaps,
    pub display: DisplayModes,
    pub sink: SinkRange,
    pub sink_unread: Option<String>,
    pub preference: OutputPreference,
    pub preferred_language: Option<String>,
    pub buffer_history: crate::audio_buffer::BufferHistory,
    pub decoders_not_offered: Vec<Rejected>,
    pub deinterlacer: DeinterlaceCaps,
    pub passthrough_routes: Vec<PassthroughRoute>,
    pub player_output: Option<AudioOutputCaps>,
    pub decoder_override: Option<DecoderOverride>,
}

pub struct AudioStage<'a> {
    pub decoders: &'a [AudioCodec],
    pub sink: &'a SinkRange,
    pub sink_unread: Option<&'a str>,
    pub player: Option<&'a AudioOutputCaps>,
    pub routes: &'a [PassthroughRoute],
    pub preference: OutputPreference,
    pub preferred_language: Option<&'a str>,
    pub history: &'a crate::audio_buffer::BufferHistory,
}

impl PlaybackInputs {
    pub fn decoder_candidates<'a>(
        &'a self,
        removed: &'a [String],
    ) -> Option<DecoderCandidates<'a>> {
        let source = self.video.as_ref()?;
        Some(DecoderCandidates {
            need: DecoderNeed::of(source),
            gpu: &self.gpu,
            decoders: &self.video_decoders,
            request: self.decoder_override,
            removed,
        })
    }

    fn audio_stage(&self) -> AudioStage<'_> {
        AudioStage {
            decoders: &self.audio_decoders,
            sink: &self.sink,
            sink_unread: self.sink_unread.as_deref(),
            player: self.player_output.as_ref(),
            routes: &self.passthrough_routes,
            preference: self.preference,
            preferred_language: self.preferred_language.as_deref(),
            history: &self.buffer_history,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ColourPath {
    PassThrough,
    TenBitInHalfFloat,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Rejected {
    pub stage: &'static str,
    pub option: String,
    pub reason: String,
    pub cost: Option<RouteCost>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Refusal {
    pub stage: &'static str,
    pub reason: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct VideoPlan {
    pub decoder: DecoderCaps,
    pub decoder_cost: Option<RouteCost>,
    pub decoder_request: Option<DecoderOverride>,
    pub over_frame_interval_ms: Option<f64>,
    pub frames: FrameRoute,
    pub deinterlace: Deinterlace,
    pub planes: [PlaneFormat; 2],
    pub texture_bit_depth: u8,
    pub colour_path: ColourPath,
    pub render: RenderPlan,
    pub refresh_mhz: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudioPlan {
    pub choice: Candidate,
    pub via: Option<String>,
    pub rate: u32,
    pub channels: u32,
    pub buffer: crate::audio_buffer::BufferChoice,
}

#[derive(Debug, Clone, PartialEq)]
pub struct PlaybackPlan {
    pub video: Option<Result<VideoPlan, Refusal>>,
    pub audio: Option<Result<AudioPlan, Refusal>>,
    pub rejected: Vec<Rejected>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OptionState {
    Chosen,
    Alternative,
    Refused,
}

impl OptionState {
    pub fn label(self) -> &'static str {
        match self {
            OptionState::Chosen => "Chosen",
            OptionState::Alternative => "Available",
            OptionState::Refused => "Not possible",
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct PlanOption {
    pub stage: String,
    pub name: String,
    pub state: OptionState,
    pub reason: String,
    pub cost: Option<RouteCost>,
}

pub const RANKED_BELOW: &str = "ranked below the chosen route";
pub const BETTER_DECODER: &str = "a better ranked decoder was chosen";
pub const COST_UNKNOWN: &str = "unknown";
pub const SOFTWARE_REQUESTED: &str = "software requested";
pub const HARDWARE_REQUESTED: &str = "hardware requested";
pub const HARDWARE_DECODE_OFF: &str = "hardware decode is off for this play";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DecoderOverride {
    Software,
    Hardware,
    HardwareDisabled,
}

impl DecoderOverride {
    pub fn reason(self) -> &'static str {
        match self {
            DecoderOverride::Software => SOFTWARE_REQUESTED,
            DecoderOverride::Hardware => HARDWARE_REQUESTED,
            DecoderOverride::HardwareDisabled => HARDWARE_DECODE_OFF,
        }
    }

    pub fn keeps(self, hardware: bool) -> bool {
        match self {
            DecoderOverride::Software | DecoderOverride::HardwareDisabled => !hardware,
            DecoderOverride::Hardware => hardware,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecoderNeed {
    pub codec: String,
    pub width: u32,
    pub height: u32,
    pub depth: Option<u8>,
}

pub fn known_depth(bit_depth: Option<u8>) -> Option<u8> {
    bit_depth.filter(|depth| *depth > 0)
}

impl DecoderNeed {
    pub fn of(source: &VideoSource) -> DecoderNeed {
        DecoderNeed {
            codec: source.codec.clone(),
            width: source.width,
            height: source.height,
            depth: known_depth(Some(source.colour.bit_depth)),
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct RankedDecoder {
    pub index: usize,
    pub decoder: DecoderCaps,
    pub cost: Option<RouteCost>,
}

pub struct DecoderCandidates<'a> {
    pub need: DecoderNeed,
    pub gpu: &'a GpuCaps,
    pub decoders: &'a [DecoderCaps],
    pub request: Option<DecoderOverride>,
    pub removed: &'a [String],
}

pub fn audio_route_name(c: &Candidate) -> String {
    format!(
        "{}, {} channels, {}",
        c.codec.display(),
        c.channels,
        c.route.display()
    )
}

fn chosen(stage: &str, name: String, reason: String) -> PlanOption {
    PlanOption {
        stage: stage.into(),
        name,
        state: OptionState::Chosen,
        reason,
        cost: None,
    }
}

fn decoder_option_reason(v: &VideoPlan) -> String {
    let mut reason = decoder_reason(&v.decoder, v.decoder_cost.as_ref(), v.decoder_request);
    if let Some(over) = v.over_frame_interval_ms {
        reason =
            format!("{reason}, over the frame interval by {over:.1} ms, frames will be dropped");
    }
    reason
}

pub fn decoder_reason(
    decoder: &DecoderCaps,
    cost: Option<&RouteCost>,
    request: Option<DecoderOverride>,
) -> String {
    let mut reason = if decoder.hardware {
        "hardware decoder".to_string()
    } else {
        "software decoder".to_string()
    };
    if let Some(request) = request {
        reason = format!("{reason}, {}", request.reason());
    }
    if let Some(cost) = cost {
        reason = format!("{reason}, {}", cost.text());
    }
    reason
}

pub fn options(plan: &PlaybackPlan) -> Vec<PlanOption> {
    let mut out = Vec::new();
    match &plan.video {
        Some(Ok(v)) => {
            let mut option = chosen("decoder", v.decoder.name.clone(), decoder_option_reason(v));
            option.cost = v.decoder_cost.clone();
            out.push(option);
            out.push(chosen(
                "frames",
                v.frames.display().to_string(),
                format!("{} bit", v.texture_bit_depth),
            ));
            if let Deinterlace::Fields { method, .. } = v.deinterlace {
                out.push(chosen(
                    "deinterlace",
                    match method {
                        DeinterlaceMethod::Bob => "Deinterlaced line by line",
                        DeinterlaceMethod::MotionAdaptive => "Deinterlaced with motion detection",
                    }
                    .to_string(),
                    String::new(),
                ));
            }
            out.push(chosen(
                "output",
                output_name(v.render.output).to_string(),
                tone_map_text(v.render.tone_map),
            ));
            if let Some(mhz) = v.refresh_mhz {
                out.push(chosen(
                    "refresh",
                    format!("{:.3} Hz", f64::from(mhz) / 1000.0),
                    String::new(),
                ));
            }
        }
        Some(Err(r)) => out.push(PlanOption {
            stage: r.stage.into(),
            name: "video".into(),
            state: OptionState::Refused,
            reason: r.reason.clone(),
            cost: None,
        }),
        None => {}
    }
    match &plan.audio {
        Some(Ok(a)) => out.push(chosen(
            "audio route",
            audio_route_name(&a.choice),
            match &a.via {
                Some(via) => format!("via {via}, {} Hz", a.rate),
                None => format!("{} channels out at {} Hz", a.channels, a.rate),
            },
        )),
        Some(Err(r)) => out.push(PlanOption {
            stage: r.stage.into(),
            name: "audio".into(),
            state: OptionState::Refused,
            reason: r.reason.clone(),
            cost: None,
        }),
        None => {}
    }
    out.extend(plan.rejected.iter().map(|r| PlanOption {
        stage: r.stage.into(),
        name: r.option.clone(),
        state: if r.reason == RANKED_BELOW
            || r.reason.starts_with(RANKED_BELOW)
            || r.reason.starts_with(BETTER_DECODER)
        {
            OptionState::Alternative
        } else {
            OptionState::Refused
        },
        reason: r.reason.clone(),
        cost: r.cost.clone(),
    }));
    out
}

pub fn plan(inputs: &PlaybackInputs, removed: &[String]) -> PlaybackPlan {
    let mut rejected = Vec::new();
    let video = inputs
        .video
        .as_ref()
        .map(|v| plan_video(v, inputs, removed, &mut rejected));
    let audio = inputs
        .audio
        .as_ref()
        .map(|a| plan_audio_stage(a, &inputs.audio_stage(), removed, &mut rejected));
    PlaybackPlan {
        video,
        audio,
        rejected,
    }
}

fn unknown_peak_from_source(inputs: &PlaybackInputs, rejected: &mut Vec<Rejected>) -> DisplayCaps {
    let mut caps = inputs.display.caps;
    if caps.kind == DisplayKind::Sdr || caps.peak_nits > 0.0 {
        return caps;
    }
    let source_peak = inputs
        .video
        .as_ref()
        .map(|v| v.colour.source_peak_nits())
        .filter(|p| *p > 0.0);
    match source_peak {
        Some(peak) => {
            rejected.push(Rejected {
                stage: "output",
                option: "display peak luminance".into(),
                reason: format!("the display reports none, using the source peak {peak} nits so nothing is tone mapped away"),
                cost: None,
            });
            caps.peak_nits = peak;
        }
        None => {
            rejected.push(Rejected {
                stage: "output",
                option: "display peak luminance".into(),
                reason:
                    "neither the display nor the source reports a peak, HDR output is not promised"
                        .into(),
                cost: None,
            });
            return DisplayCaps::sdr();
        }
    }
    caps
}

fn effective_display(inputs: &PlaybackInputs, rejected: &mut Vec<Rejected>) -> DisplayCaps {
    let caps = unknown_peak_from_source(inputs, rejected);
    let needs_deep = matches!(caps.target, OutputEncoding::Pq | OutputEncoding::Hlg);
    let deep_link = inputs.display.link_bit_depths.iter().any(|d| *d >= 10);
    if caps.kind != DisplayKind::Sdr && needs_deep && !deep_link {
        rejected.push(Rejected {
            stage: "output",
            option: format!("{:?} output", caps.target),
            reason: "the display link carries no more than 8 bits".to_string(),
            cost: None,
        });
        return DisplayCaps::sdr();
    }
    let Some(offer) = inputs.display.surface.as_ref() else {
        if caps.kind != DisplayKind::Sdr {
            rejected.push(Rejected {
                stage: "output",
                option: format!("{:?} output", caps.target),
                reason: "the window surface was not read, so no HDR output is promised".to_string(),
                cost: None,
            });
            return DisplayCaps::sdr();
        }
        return caps;
    };
    output_for_surface(caps, offer, &inputs.gpu, rejected)
}

pub fn output_for_surface(
    caps: DisplayCaps,
    offer: &SurfaceOffer,
    gpu: &GpuCaps,
    rejected: &mut Vec<Rejected>,
) -> DisplayCaps {
    if caps.kind == DisplayKind::Sdr {
        return caps;
    }
    let surface = offer.hdr;
    let surface_offers = match caps.target {
        OutputEncoding::Pq => surface.pq,
        OutputEncoding::Hlg => surface.hlg,
        OutputEncoding::ScrgbLinear => surface.scrgb,
        OutputEncoding::Srgb => true,
    };
    if !surface_offers {
        rejected.push(Rejected {
            stage: "output",
            option: format!("{:?} output", caps.target),
            reason: format!(
                "the window surface offers no such colour space, it offers: {}",
                offer.formats.join(", ")
            ),
            cost: None,
        });
        return DisplayCaps::sdr();
    }
    let needs_deep = matches!(caps.target, OutputEncoding::Pq | OutputEncoding::Hlg);
    if needs_deep && !gpu.rgb10a2_surface {
        rejected.push(Rejected {
            stage: "output",
            option: format!("{:?} output", caps.target),
            reason: format!("{} offers no 10 bit surface", gpu.name),
            cost: None,
        });
        return DisplayCaps::sdr();
    }
    if let Some(now) = &offer.output_now {
        use crate::display_probe::OutputMode;
        let in_that_mode = match caps.target {
            OutputEncoding::Pq => now.mode == OutputMode::Pq,
            OutputEncoding::Hlg => now.mode == OutputMode::Hlg,
            OutputEncoding::ScrgbLinear => now.mode != OutputMode::Sdr,
            OutputEncoding::Srgb => true,
        };
        if !in_that_mode && !offer.fullscreen {
            rejected.push(Rejected {
                stage: "output",
                option: format!("{} output", output_name(caps.target)),
                reason: format!(
                    "{} is in {} mode and {WINDOWED_ON_AN_SDR_OUTPUT}, so it is tone mapped; fullscreen sends HDR and the compositor switches the output",
                    now.label(),
                    now.transfer
                ),
                cost: None,
            });
            return DisplayCaps::sdr();
        }
    }
    caps
}

pub fn ten_bit_layout(texture_format_16bit_norm: bool) -> (ColourPath, [PlaneFormat; 2]) {
    if texture_format_16bit_norm {
        (
            ColourPath::PassThrough,
            [PlaneFormat::R16Unorm, PlaneFormat::Rg16Unorm],
        )
    } else {
        (
            ColourPath::TenBitInHalfFloat,
            [PlaneFormat::R16Float, PlaneFormat::Rg16Float],
        )
    }
}

fn plan_video(
    v: &VideoSource,
    inputs: &PlaybackInputs,
    removed: &[String],
    rejected: &mut Vec<Rejected>,
) -> Result<VideoPlan, Refusal> {
    let depth = v.colour.bit_depth.max(8);
    rejected.extend(inputs.decoders_not_offered.iter().cloned());
    let candidates = DecoderCandidates {
        need: DecoderNeed::of(v),
        gpu: &inputs.gpu,
        decoders: &inputs.video_decoders,
        request: inputs.decoder_override,
        removed,
    };
    let Some(first) = rank_decoders(&candidates, rejected).into_iter().next() else {
        return Err(Refusal {
            stage: "decoder",
            reason: format!(
                "no decoder offers {} at {depth} bit {}x{}",
                v.codec, v.width, v.height
            ),
        });
    };
    let (decoder, decoder_cost) = (first.decoder, first.cost);
    let over_frame_interval_ms = decoder_cost
        .as_ref()
        .zip(frame_interval_ms(v.frame_rate))
        .and_then(|(cost, interval)| {
            let ms = cost.ms_per_frame();
            (ms > interval).then_some(ms - interval)
        });
    let frames = match frame_route(&decoder, &inputs.gpu, depth) {
        Ok(route) => route,
        Err(_) if decoder.native.is_empty() => FrameRoute::CpuCopy,
        Err(reason) => {
            rejected.push(Rejected {
                stage: "frames",
                option: decoder.native.join(" "),
                reason,
                cost: None,
            });
            FrameRoute::CpuCopy
        }
    };
    let display = effective_display(inputs, rejected);
    let render = plan_colour(&v.colour, &display);
    let (texture_bit_depth, colour_path, planes) = if depth <= 8 {
        (
            8,
            ColourPath::PassThrough,
            [PlaneFormat::R8, PlaneFormat::Rg8],
        )
    } else {
        let (path, planes) = ten_bit_layout(inputs.gpu.texture_format_16bit_norm);
        if path == ColourPath::TenBitInHalfFloat {
            rejected.push(Rejected {
                stage: "texture",
                option: "16 bit normalised planes".into(),
                reason: format!("{} lacks 16 bit normalised textures", inputs.gpu.name),
                cost: None,
            });
        }
        (16, path, planes)
    };
    let limit = inputs.gpu.max_texture_dimension;
    if v.width > limit || v.height > limit {
        return Err(Refusal {
            stage: "texture",
            reason: format!(
                "{}x{} frames exceed the {limit} texture size of {}, no renderer path scales them down",
                v.width, v.height, inputs.gpu.name
            ),
        });
    }
    let refresh_mhz = pick_refresh(v.frame_rate, &inputs.display.refresh_mhz, rejected);
    let deinterlace = plan_deinterlace(v, &inputs.deinterlacer, &inputs.gpu.name, rejected);
    Ok(VideoPlan {
        decoder,
        decoder_cost,
        decoder_request: inputs.decoder_override,
        over_frame_interval_ms,
        frames,
        deinterlace,
        planes,
        texture_bit_depth,
        colour_path,
        render,
        refresh_mhz,
    })
}

pub fn plan_deinterlace(
    v: &VideoSource,
    caps: &DeinterlaceCaps,
    gpu: &str,
    rejected: &mut Vec<Rejected>,
) -> Deinterlace {
    let mut reject = |method: &str, reason: String| {
        rejected.push(Rejected {
            stage: "deinterlace",
            option: method.into(),
            reason,
            cost: None,
        })
    };
    let bottom_first = match v.field_order {
        FieldOrder::Progressive => return Deinterlace::None,
        FieldOrder::Unknown => {
            reject(
                "bob",
                "the stream does not state a field order, it is shown as progressive".into(),
            );
            return Deinterlace::None;
        }
        FieldOrder::TopFirst => false,
        FieldOrder::BottomFirst => true,
    };
    if caps.sampled_textures_per_stage < FIELD_TEXTURES {
        reject(
            "bob",
            format!(
                "{gpu} samples {} textures per shader stage, the field pass needs {FIELD_TEXTURES}",
                caps.sampled_textures_per_stage
            ),
        );
        return Deinterlace::None;
    }
    let fields = |method| Deinterlace::Fields {
        method,
        bottom_first,
    };
    if let Some(rate) = caps
        .adaptive_ms_per_megapixel
        .filter(|_| v.frame_rate > 0.0)
    {
        let cost = rate * f64::from(v.width) * f64::from(v.height) / PIXELS_PER_MEGAPIXEL;
        let budget = MS_PER_SECOND / (f64::from(v.frame_rate) * f64::from(FIELDS_PER_FRAME));
        if cost > budget {
            reject(
                "motion adaptive",
                format!(
                    "a {}x{} field takes {cost:.1} ms on {gpu}, longer than the {budget:.1} ms field interval",
                    v.width, v.height
                ),
            );
            return fields(DeinterlaceMethod::Bob);
        }
    }
    fields(DeinterlaceMethod::MotionAdaptive)
}

fn outranks(candidate: &RouteCost, incumbent: &RouteCost) -> bool {
    let (a, b) = (candidate.ms_per_frame(), incumbent.ms_per_frame());
    if (a - b).abs() > candidate.spread_ms() + incumbent.spread_ms() {
        return a < b;
    }
    match (candidate.cpu_share, incumbent.cpu_share) {
        (Some(ca), Some(cb)) if ca != cb => ca < cb,
        _ => false,
    }
}

pub fn rank_decoders(
    candidates: &DecoderCandidates<'_>,
    rejected: &mut Vec<Rejected>,
) -> Vec<RankedDecoder> {
    let DecoderCandidates {
        need,
        gpu,
        decoders,
        request,
        removed,
    } = candidates;
    let request = *request;
    let renderer = gpu.pci_bus_id.as_deref();
    let mut ranked: Vec<(usize, &DecoderCaps)> = decoders.iter().enumerate().collect();
    ranked.sort_by_key(|(_, d)| {
        (
            !d.hardware,
            on_another_gpu(d.pci_bus_id.as_deref(), renderer),
        )
    });
    let option_name = |d: &DecoderCaps| {
        let twins = decoders.iter().filter(|o| o.name == d.name);
        match d.pci_bus_id.as_deref().filter(|_| twins.count() > 1) {
            Some(pci) => format!("{} on {pci}", d.name),
            None => d.name.clone(),
        }
    };
    let mut playable: Vec<(usize, &DecoderCaps, Option<RouteCost>)> = Vec::new();
    for (index, d) in ranked {
        let refusal = if removed.contains(&d.name) {
            Some("failed at open, removed from the plan".to_string())
        } else if request.is_some_and(|r| !r.keeps(d.hardware)) {
            request.map(|r| r.reason().to_string())
        } else {
            d.refusal_for(&need.codec, need.depth, need.width, need.height)
        };
        match refusal {
            Some(reason) => rejected.push(Rejected {
                stage: "decoder",
                option: option_name(d),
                reason,
                cost: None,
            }),
            None => playable.push((
                index,
                d,
                need.depth
                    .and_then(|depth| candidate_cost(d, need.width, need.height, depth, gpu)),
            )),
        }
    }
    let mut order: Vec<RankedDecoder> = Vec::new();
    let mut left = playable;
    while !left.is_empty() {
        let mut winner = 0usize;
        for (index, (_, _, cost)) in left.iter().enumerate().skip(1) {
            let best = left.get(winner).and_then(|(_, _, best)| best.as_ref());
            if let (Some(best), Some(cost)) = (best, cost.as_ref()) {
                if outranks(cost, best) {
                    winner = index;
                }
            }
        }
        let (index, decoder, cost) = left.remove(winner);
        order.push(RankedDecoder {
            index,
            decoder: decoder.clone(),
            cost,
        });
    }
    let winner = match order.first() {
        Some(w) => (w.decoder.clone(), w.cost.clone()),
        None => return order,
    };
    for other in order.iter().skip(1) {
        let reason = match (winner.1.as_ref(), other.cost.as_ref()) {
            (Some(winner_cost), Some(own_cost)) => format!(
                "{RANKED_BELOW}: {} estimates {}; this route estimates {}",
                winner.0.name,
                winner_cost.text(),
                own_cost.text()
            ),
            (Some(winner_cost), None) => format!(
                "{RANKED_BELOW}: {} estimates {}; this route's estimate is {COST_UNKNOWN}",
                winner.0.name,
                winner_cost.text()
            ),
            _ => match other_gpu_reason(other.decoder.pci_bus_id.as_deref(), renderer)
                .filter(|_| other.decoder.hardware)
            {
                Some(why) => format!("{BETTER_DECODER}: {why}"),
                None => BETTER_DECODER.to_string(),
            },
        };
        rejected.push(Rejected {
            stage: "decoder",
            option: option_name(&other.decoder),
            reason,
            cost: other.cost.clone(),
        });
    }
    order
}

fn pick_refresh(fps: f32, modes: &[u32], rejected: &mut Vec<Rejected>) -> Option<u32> {
    if fps <= 0.0 || modes.is_empty() {
        return None;
    }
    let fps_mhz = fps * 1000.0;
    let mut best: Option<(u32, u32)> = None;
    for &m in modes {
        let ratio = m as f32 / fps_mhz;
        let n = ratio.round();
        if n >= 1.0 && (ratio - n).abs() / n < 0.005 {
            let n = n as u32;
            if best.is_none_or(|(bn, _)| n < bn) {
                best = Some((n, m));
            }
        } else {
            rejected.push(Rejected {
                stage: "refresh",
                option: format!("{m} mHz"),
                reason: format!("not a whole multiple of {fps} fps"),
                cost: None,
            });
        }
    }
    best.map(|(_, m)| m)
}

pub const PLAYER_DECODES: &str =
    "the player that draws the frames has no bitstream output, it decodes the sound to PCM";

pub fn plan_audio_track(source: &AudioSource, stage: &AudioStage) -> Result<AudioPlan, Refusal> {
    plan_audio_stage(source, stage, &[], &mut Vec::new())
}

pub const AUDIO_BUFFER_STAGE: &str = "audio buffer";

pub fn audio_options(source: &AudioSource, stage: &AudioStage) -> Vec<PlanOption> {
    let mut rejected = Vec::new();
    let audio = plan_audio_stage(source, stage, &[], &mut rejected);
    options(&PlaybackPlan {
        video: None,
        audio: Some(audio),
        rejected,
    })
}

pub fn bitstream_table(stage: &AudioStage) -> Vec<BitstreamVerdict> {
    let pcm = SinkCaps::pcm(1);
    AudioCodec::BITSTREAMS
        .iter()
        .map(|codec| {
            let source = AudioSource {
                tracks: vec![TrackDesc {
                    index: 0,
                    codec: *codec,
                    channels: 1,
                    language: None,
                    default: true,
                    object_audio: false,
                    description: false,
                }],
                sample_rate: 0,
            };
            let mut rejected = Vec::new();
            let (caps, _) = passthrough_caps(&source, stage, &[], &pcm, &mut rejected);
            BitstreamVerdict {
                codec: *codec,
                refusal: rejected
                    .into_iter()
                    .next()
                    .map(|r| r.reason)
                    .filter(|_| !caps.accepts_bitstream(*codec)),
            }
        })
        .collect()
}

pub const AUDIO_PASSTHROUGH_STAGE: &str = "audio passthrough";

fn passthrough_caps(
    a: &AudioSource,
    stage: &AudioStage,
    removed: &[String],
    pcm: &SinkCaps,
    rejected: &mut Vec<Rejected>,
) -> (SinkCaps, Vec<(AudioCodec, String)>) {
    let mut caps = pcm.clone();
    let mut via: Vec<(AudioCodec, String)> = Vec::new();
    let mut codecs: Vec<AudioCodec> = Vec::new();
    for t in &a.tracks {
        if t.codec.is_bitstream() && !codecs.contains(&t.codec) {
            codecs.push(t.codec);
        }
    }
    for codec in codecs {
        let Some(bitstream) = codec.bitstream() else {
            continue;
        };
        if stage.player.is_some_and(|p| !p.accepts(bitstream)) {
            rejected.push(Rejected {
                stage: AUDIO_PASSTHROUGH_STAGE,
                option: format!("{} passthrough", codec.display()),
                reason: PLAYER_DECODES.into(),
                cost: None,
            });
            continue;
        }
        if stage.routes.is_empty() && !pcm.accepts_bitstream(codec) {
            rejected.push(Rejected {
                stage: AUDIO_PASSTHROUGH_STAGE,
                option: format!("{} passthrough", codec.display()),
                reason: "no passthrough route was detected on this device".into(),
                cost: None,
            });
        }
        for route in stage.routes {
            let mut refuse = |reason: String| {
                rejected.push(Rejected {
                    stage: AUDIO_PASSTHROUGH_STAGE,
                    option: format!("{} passthrough via {}", codec.display(), route.name),
                    reason,
                    cost: None,
                })
            };
            if removed.contains(&route.name) {
                refuse("failed at open, removed from the plan".into());
                continue;
            }
            if let Some(why) = route.refusal(bitstream, a.sample_rate, stage.preference) {
                refuse(why);
                continue;
            }
            if via.iter().any(|(c, _)| *c == codec) {
                refuse("an earlier route already carries it".into());
                continue;
            }
            let max_channels = route.core_verdict(bitstream).and_then(|v| v.max_channels);
            caps.accept_bitstream(codec, max_channels.map(u32::from));
            via.push((codec, route.name.clone()));
        }
    }
    (caps, via)
}

#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn bitstream_choice(
    route: &crate::audio_passthrough::PassthroughRoute,
    preference: OutputPreference,
    pcm_channels: u32,
    track: &TrackDesc,
    sample_rate: u32,
) -> Result<(), String> {
    let source = AudioSource {
        tracks: vec![track.clone()],
        sample_rate,
    };
    let sink = SinkRange {
        name: route.name.clone(),
        caps: SinkCaps::pcm(pcm_channels),
        rates: None,
        buffer_frames: None,
    };
    let player = crate::audio_passthrough::player_caps(
        &crate::audio_passthrough::AudioOutputCaps::default(),
    );
    let stage = AudioStage {
        decoders: &[track.codec],
        sink: &sink,
        sink_unread: None,
        player: Some(&player),
        routes: std::slice::from_ref(route),
        preference,
        preferred_language: None,
        history: &Default::default(),
    };
    let mut rejected = Vec::new();
    let plan = plan_audio_stage(&source, &stage, &[], &mut rejected).map_err(|r| r.reason)?;
    if plan.choice.route == crate::audio_policy::Route::Passthrough {
        return Ok(());
    }
    if !track.codec.is_bitstream() {
        return Err(format!(
            "{} is not a bitstream format",
            track.codec.display()
        ));
    }
    Err(rejected
        .into_iter()
        .find(|r| r.stage == AUDIO_PASSTHROUGH_STAGE)
        .map_or_else(
            || crate::audio_passthrough::PREFERS_PCM.to_string(),
            |r| format!("{}: {}", r.option, r.reason),
        ))
}

fn plan_audio_stage(
    a: &AudioSource,
    stage: &AudioStage,
    removed: &[String],
    rejected: &mut Vec<Rejected>,
) -> Result<AudioPlan, Refusal> {
    let native = |t: &TrackDesc| stage.decoders.contains(&t.codec);
    let other = |_: &TrackDesc| false;
    let decoders = Decoders {
        native: &native,
        other: &other,
    };
    let mut sink = match stage.sink_unread {
        Some(why) => {
            rejected.push(Rejected {
                stage: "audio sink",
                option: "sink ranges".into(),
                reason: format!("could not read the sink ({why}); the source rate and channels are kept for decoded audio"),
                cost: None,
            });
            let widest = a
                .tracks
                .iter()
                .map(|t| t.channels)
                .max()
                .unwrap_or_default();
            SinkRange {
                name: stage.sink.name.clone(),
                caps: SinkCaps::pcm(widest),
                rates: None,
                buffer_frames: None,
            }
        }
        None => stage.sink.clone(),
    };
    if let Some(player) = stage.player {
        sink.caps.max_channels = sink.caps.max_channels.min(player.max_pcm_channels());
    }
    let (route_caps, via) = passthrough_caps(a, stage, removed, &sink.caps, rejected);
    let candidates = plan_audio(
        &a.tracks,
        &route_caps,
        &decoders,
        stage.preference,
        stage.preferred_language,
    );
    let Some(choice) = candidates.first().cloned() else {
        return Err(Refusal {
            stage: "audio route",
            reason: NOTHING_PLAYS.into(),
        });
    };
    for c in candidates.iter().skip(1) {
        rejected.push(Rejected {
            stage: "audio route",
            option: audio_route_name(c),
            reason: RANKED_BELOW.into(),
            cost: None,
        });
    }
    let passes = choice.route == crate::audio_policy::Route::Passthrough;
    let rate = match sink.rates.filter(|_| !passes) {
        Some((lo, hi)) => {
            let r = a.sample_rate.clamp(lo, hi.max(lo));
            if r != a.sample_rate {
                rejected.push(Rejected {
                    stage: "audio rate",
                    option: format!("{} Hz", a.sample_rate),
                    reason: format!("sink accepts {lo} to {hi} Hz, resampling to {r}"),
                    cost: None,
                });
            }
            r
        }
        None => a.sample_rate,
    };
    let channels = if passes {
        choice.channels
    } else {
        sink.caps.output_channels(choice.channels)
    };
    let via = via
        .into_iter()
        .find(|(codec, _)| passes && *codec == choice.codec)
        .map(|(_, name)| name);
    let mapped_down = a
        .tracks
        .iter()
        .find(|t| t.index == choice.track)
        .and_then(|t| route_caps.maps_bitstream_down(t))
        .filter(|_| passes);
    if let Some(listed) = mapped_down {
        rejected.push(Rejected {
            stage: "audio channels",
            option: format!("{} channels", choice.channels),
            reason: format!(
                "the sink lists {listed} channels for {}, it maps the rest down itself",
                choice.codec.display()
            ),
            cost: None,
        });
    }
    if channels != choice.channels {
        rejected.push(Rejected {
            stage: "audio channels",
            option: format!("{} channels", choice.channels),
            reason: format!("sink takes {channels}, downmixing"),
            cost: None,
        });
    }
    let decision = crate::audio_buffer::decide(&sink.name, sink.buffer_frames, stage.history);
    let buffer = decision.choice;
    rejected.push(Rejected {
        stage: AUDIO_BUFFER_STAGE,
        option: "buffer size".into(),
        reason: decision.reason,
        cost: None,
    });
    Ok(AudioPlan {
        choice,
        via,
        rate,
        channels,
        buffer,
    })
}
