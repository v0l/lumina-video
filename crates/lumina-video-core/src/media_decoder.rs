use std::collections::BTreeMap;
use std::sync::atomic::AtomicBool;
use std::sync::mpsc::{sync_channel, Receiver, TryRecvError};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::abr::{AbrController, AbrDecision, SwitchBackOff};
use crate::audio::AudioSamples;
use crate::audio_policy::{self, AudioCodec, Playability, SinkCaps, TrackDesc};
use crate::decode_path::{DecodePathInfo, DecodePathReason, StreamParams};
use crate::media_backend::{
    ticks_to_duration, ticks_to_us, AudioDecode, AudioDecoderProvider, AudioOutput, ContainerInfo,
    DecoderOptions, Demuxer, MediaError, MediaProviders, Packet, RawVideoDecoder, RawVideoSpec,
    Receive, StreamInfo, StreamKind, SubtitleDecode, VideoDecode, VideoDecoderProvider,
    REQUEST_DEADLINE,
};
use crate::media_info::{
    normalize_language, strip_markup, subtitle_flags_from_title, validate_speed, AudioTrack,
    Chapter, EmbeddedCue, MediaInfoHandle, SubtitleKind, SubtitleTrackInfo, Variant, VariantSwitch,
};
#[cfg(not(target_arch = "wasm32"))]
use crate::playback_plan::DecoderCaps;
use crate::read_ahead::ReadAhead;
use crate::video::{HwAccelType, VideoDecoderBackend, VideoError, VideoFrame, VideoMetadata};

pub fn decoder_options() -> DecoderOptions {
    DecoderOptions {
        threads: std::thread::available_parallelism()
            .map(|n| n.get().min(8))
            .unwrap_or(2),
    }
}

pub fn decoder_cpu_share() -> Option<f64> {
    let cores = std::thread::available_parallelism().ok()?.get();
    Some(decoder_options().threads as f64 / cores as f64)
}

pub fn open_raw_decoder(
    providers: &MediaProviders,
    spec: &RawVideoSpec,
    hardware_disabled: bool,
) -> Result<(RawVideoDecoder, DecodePathInfo), MediaError> {
    let mut reason = if hardware_disabled {
        DecodePathReason::HardwareDisabledByHost
    } else if providers.hardware_video.is_empty() {
        DecodePathReason::CapabilityQuery("no hardware decoder on this platform".into())
    } else {
        DecodePathReason::CapabilityQuery("no hardware decoder supports this stream".into())
    };
    if !hardware_disabled {
        for hw in &providers.hardware_video {
            match hw.supports_raw(spec.codec) {
                Ok(()) => match hw.open_raw(spec) {
                    Ok(raw) => return Ok((raw, DecodePathInfo::hardware(hw.name()))),
                    Err(e) => {
                        tracing::warn!("{} failed to open: {e}", hw.name());
                        reason = DecodePathReason::HardwareOpenFailed(e.to_string());
                    }
                },
                Err(why) => reason = DecodePathReason::CapabilityQuery(why),
            }
        }
    }
    providers
        .software_video
        .supports_raw(spec.codec)
        .map_err(MediaError::Unsupported)?;
    let raw = providers.software_video.open_raw(spec)?;
    Ok((raw, DecodePathInfo::software(reason)))
}

fn software_not_allowed(variant: usize) -> VideoError {
    VideoError::Generic(format!(
        "variant {variant} needs software decode and software fallback is off"
    ))
}

fn video_error(e: MediaError) -> VideoError {
    match e {
        MediaError::Open(s) => VideoError::OpenFailed(s),
        MediaError::Unsupported(s) => VideoError::UnsupportedFormat(s),
        MediaError::Decode(s) => VideoError::DecodeFailed(s),
        MediaError::Seek(s) => VideoError::SeekFailed(s),
    }
}

pub fn stream_params(stream: &StreamInfo) -> StreamParams {
    StreamParams {
        codec: stream.codec.clone(),
        profile: stream.profile.clone(),
        bit_depth: stream.bit_depth.unwrap_or(8),
        width: stream.width,
        height: stream.height,
    }
}

#[cfg(not(target_arch = "wasm32"))]
fn provider_name(
    provider: &dyn VideoDecoderProvider,
    stream: &StreamInfo,
    hardware: bool,
) -> String {
    provider_caps(provider, stream, hardware).name
}

fn open_software(
    providers: &MediaProviders,
    video: &StreamInfo,
    options: DecoderOptions,
    reason: DecodePathReason,
) -> Result<(Box<dyn VideoDecode>, DecodePathInfo), VideoError> {
    let software = providers.software_video.as_ref();
    let decoder = software.open(video, options).map_err(video_error)?;
    let name = provider_name(software, video, false);
    Ok((decoder, DecodePathInfo::software(reason).named(name)))
}

#[cfg(target_arch = "wasm32")]
fn provider_name(
    provider: &dyn VideoDecoderProvider,
    stream: &StreamInfo,
    _hardware: bool,
) -> String {
    provider
        .hardware_label(stream)
        .unwrap_or_else(|| provider.name().to_string())
}

#[cfg(not(target_arch = "wasm32"))]
fn provider_caps(
    provider: &dyn VideoDecoderProvider,
    stream: &StreamInfo,
    hardware: bool,
) -> crate::playback_plan::DecoderCaps {
    provider
        .decoder_caps(stream)
        .unwrap_or_else(|| crate::playback_plan::DecoderCaps {
            name: provider
                .hardware_label(stream)
                .unwrap_or_else(|| provider.name().to_string()),
            hardware,
            codec: stream.codec.clone(),
            max_width: crate::capabilities::UNBOUNDED,
            max_height: crate::capabilities::UNBOUNDED,
            bit_depths: Vec::new(),
            native: Vec::new(),
            pci_bus_id: None,
            decode_ms_per_frame: None,
            decode_spread_ms: None,
            decode_source: None,
            cpu_share: if hardware {
                Some(crate::playback_plan::HARDWARE_DECODE_CPU_SHARE)
            } else {
                decoder_cpu_share()
            },
        })
}

fn reference_program(info: &ContainerInfo) -> Option<usize> {
    info.programs
        .iter()
        .filter(|p| p.bit_rate > 0)
        .min_by_key(|p| p.bit_rate)
        .map(|p| p.index)
        .or_else(|| info.programs.first().map(|p| p.index))
}

pub fn audio_track_indices(info: &ContainerInfo) -> Vec<usize> {
    let reference = reference_program(info);
    let in_reference = |index: usize| {
        reference.is_some_and(|r| {
            info.programs
                .iter()
                .any(|p| p.index == r && p.streams.contains(&index))
        })
    };
    let in_other_program = |index: usize| {
        info.programs
            .iter()
            .any(|p| Some(p.index) != reference && p.streams.contains(&index))
    };
    info.streams_of(StreamKind::Audio)
        .map(|s| s.index)
        .filter(|&i| in_reference(i) || !in_other_program(i))
        .collect()
}

pub fn initial_audio_stream(info: &ContainerInfo) -> Option<&StreamInfo> {
    let tracks = audio_track_indices(info);
    let streams: Vec<&StreamInfo> = tracks.iter().filter_map(|&i| info.streams.get(i)).collect();
    streams
        .iter()
        .find(|s| s.default)
        .or_else(|| streams.first())
        .copied()
}

const SINK_CHANNELS: u32 = 2;

fn sink_caps() -> SinkCaps {
    SinkCaps::pcm(SINK_CHANNELS)
}

fn audio_candidates(info: &ContainerInfo) -> Vec<&StreamInfo> {
    audio_track_indices(info)
        .into_iter()
        .filter_map(|i| info.streams.get(i))
        .collect()
}

fn track_descs(candidates: &[&StreamInfo]) -> Vec<TrackDesc> {
    candidates
        .iter()
        .enumerate()
        .map(|(i, s)| TrackDesc {
            index: i as u32,
            codec: AudioCodec::classify(&s.codec),
            channels: if s.channels > 0 { s.channels } else { 2 },
            language: s.language.as_deref().and_then(normalize_language),
            default: s.default,
            object_audio: s.object_audio(),
            description: s.beside_the_main_sound(),
        })
        .collect()
}

fn decoder_query<'a>(
    candidates: &'a [&'a StreamInfo],
    provider: &'a dyn AudioDecoderProvider,
) -> impl Fn(&TrackDesc) -> bool + 'a {
    move |track| {
        candidates
            .get(track.index as usize)
            .is_some_and(|s| provider.supports(s).is_ok())
    }
}

pub fn preferred_audio_stream(
    info: &ContainerInfo,
    provider: &dyn AudioDecoderProvider,
) -> Option<usize> {
    let candidates = audio_candidates(info);
    let descs = track_descs(&candidates);
    let has_decoder = decoder_query(&candidates, provider);
    let wanted = audio_policy::wanted_language();
    let language = audio_policy::language_to_open(&descs, wanted.as_deref());
    let pick = audio_policy::choose_track(&descs, &sink_caps(), language, &has_decoder);
    pick.and_then(|i| candidates.get(i as usize))
        .map(|s| s.index)
        .or_else(|| initial_audio_stream(info).map(|s| s.index))
        .or_else(|| info.best(StreamKind::Audio).map(|s| s.index))
}

pub fn tracks_from_info(
    info: &ContainerInfo,
    media: &MediaInfoHandle,
    audio_provider: &dyn AudioDecoderProvider,
) {
    let candidates = audio_candidates(info);
    let descs = track_descs(&candidates);
    let sink = sink_caps();
    let has_decoder = decoder_query(&candidates, audio_provider);
    let audio: Vec<AudioTrack> = candidates
        .iter()
        .zip(&descs)
        .map(|(s, d)| AudioTrack {
            index: d.index,
            id: s.index.to_string(),
            language: s.language.as_deref().and_then(normalize_language),
            title: s.title.clone(),
            codec: Some(s.codec.clone()),
            channels: (s.channels > 0).then_some(s.channels),
            sample_rate: (s.sample_rate > 0).then_some(s.sample_rate),
            bitrate: (s.bit_rate > 0).then_some(s.bit_rate as u32),
            default: s.default,
            object_audio: s.object_audio(),
            unavailable: match audio_policy::playability(d, &sink, &has_decoder) {
                Playability::Unavailable(why) => Some(why),
                Playability::Playable { .. } => None,
            },
        })
        .collect();
    let subs: Vec<SubtitleTrackInfo> = info
        .streams_of(StreamKind::Subtitle)
        .enumerate()
        .map(|(i, s)| {
            let (forced, sdh) = subtitle_flags_from_title(s.title.as_deref().unwrap_or(""));
            SubtitleTrackInfo {
                index: i as u32,
                id: s.index.to_string(),
                language: s.language.as_deref().and_then(normalize_language),
                title: s.title.clone(),
                codec: Some(s.codec.clone()),
                kind: if s.bitmap_subtitle {
                    SubtitleKind::Bitmap
                } else {
                    SubtitleKind::Text
                },
                forced: forced || s.forced,
                sdh: sdh || s.hearing_impaired,
                default: s.default,
            }
        })
        .collect();
    let chapters: Vec<Chapter> = info
        .chapters
        .iter()
        .map(|c| Chapter {
            start: c.start,
            end: c.end,
            title: c.title.clone(),
        })
        .collect();
    let selected = audio_policy::choose_track(&descs, &sink, None, &has_decoder)
        .or_else(|| audio.iter().find(|t| t.default).map(|t| t.index))
        .or_else(|| audio.first().map(|t| t.index));
    media.update(|m| {
        m.audio_tracks = audio;
        m.subtitle_tracks = subs;
        m.chapters = chapters;
        m.selected_audio = selected;
        m.selected_subtitle = None;
    });
}

#[derive(Debug, Clone, PartialEq)]
pub struct VariantMap {
    pub variants: Vec<Variant>,
    pub program_of: Vec<usize>,
}

pub fn variant_map(info: &ContainerInfo) -> VariantMap {
    let found: Vec<Variant> = info
        .programs
        .iter()
        .filter(|p| p.bit_rate > 0 && program_video_stream(info, p.index).is_some())
        .map(|p| Variant {
            index: 0,
            bitrate: p.bit_rate,
            width: p.width,
            height: p.height,
            codecs: None,
            uri: Some(p.index.to_string()),
        })
        .collect();
    let variants = crate::media_info::finish_variants(found);
    let program_of = variants
        .iter()
        .map(|v| {
            v.uri
                .as_deref()
                .and_then(|u| u.parse().ok())
                .unwrap_or_default()
        })
        .collect();
    let variants = variants
        .into_iter()
        .map(|mut v| {
            v.uri = None;
            v
        })
        .collect();
    VariantMap {
        variants,
        program_of,
    }
}

pub fn opening_video_stream(info: &ContainerInfo) -> Option<&StreamInfo> {
    let map = variant_map(info);
    match AbrController::new(&map.variants) {
        Some(abr) => map
            .program_of
            .get(abr.current())
            .and_then(|&p| program_video_stream(info, p))
            .and_then(|i| info.streams.get(i)),
        None => info.best(StreamKind::Video),
    }
}

fn program_video_stream(info: &ContainerInfo, program: usize) -> Option<usize> {
    info.programs
        .get(program)?
        .streams
        .iter()
        .copied()
        .find(|&i| {
            info.streams
                .get(i)
                .is_some_and(|s| s.kind == StreamKind::Video)
        })
}

struct Adaptive {
    map: VariantMap,
    abr: AbrController,
    pinned: Option<usize>,
    active: usize,
    back_off: SwitchBackOff,
    wanted: Option<Wanted>,
}

#[derive(Debug, Clone)]
struct Wanted {
    target: usize,
    why: String,
}

impl Adaptive {
    fn decided(&mut self, decision: AbrDecision) {
        let AbrDecision::Switch(target) = decision else {
            return;
        };
        if self.back_off.holds(target, Instant::now()) {
            self.abr.pin(self.active);
            return;
        }
        self.wanted = Some(Wanted {
            target,
            why: self.abr.why().to_string(),
        });
    }
}

const CHOSEN_BY_HAND: &str = "chosen by hand";
const JOIN_POLL: Duration = Duration::from_millis(2);

struct Joined {
    demuxer: ReadAhead,
    info: ContainerInfo,
    video: StreamInfo,
    decoder: Box<dyn VideoDecode>,
    path: DecodePathInfo,
}

struct Join {
    wanted: Wanted,
    started: Instant,
    answer: Receiver<Result<Joined, VideoError>>,
    ready: Option<Joined>,
    first: Option<(Packet, i64)>,
    read_until_us: Option<i64>,
    waiting: Option<Instant>,
    old_ended: Option<Result<(), VideoError>>,
}

impl Join {
    fn advance(&mut self, sent_pts_us: Option<i64>) -> Result<(), VideoError> {
        let late = self.started.elapsed() >= REQUEST_DEADLINE;
        if self.ready.is_none() {
            match self.answer.try_recv() {
                Ok(joined) => self.ready = Some(joined?),
                Err(TryRecvError::Empty) if !late => return Ok(()),
                Err(TryRecvError::Empty) => {
                    return Err(VideoError::OpenFailed("the variant did not open".into()))
                }
                Err(TryRecvError::Disconnected) => {
                    return Err(VideoError::OpenFailed("the variant reader stopped".into()))
                }
            }
        }
        let Some(joined) = self.ready.as_mut() else {
            return Ok(());
        };
        while self.first.is_none() {
            match joined.demuxer.try_read() {
                Some(Ok(Some(p))) => {
                    let at = packet_us(p.pts, &joined.video);
                    self.read_until_us = self.read_until_us.max(at);
                    if let Some(at) = at.filter(|at| {
                        p.stream == joined.video.index
                            && p.keyframe
                            && sent_pts_us.is_none_or(|sent| *at > sent)
                    }) {
                        self.first = Some((p, at));
                    }
                }
                Some(Ok(None)) => {
                    return Err(VideoError::OpenFailed(
                        "the variant ended before a picture to join at".into(),
                    ))
                }
                Some(Err(e)) => return Err(video_error(e)),
                None if late => {
                    return Err(VideoError::OpenFailed(
                        "the variant has no picture to join at".into(),
                    ))
                }
                None => break,
            }
        }
        Ok(())
    }

    fn cut_us(&self) -> Option<i64> {
        self.first.as_ref().map(|(_, at)| *at)
    }

    fn holds_next_group(&mut self, sent: Option<Sent>) -> bool {
        let group = sent.map_or(0, |s| s.next_dts_us - s.group_dts_us);
        let level = sent
            .zip(self.read_until_us)
            .is_some_and(|(s, read)| read + group >= s.pts_us);
        if self.first.is_some() || !level {
            return false;
        }
        let since = *self.waiting.get_or_insert_with(Instant::now);
        since.elapsed() < Duration::from_micros(group.max(0) as u64)
    }
}

#[derive(Debug, Clone, Copy)]
struct Sent {
    pts_us: i64,
    next_dts_us: i64,
    group_dts_us: i64,
}

enum Input {
    Packet(Packet),
    End,
    Cut,
}

fn packet_us(ticks: Option<i64>, stream: &StreamInfo) -> Option<i64> {
    ticks_to_us(ticks?, stream.time_base)
}

fn subtitle_streams(info: &ContainerInfo) -> Vec<usize> {
    info.streams_of(StreamKind::Subtitle)
        .map(|s| s.index)
        .collect()
}

pub struct MediaVideoDecoder {
    cancel: Arc<AtomicBool>,
    providers: Arc<MediaProviders>,
    url: String,
    demuxer: ReadAhead,
    info: ContainerInfo,
    video: StreamInfo,
    decoder: Box<dyn VideoDecode>,
    metadata: VideoMetadata,
    media: MediaInfoHandle,
    subtitle: Option<(usize, Box<dyn SubtitleDecode>)>,
    subtitle_streams: Vec<usize>,
    origin: Duration,
    discard_until: Option<Duration>,
    last_pts: Option<Duration>,
    last_side: crate::colour::FrameColour,
    hdr10_plus_by_pts: BTreeMap<Duration, crate::colour::Hdr10Plus>,
    eof_sent: bool,
    eof: bool,
    hardware_disabled: bool,
    software_fallback: bool,
    path: DecodePathInfo,
    path_handle: crate::decode_path::DecodePathHandle,
    hardware_errors: u32,
    hardware_silent_packets: u32,
    key_seen: bool,
    packets_since_key: u32,
    key_interval_packets: u32,
    adaptive: Option<Adaptive>,
    join: Option<Join>,
    joined: bool,
    cutting: bool,
    held: Option<Packet>,
    sent: Option<Sent>,
    needs_key: bool,
    live: bool,
    seek_refused: bool,
}

const MAX_PENDING_HDR10_PLUS: usize = 64;
const HARDWARE_MAX_CONSECUTIVE_ERRORS: u32 = 3;
const H264_MAX_DPB_FRAMES: u32 = 16;
const HARDWARE_MAX_PACKETS_WITHOUT_OUTPUT: u32 = 3 * H264_MAX_DPB_FRAMES;

impl MediaVideoDecoder {
    pub fn open(url: &str, providers: Arc<MediaProviders>) -> Result<Self, VideoError> {
        Self::open_with(url, providers, false)
    }

    pub fn open_with(
        url: &str,
        providers: Arc<MediaProviders>,
        hardware_disabled: bool,
    ) -> Result<Self, VideoError> {
        Self::open_with_cancel(
            url,
            providers,
            hardware_disabled,
            Arc::new(AtomicBool::new(false)),
        )
    }

    pub fn open_with_cancel(
        url: &str,
        providers: Arc<MediaProviders>,
        hardware_disabled: bool,
        cancel: Arc<AtomicBool>,
    ) -> Result<Self, VideoError> {
        let mut demuxer = providers
            .demuxer
            .open_cancellable(url, Arc::clone(&cancel))
            .map_err(video_error)?;
        let info = demuxer.info().clone();
        let map = variant_map(&info);
        let adaptive = AbrController::new(&map.variants).map(|abr| {
            let active = abr.current();
            Adaptive {
                map,
                abr,
                pinned: None,
                active,
                back_off: SwitchBackOff::default(),
                wanted: None,
            }
        });
        let video = opening_video_stream(&info)
            .cloned()
            .ok_or_else(|| VideoError::OpenFailed("No video stream found".to_string()))?;
        let (decoder, path) = Self::pick_decoder(&providers, &video, url, hardware_disabled)?;
        let media = MediaInfoHandle::new();
        tracks_from_info(&info, &media, providers.audio.as_ref());
        let variants = adaptive
            .as_ref()
            .map(|a| a.map.variants.clone())
            .unwrap_or_default();
        let active = adaptive.as_ref().map(|a| a.active as u32);
        let live = demuxer.is_live();
        let seek_refused = !demuxer.can_seek();
        media.update(|m| {
            m.live = live;
            m.seek_refused = seek_refused;
            m.variants = variants;
            m.active_variant = active;
        });
        let metadata = VideoMetadata {
            width: video.width,
            height: video.height,
            duration: info.duration,
            frame_rate: video.frame_rate.unwrap_or(30.0),
            codec: video.codec.clone(),
            pixel_aspect_ratio: video.pixel_aspect_ratio.unwrap_or(1.0),
            start_time: None,
        };
        let subtitle_streams = subtitle_streams(&info);
        let origin = info.origin();
        demuxer
            .set_active_streams(&[video.index])
            .map_err(video_error)?;
        let demuxer = ReadAhead::spawn_checked(demuxer);
        media.add_hls(demuxer.hls());
        Ok(Self {
            cancel,
            providers,
            url: url.to_string(),
            demuxer,
            info,
            video,
            decoder,
            metadata,
            media,
            subtitle: None,
            subtitle_streams,
            origin,
            discard_until: None,
            last_pts: None,
            last_side: Default::default(),
            hdr10_plus_by_pts: BTreeMap::new(),
            eof_sent: false,
            eof: false,
            hardware_disabled,
            software_fallback: true,
            path_handle: crate::decode_path::DecodePathHandle::new(path.clone()),
            path,
            hardware_errors: 0,
            hardware_silent_packets: 0,
            key_seen: false,
            packets_since_key: 0,
            key_interval_packets: 0,
            adaptive,
            join: None,
            joined: false,
            cutting: false,
            held: None,
            sent: None,
            needs_key: false,
            live,
            seek_refused,
        })
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn pick_decoder(
        providers: &MediaProviders,
        video: &StreamInfo,
        url: &str,
        hardware_disabled: bool,
    ) -> Result<(Box<dyn VideoDecode>, DecodePathInfo), VideoError> {
        use crate::playback_plan::{DecoderCandidates, DecoderNeed, DecoderOverride};
        let options = decoder_options();
        let request = providers
            .decoder_override
            .or_else(|| hardware_disabled.then_some(DecoderOverride::HardwareDisabled));
        let gpu = providers
            .gpu
            .clone()
            .or_else(crate::capabilities::opened_gpu)
            .unwrap_or_else(crate::playback_plan::GpuCaps::unread);
        let mut entries: Vec<(&dyn VideoDecoderProvider, bool)> = providers
            .hardware_video
            .iter()
            .map(|hw| (hw.as_ref(), true))
            .collect();
        entries.push((providers.software_video.as_ref(), false));
        let decoders: Vec<DecoderCaps> = entries
            .iter()
            .map(|(provider, hardware)| {
                let mut caps = provider_caps(*provider, video, *hardware);
                if !*hardware {
                    if let Some(rate) = crate::capabilities::decode_rate(url, video) {
                        caps.decode_ms_per_frame = Some(rate.ms_per_frame);
                        caps.decode_spread_ms = Some(rate.spread_ms);
                        caps.decode_source = Some(rate.source);
                    }
                }
                caps
            })
            .collect();
        let candidates = DecoderCandidates {
            need: DecoderNeed {
                codec: video.codec.clone(),
                width: video.width,
                height: video.height,
                depth: crate::playback_plan::known_depth(video.bit_depth),
            },
            gpu: &gpu,
            decoders: &decoders,
            request,
            removed: &[],
        };
        let mut rejected = Vec::new();
        let ranked = crate::playback_plan::rank_decoders(&candidates, &mut rejected);
        let mut reason = match request {
            Some(DecoderOverride::Software) => DecodePathReason::Requested,
            Some(DecoderOverride::HardwareDisabled) => DecodePathReason::HardwareDisabledByHost,
            _ if providers.hardware_video.is_empty() => {
                DecodePathReason::CapabilityQuery("no hardware decoder on this platform".into())
            }
            _ => {
                DecodePathReason::CapabilityQuery("no hardware decoder supports this stream".into())
            }
        };
        let hardware_allowed = request.is_none_or(|r| r.keeps(true));
        for (index, (provider, hardware)) in entries.iter().enumerate() {
            let unranked = ranked.iter().all(|r| r.index != index);
            if *hardware && hardware_allowed && unranked {
                if let Err(why) = provider.supports(video) {
                    reason = DecodePathReason::CapabilityQuery(why);
                }
            }
        }
        let software_outranks_hardware = request.is_none()
            && ranked.first().is_some_and(|first| !first.decoder.hardware)
            && ranked.iter().any(|r| r.decoder.hardware);
        for choice in &ranked {
            let Some((provider, hardware)) = entries.get(choice.index).copied() else {
                continue;
            };
            if hardware {
                match provider.supports(video) {
                    Ok(()) => match provider.open(video, options) {
                        Ok(decoder) => {
                            let label = provider
                                .hardware_label(video)
                                .unwrap_or_else(|| provider.name().into());
                            let mut info =
                                DecodePathInfo::hardware(label).named(&choice.decoder.name);
                            if let Some(note) = provider.frame_route_note(video) {
                                info.reason = DecodePathReason::CapabilityQuery(note);
                            }
                            return Ok((decoder, info));
                        }
                        Err(e) => {
                            tracing::warn!("{} failed to open: {e}", provider.name());
                            reason = DecodePathReason::HardwareOpenFailed(e.to_string());
                        }
                    },
                    Err(why) => reason = DecodePathReason::CapabilityQuery(why),
                }
                continue;
            }
            if software_outranks_hardware {
                reason = DecodePathReason::CapabilityQuery(crate::playback_plan::decoder_reason(
                    &choice.decoder,
                    choice.cost.as_ref(),
                    request,
                ));
            }
            tracing::info!("software decode path: {reason:?}");
            let decoder = provider.open(video, options).map_err(video_error)?;
            return Ok((
                decoder,
                DecodePathInfo::software(reason).named(&choice.decoder.name),
            ));
        }
        tracing::info!("software decode path: {reason:?}");
        open_software(providers, video, options, reason)
    }

    #[cfg(target_arch = "wasm32")]
    fn pick_decoder(
        providers: &MediaProviders,
        video: &StreamInfo,
        _url: &str,
        hardware_disabled: bool,
    ) -> Result<(Box<dyn VideoDecode>, DecodePathInfo), VideoError> {
        let reason = if hardware_disabled {
            DecodePathReason::HardwareDisabledByHost
        } else {
            DecodePathReason::CapabilityQuery("decoder ranking is not compiled on wasm32".into())
        };
        open_software(providers, video, decoder_options(), reason)
    }

    fn selected_subtitle_stream(&self) -> Option<usize> {
        let sel = self.media.snapshot().selected_subtitle?;
        self.subtitle_streams.get(sel as usize).copied()
    }

    fn apply_active_streams(&mut self) -> Result<(), VideoError> {
        let mut active = vec![self.video.index];
        if let Some(s) = self.selected_subtitle_stream() {
            active.push(s);
        }
        self.demuxer
            .set_active_streams(&active)
            .map_err(video_error)
    }

    pub fn stream_params(&self) -> StreamParams {
        stream_params(&self.video)
    }

    pub fn container(&self) -> &ContainerInfo {
        &self.info
    }

    #[cfg(all(
        ffmpeg_backend,
        any(target_os = "linux", target_os = "macos", target_os = "windows")
    ))]
    pub fn colour(&self) -> Option<crate::colour::ColourInfo> {
        crate::ffmpeg_media::stream_colour(&self.video).map(|c| c.with_frame(&self.last_side))
    }

    pub fn active_variant(&self) -> Option<u32> {
        self.adaptive.as_ref().map(|a| a.active as u32)
    }

    pub fn abr_current(&self) -> Option<usize> {
        self.adaptive.as_ref().map(|a| a.abr.current())
    }

    fn resync_abr_to_active(&mut self) {
        if let Some(a) = self.adaptive.as_mut() {
            a.abr.pin(a.active);
        }
    }

    fn switch_variant(&mut self, wanted: Wanted) -> Result<(), VideoError> {
        let Some(active) = self.adaptive.as_ref().map(|a| a.active) else {
            return Ok(());
        };
        if self.join.as_ref().map(|j| j.wanted.target) == Some(wanted.target) {
            return Ok(());
        }
        if !self.cutting {
            self.join = None;
        }
        if wanted.target == active {
            return Ok(());
        }
        if self.cutting {
            if let Some(a) = self.adaptive.as_mut() {
                a.wanted = Some(wanted);
            }
            return Ok(());
        }
        let started = Instant::now();
        let switched = if self.joined || self.demuxer.is_live() {
            match self.start_join(wanted.clone()) {
                Ok(()) => return Ok(()),
                Err(e) => Err(e),
            }
        } else {
            self.switch_by_seek(wanted.target)
        };
        self.settle_switch(&wanted, started, active, switched)
    }

    fn settle_switch(
        &mut self,
        wanted: &Wanted,
        started: Instant,
        from: usize,
        switched: Result<(), VideoError>,
    ) -> Result<(), VideoError> {
        let to = wanted.target;
        let took = started.elapsed();
        let ms = took.as_millis();
        let why = &wanted.why;
        match &switched {
            Ok(()) => {
                if let Some(a) = self.adaptive.as_mut() {
                    a.active = to;
                    a.back_off.accepted(to);
                }
                self.media.update(|m| m.active_variant = Some(to as u32));
                tracing::info!(
                    "variant switch {from} -> {to} ({}x{}) after {ms} ms at {:?}: {why}",
                    self.video.width,
                    self.video.height,
                    self.last_pts
                );
            }
            Err(e) => {
                self.resync_abr_to_active();
                let wait = self
                    .adaptive
                    .as_mut()
                    .map(|a| a.back_off.refused(to, Instant::now()));
                tracing::warn!(
                    "variant switch {from} -> {to} refused after {ms} ms, wanted because {why}: {e}; not tried again for {:.0} s",
                    wait.unwrap_or_default().as_secs_f64()
                );
            }
        }
        self.media.push_variant_switch(VariantSwitch {
            from: from as u32,
            to: to as u32,
            why: why.clone(),
            took,
            at: self.last_pts,
            refused: switched.as_ref().err().map(|e| e.to_string()),
        });
        switched
    }

    fn start_join(&mut self, wanted: Wanted) -> Result<(), VideoError> {
        let variant = self
            .adaptive
            .as_ref()
            .and_then(|a| a.map.variants.get(wanted.target))
            .cloned()
            .ok_or_else(|| VideoError::Generic(format!("no variant {}", wanted.target)))?;
        let started = Instant::now();
        let target = wanted.target;
        let (tx, answer) = sync_channel(1);
        let providers = Arc::clone(&self.providers);
        let cancel = Arc::clone(&self.cancel);
        let url = self.url.clone();
        let hardware_disabled = self.hardware_disabled;
        let software_fallback = self.software_fallback;
        let frame_rate = self.video.frame_rate;
        let position = self.last_pts.map(|p| p.saturating_add(self.origin));
        std::thread::Builder::new()
            .name("variant-join".into())
            .spawn(move || {
                let opened = (|| {
                    let mut demuxer = providers
                        .demuxer
                        .open_variant(&url, &variant, cancel)
                        .map_err(video_error)?;
                    let info = demuxer.info().clone();
                    let mut video = info
                        .best(StreamKind::Video)
                        .cloned()
                        .ok_or_else(|| VideoError::OpenFailed("No video stream found".into()))?;
                    video.frame_rate = frame_rate.or(video.frame_rate);
                    if let Some(position) = position.filter(|_| demuxer.can_seek()) {
                        match demuxer.seek(position) {
                            Err(e) if demuxer.is_live() => {
                                tracing::debug!("joining the variant at its live edge: {e}");
                            }
                            sought => sought.map_err(video_error)?,
                        }
                    }
                    let (decoder, path) =
                        Self::pick_decoder(&providers, &video, &url, hardware_disabled)?;
                    if !software_fallback && path.is_software() {
                        return Err(software_not_allowed(target));
                    }
                    demuxer
                        .set_active_streams(&[video.index])
                        .map_err(video_error)?;
                    Ok(Joined {
                        demuxer: ReadAhead::spawn_checked(demuxer),
                        info,
                        video,
                        decoder,
                        path,
                    })
                })();
                let _ = tx.send(opened);
            })
            .map_err(|e| VideoError::Generic(format!("variant reader thread: {e}")))?;
        self.join = Some(Join {
            wanted,
            started,
            answer,
            ready: None,
            first: None,
            read_until_us: None,
            waiting: None,
            old_ended: None,
        });
        Ok(())
    }

    fn finish_join(&mut self) {
        self.cutting = false;
        let Some((mut join, joined)) = self.join.take().and_then(|mut j| {
            let joined = j.ready.take()?;
            Some((j, joined))
        }) else {
            return;
        };
        self.demuxer = joined.demuxer;
        self.media.add_hls(self.demuxer.hls());
        self.info = joined.info;
        self.video = joined.video;
        self.decoder = joined.decoder;
        self.path = joined.path;
        self.joined = true;
        self.subtitle = None;
        self.subtitle_streams = subtitle_streams(&self.info);
        self.eof_sent = false;
        self.held = join.first.take().map(|(p, _)| p);
        self.adopt_new_stream();
        if self.selected_subtitle_stream().is_some() {
            if let Err(e) = self.apply_active_streams() {
                tracing::warn!("the subtitles of the new variant are not read: {e}");
            }
        }
        let from = self.adaptive.as_ref().map_or(0, |a| a.active);
        let _ = self.settle_switch(&join.wanted, join.started, from, Ok(()));
    }

    fn refuse_join(&mut self, why: VideoError) {
        let Some(join) = self.join.take() else {
            return;
        };
        let from = self.adaptive.as_ref().map_or(0, |a| a.active);
        let _ = self.settle_switch(&join.wanted, join.started, from, Err(why));
        if let Some(a) = self.adaptive.as_mut() {
            if a.pinned.take().is_some() {
                self.media.update(|m| m.selected_variant = None);
            }
        }
    }

    fn adopt_new_stream(&mut self) {
        self.metadata.width = self.video.width;
        self.metadata.height = self.video.height;
        if let Some(fps) = self.video.frame_rate {
            self.metadata.frame_rate = fps;
        }
        self.discard_until = self.last_pts.or(self.discard_until);
        self.sent = None;
        self.needs_key = false;
        self.last_side = Default::default();
        self.hdr10_plus_by_pts.clear();
        self.path_handle.set(self.path.clone());
        self.hardware_errors = 0;
        self.hardware_silent_packets = 0;
        self.restart_key_tracking();
    }

    fn next_input(&mut self) -> Result<Input, VideoError> {
        if self.join.is_none() {
            if let Some(p) = self.held.take() {
                return Ok(Input::Packet(p));
            }
        }
        if let Some(wanted) = self.adaptive.as_mut().and_then(|a| a.wanted.take()) {
            let _ = self.switch_variant(wanted);
        }
        loop {
            let Some(join) = self.join.as_mut() else {
                return self.read_packet();
            };
            if let Err(why) = join.advance(self.sent.map(|s| s.pts_us)) {
                let ended = join.old_ended.take();
                self.refuse_join(why);
                return match ended {
                    Some(ended) => ended.map(|()| Input::End),
                    None => self.read_packet(),
                };
            }
            let cut = join.cut_us();
            let reached = self
                .sent
                .zip(cut)
                .is_some_and(|(sent, cut)| sent.next_dts_us >= cut);
            if cut.is_some() && (reached || join.old_ended.is_some()) {
                return Ok(Input::Cut);
            }
            if join.started.elapsed() >= REQUEST_DEADLINE {
                let ahead = self
                    .sent
                    .zip(cut)
                    .map_or(0, |(sent, cut)| cut - sent.next_dts_us);
                if ahead <= REQUEST_DEADLINE.as_micros() as i64 {
                    return Ok(Input::Cut);
                }
                self.refuse_join(VideoError::OpenFailed(
                    "the variant is not on the same timeline".into(),
                ));
                continue;
            }
            if join.old_ended.is_none() {
                let next = match self.held.take() {
                    Some(p) => Some(Ok(Some(p))),
                    None => self.demuxer.try_read(),
                };
                match next {
                    Some(Ok(Some(p)))
                        if p.keyframe
                            && p.stream == self.video.index
                            && join.holds_next_group(self.sent) =>
                    {
                        self.held = Some(p);
                    }
                    Some(Ok(Some(p))) => {
                        join.waiting = None;
                        let at = packet_us(p.dts.or(p.pts), &self.video);
                        let past = p.stream == self.video.index
                            && at.zip(cut).is_some_and(|(at, cut)| at >= cut);
                        if past {
                            return Ok(Input::Cut);
                        }
                        return Ok(Input::Packet(p));
                    }
                    Some(Ok(None)) => join.old_ended = Some(Ok(())),
                    Some(Err(e)) => join.old_ended = Some(Err(video_error(e))),
                    None => {}
                }
            }
            std::thread::sleep(JOIN_POLL);
        }
    }

    fn note_sent(&mut self, packet: &Packet) {
        let Some(pts_us) = packet_us(packet.pts.or(packet.dts), &self.video) else {
            return;
        };
        let dts_us = packet_us(packet.dts.or(packet.pts), &self.video).unwrap_or(pts_us);
        let length_us = ticks_to_us(packet.duration, self.video.time_base).unwrap_or(0);
        self.sent = Some(Sent {
            pts_us: self.sent.map_or(pts_us, |s| s.pts_us.max(pts_us)),
            next_dts_us: dts_us + length_us,
            group_dts_us: self
                .sent
                .filter(|_| !packet.keyframe)
                .map_or(dts_us, |s| s.group_dts_us),
        });
    }

    fn past_the_cut(&self, pts: Duration) -> bool {
        self.cutting
            && self
                .join
                .as_ref()
                .and_then(Join::cut_us)
                .is_some_and(|cut| pts.as_micros() as i64 >= cut)
    }

    fn switch_by_seek(&mut self, variant: usize) -> Result<(), VideoError> {
        let Some(adaptive) = self.adaptive.as_ref() else {
            return Ok(());
        };
        let stream = adaptive
            .map
            .program_of
            .get(variant)
            .and_then(|&p| program_video_stream(&self.info, p))
            .and_then(|i| self.info.streams.get(i))
            .cloned()
            .ok_or_else(|| VideoError::Generic(format!("no variant {variant}")))?;
        let (decoder, path) =
            Self::pick_decoder(&self.providers, &stream, &self.url, self.hardware_disabled)?;
        if !self.software_fallback && path.is_software() {
            return Err(software_not_allowed(variant));
        }
        let previous = (
            std::mem::replace(&mut self.video, stream),
            std::mem::replace(&mut self.decoder, decoder),
            std::mem::replace(&mut self.path, path),
            std::mem::replace(&mut self.eof_sent, false),
        );
        let resume = self.last_pts.or(self.discard_until).unwrap_or_default();
        let applied = self.apply_active_streams().and_then(|()| {
            self.demuxer
                .seek(resume.saturating_add(self.origin))
                .map_err(video_error)
        });
        if let Err(e) = applied {
            let (video, decoder, path, eof_sent) = previous;
            self.video = video;
            self.decoder = decoder;
            self.path = path;
            self.eof_sent = eof_sent;
            let _ = self.apply_active_streams();
            self.decoder.flush();
            self.discard_until = self.last_pts.or(self.discard_until);
            return Err(e);
        }
        self.adopt_new_stream();
        Ok(())
    }

    fn subtitle_packet(&mut self, packet: &Packet) {
        let Some(wanted) = self.selected_subtitle_stream() else {
            return;
        };
        if wanted != packet.stream {
            return;
        }
        if self.subtitle.as_ref().is_none_or(|(i, _)| *i != wanted) {
            let Some(stream) = self.info.streams.get(wanted) else {
                return;
            };
            match self.providers.subtitle.open(stream) {
                Ok(dec) => self.subtitle = Some((wanted, dec)),
                Err(e) => {
                    tracing::warn!("subtitle decoder: {e}");
                    return;
                }
            }
        }
        let Some((_, dec)) = self.subtitle.as_mut() else {
            return;
        };
        let id = wanted.to_string();
        if let Ok(cues) = dec.decode(packet) {
            for cue in cues {
                self.media.push_cue(EmbeddedCue {
                    start: cue.start.saturating_sub(self.origin),
                    end: cue.end.saturating_sub(self.origin),
                    text: strip_markup(&cue.text),
                    stream: Some(id.clone()),
                });
            }
        }
    }

    fn read_packet(&mut self) -> Result<Input, VideoError> {
        let started = Instant::now();
        let packet = self.demuxer.read().map_err(video_error)?;
        let read_time = self
            .demuxer
            .last_read_elapsed()
            .unwrap_or_else(|| started.elapsed());
        let live = self.demuxer.is_live();
        let seek_refused = !self.demuxer.can_seek();
        if (live, seek_refused) != (self.live, self.seek_refused) {
            self.live = live;
            self.seek_refused = seek_refused;
            self.media.update(|m| {
                m.live = live;
                m.seek_refused = seek_refused;
            });
        }
        if let (Some(p), Some(a)) = (&packet, self.adaptive.as_mut()) {
            if a.pinned.is_none() {
                let bytes = p.bytes().len();
                let decision = if live {
                    let media =
                        ticks_to_duration(p.duration, self.video.time_base).unwrap_or_default();
                    a.abr.record_live_read(bytes, read_time, media, p.keyframe)
                } else {
                    a.abr.record_read(bytes, read_time)
                };
                a.decided(decision);
            }
        }
        Ok(packet.map_or(Input::End, Input::Packet))
    }
}

impl MediaVideoDecoder {
    pub fn without_software_fallback(mut self) -> Self {
        self.software_fallback = false;
        self
    }

    fn seek_raw(&mut self, position: Duration) -> Result<(), VideoError> {
        self.demuxer
            .seek(position.saturating_add(self.origin))
            .map_err(video_error)?;
        if self.join.take().is_some() {
            self.resync_abr_to_active();
        }
        self.cutting = false;
        self.held = None;
        self.sent = None;
        self.needs_key = false;
        self.decoder.flush();
        self.hardware_errors = 0;
        self.hardware_silent_packets = 0;
        self.restart_key_tracking();
        self.eof = false;
        self.eof_sent = false;
        self.discard_until = Some(position);
        self.last_pts = None;
        self.hdr10_plus_by_pts.clear();
        self.last_side.hdr10_plus = None;
        self.media.clear_cues();
        Ok(())
    }

    fn hand_over_to_software(&mut self, why: String) -> Result<(), VideoError> {
        if !self.software_fallback {
            return Err(VideoError::Generic(format!(
                "hardware decoder failed and software fallback is off: {why}"
            )));
        }
        tracing::warn!("hardware decoder failed, switching to software: {why}");
        let options = decoder_options();
        let decoder = self
            .providers
            .software_video
            .open(&self.video, options)
            .map_err(video_error)?;
        let resume = self.last_pts;
        let seek_to = resume.or(self.discard_until).unwrap_or(Duration::ZERO);
        if !self.demuxer.is_live() {
            self.demuxer
                .seek(seek_to.saturating_add(self.origin))
                .map_err(video_error)?;
        } else {
            self.needs_key = true;
        }
        self.decoder = decoder;
        self.discard_until = resume.or(self.discard_until);
        self.eof = false;
        self.eof_sent = false;
        self.hardware_disabled = true;
        self.hardware_errors = 0;
        self.hardware_silent_packets = 0;
        self.path = DecodePathInfo {
            path: crate::decode_path::DecodePath::Software,
            reason: DecodePathReason::HardwareFailedDuringPlayback(why),
            switched_at: resume,
            decoder: Some(provider_name(
                self.providers.software_video.as_ref(),
                &self.video,
                false,
            )),
        };
        self.path_handle.set(self.path.clone());
        Ok(())
    }

    fn on_decoder_error(&mut self, e: MediaError) -> Result<(), VideoError> {
        if self.path.is_software() {
            return Err(video_error(e));
        }
        if let MediaError::Unsupported(why) = &e {
            return self.hand_over_to_software(why.clone());
        }
        self.hardware_errors += 1;
        if self.hardware_errors >= HARDWARE_MAX_CONSECUTIVE_ERRORS {
            return self.hand_over_to_software(e.to_string());
        }
        Ok(())
    }

    fn restart_key_tracking(&mut self) {
        self.key_seen = false;
        self.packets_since_key = 0;
        self.key_interval_packets = 0;
    }

    fn silent_packet_limit(&self) -> u32 {
        if self.key_interval_packets == 0 {
            return u32::MAX;
        }
        HARDWARE_MAX_PACKETS_WITHOUT_OUTPUT.max(self.key_interval_packets.saturating_mul(2))
    }

    fn note_packet_sent(&mut self, packet: &Packet) -> Result<(), VideoError> {
        let keyframe = packet.keyframe;
        if self.path.is_software() {
            return Ok(());
        }
        if keyframe {
            if self.key_seen {
                self.key_interval_packets = self.packets_since_key.saturating_add(1);
            }
            self.key_seen = true;
            self.packets_since_key = 0;
        } else {
            self.packets_since_key = self.packets_since_key.saturating_add(1);
        }
        if !self.key_seen {
            return Ok(());
        }
        self.hardware_silent_packets += 1;
        if self.hardware_silent_packets >= self.silent_packet_limit() {
            return self.hand_over_to_software(format!(
                "no frame after {} packets",
                self.hardware_silent_packets
            ));
        }
        Ok(())
    }

    fn note_hdr10_plus(&mut self, packet: &Packet) {
        if self.video.codec != "hevc" {
            return;
        }
        let Some(ticks) = packet.pts else {
            return;
        };
        let Some(at) = ticks_to_duration(ticks, self.video.time_base) else {
            return;
        };
        let length_size = crate::colour_parse::hevc_length_size(&self.video.extradata);
        if let Some(h) =
            crate::colour_parse::hdr10_plus_from_hevc_packet(packet.bytes(), length_size)
        {
            if self.hdr10_plus_by_pts.len() >= MAX_PENDING_HDR10_PLUS {
                self.hdr10_plus_by_pts.pop_first();
            }
            self.hdr10_plus_by_pts.insert(at, h);
        }
    }

    fn note_decode_time(&mut self, per_frame: Duration) {
        let Some(interval) = self
            .video
            .frame_rate
            .filter(|f| f.is_finite() && *f > 0.0)
            .map(|f| Duration::from_secs_f64(1.0 / f64::from(f)))
        else {
            return;
        };
        let Some(a) = self.adaptive.as_mut() else {
            return;
        };
        if a.pinned.is_some() || self.join.is_some() || !self.path.is_software() {
            return;
        }
        let decision = a.abr.record_decode(per_frame, interval);
        a.decided(decision);
    }

    fn decode_raw(&mut self) -> Result<Option<VideoFrame>, VideoError> {
        if self.eof {
            return Ok(None);
        }
        let mut decode_time = Duration::ZERO;
        loop {
            let received_at = Instant::now();
            let received = match self.decoder.receive() {
                Ok(received) => received,
                Err(e) if self.cutting => {
                    tracing::debug!("the last pictures before a variant switch: {e}");
                    self.finish_join();
                    continue;
                }
                Err(e) => {
                    self.on_decoder_error(e)?;
                    continue;
                }
            };
            decode_time += received_at.elapsed();
            match received {
                Receive::Finished | Receive::NeedInput if self.cutting => self.finish_join(),
                Receive::Item(mut frame) => {
                    let spent = std::mem::take(&mut decode_time);
                    if self.past_the_cut(frame.pts) {
                        continue;
                    }
                    self.note_decode_time(spent);
                    self.hardware_errors = 0;
                    self.hardware_silent_packets = 0;
                    frame.side.hdr10_plus = self.hdr10_plus_by_pts.remove(&frame.pts);
                    let pts = frame.pts.saturating_sub(self.origin);
                    if let Some(target) = self.discard_until {
                        if pts < target || (pts <= target && self.last_pts.is_some()) {
                            continue;
                        }
                        self.discard_until = None;
                    }
                    self.last_pts = Some(pts);
                    let carried = std::mem::take(&mut self.last_side);
                    self.last_side = crate::colour::FrameColour {
                        mastering: frame.side.mastering.or(carried.mastering),
                        content_light: frame.side.content_light.or(carried.content_light),
                        dolby_vision_rpu: frame.side.dolby_vision_rpu.or(carried.dolby_vision_rpu),
                        hdr10_plus: frame.side.hdr10_plus.clone(),
                    };
                    return Ok(Some(VideoFrame::new(pts, frame.frame)));
                }
                Receive::Finished => {
                    self.eof = true;
                    return Ok(None);
                }
                Receive::NeedInput => {
                    if self.eof_sent {
                        self.eof = true;
                        return Ok(None);
                    }
                    match self.next_input()? {
                        Input::Packet(p) if p.stream == self.video.index => {
                            if self.needs_key && !p.keyframe {
                                continue;
                            }
                            self.needs_key = false;
                            self.note_sent(&p);
                            self.note_hdr10_plus(&p);
                            let sent_at = Instant::now();
                            if let Err(e) = self.decoder.send(&p) {
                                tracing::debug!("video packet rejected: {e}");
                            }
                            decode_time += sent_at.elapsed();
                            self.note_packet_sent(&p)?;
                        }
                        Input::Packet(p) => self.subtitle_packet(&p),
                        Input::End => {
                            self.decoder.drain();
                            self.eof_sent = true;
                        }
                        Input::Cut => {
                            self.decoder.drain();
                            self.cutting = true;
                        }
                    }
                }
            }
        }
    }
}

impl VideoDecoderBackend for MediaVideoDecoder {
    fn cancel_handle(&self) -> Option<Arc<AtomicBool>> {
        Some(Arc::clone(&self.cancel))
    }

    fn open(url: &str) -> Result<Self, VideoError>
    where
        Self: Sized,
    {
        let providers = crate::media_backend::default_providers()
            .ok_or_else(|| VideoError::DecoderInit("no media backend built".into()))?;
        Self::open(url, Arc::new(providers))
    }

    fn decode_next(&mut self) -> Result<Option<VideoFrame>, VideoError> {
        self.decode_raw()
    }

    fn pause(&mut self) -> Result<(), VideoError> {
        Ok(())
    }

    fn resume(&mut self) -> Result<(), VideoError> {
        Ok(())
    }

    fn seek(&mut self, position: Duration) -> Result<(), VideoError> {
        self.seek_raw(position)
    }

    fn metadata(&self) -> &VideoMetadata {
        &self.metadata
    }

    fn is_eof(&self) -> bool {
        self.eof
    }

    fn hw_accel_type(&self) -> HwAccelType {
        if self.path.is_software() {
            HwAccelType::None
        } else {
            HwAccelType::platform_default()
        }
    }

    fn media_info(&self) -> Option<MediaInfoHandle> {
        Some(self.media.clone())
    }

    #[cfg(all(
        ffmpeg_backend,
        any(target_os = "linux", target_os = "macos", target_os = "windows")
    ))]
    fn stream_colour(&self) -> Option<crate::colour::ColourInfo> {
        self.colour()
    }

    fn decode_path(&self) -> DecodePathInfo {
        self.path.clone()
    }

    fn decode_path_handle(&self) -> Option<crate::decode_path::DecodePathHandle> {
        Some(self.path_handle.clone())
    }

    fn timeline_origin(&self) -> Option<Duration> {
        Some(self.origin)
    }

    fn select_audio_track(&mut self, index: u32) -> Result<(), VideoError> {
        if !self
            .media
            .snapshot()
            .audio_tracks
            .iter()
            .any(|t| t.index == index)
        {
            return Err(VideoError::Generic(format!("no audio track {index}")));
        }
        self.media.update(|m| m.selected_audio = Some(index));
        Ok(())
    }

    fn select_subtitle_track(&mut self, index: Option<u32>) -> Result<(), VideoError> {
        if let Some(i) = index {
            let info = self
                .media
                .snapshot()
                .subtitle_tracks
                .into_iter()
                .find(|t| t.index == i)
                .ok_or_else(|| VideoError::Generic(format!("no subtitle track {i}")))?;
            if info.kind == SubtitleKind::Bitmap {
                return Err(VideoError::UnsupportedFormat(
                    "bitmap subtitles cannot be drawn as text".into(),
                ));
            }
        }
        self.subtitle = None;
        self.media.clear_cues();
        self.media.update(|m| m.selected_subtitle = index);
        self.apply_active_streams()?;
        if self.demuxer.is_live() {
            Ok(())
        } else {
            self.seek_raw(self.last_pts.unwrap_or(Duration::ZERO))
        }
    }

    fn select_variant(&mut self, index: Option<u32>) -> Result<(), VideoError> {
        let Some(adaptive) = self.adaptive.as_ref() else {
            return Err(VideoError::UnsupportedFormat(
                "stream is not adaptive".to_string(),
            ));
        };
        let previous = (adaptive.pinned, self.media.snapshot().selected_variant);
        let Some(adaptive) = self.adaptive.as_mut() else {
            return Ok(());
        };
        match index {
            None => adaptive.pinned = None,
            Some(i) => {
                if adaptive.map.variants.get(i as usize).is_none() {
                    return Err(VideoError::Generic(format!("no variant {i}")));
                }
                adaptive.pinned = Some(i as usize);
                adaptive.abr.pin(i as usize);
            }
        }
        self.media.update(|m| m.selected_variant = index);
        if let Some(i) = index {
            if let Some(a) = self.adaptive.as_mut() {
                a.wanted = None;
            }
            let wanted = Wanted {
                target: i as usize,
                why: CHOSEN_BY_HAND.into(),
            };
            if let Err(e) = self.switch_variant(wanted) {
                if let Some(a) = self.adaptive.as_mut() {
                    a.pinned = previous.0;
                }
                self.media.update(|m| m.selected_variant = previous.1);
                return Err(e);
            }
        }
        Ok(())
    }

    fn set_speed(&mut self, speed: f32) -> Result<(), VideoError> {
        validate_speed(speed).map_err(VideoError::Generic)?;
        self.media.update(|m| m.speed = speed);
        Ok(())
    }
}

pub struct MediaAudioDecoder {
    providers: Arc<MediaProviders>,
    demuxer: Box<dyn Demuxer>,
    decoder: Box<dyn AudioDecode>,
    stream: StreamInfo,
    audio_streams: Vec<usize>,
    output: AudioOutput,
    origin: Duration,
    relative: bool,
    eof_sent: bool,
    eof: bool,
    seeking: bool,
    empty_after_seek: u32,
    read_error: Option<String>,
    url: String,
    last_pts: Option<Duration>,
    reopened_at: Option<Duration>,
    heard_until: Option<Duration>,
}

const MAX_EMPTY_AFTER_SEEK: u32 = 100;

impl MediaAudioDecoder {
    pub fn open(
        url: &str,
        providers: Arc<MediaProviders>,
        output: AudioOutput,
        relative: bool,
    ) -> Result<Self, MediaError> {
        Self::open_cancellable(
            url,
            providers,
            output,
            relative,
            Arc::new(AtomicBool::new(false)),
        )
    }

    pub fn open_cancellable(
        url: &str,
        providers: Arc<MediaProviders>,
        output: AudioOutput,
        relative: bool,
        cancel: Arc<AtomicBool>,
    ) -> Result<Self, MediaError> {
        let mut demuxer = providers.demuxer.open_cancellable(url, cancel)?;
        let info = demuxer.info().clone();
        let tracks = audio_track_indices(&info);
        let stream = preferred_audio_stream(&info, providers.audio.as_ref())
            .and_then(|i| info.streams.get(i))
            .cloned()
            .ok_or_else(|| MediaError::Open("No audio stream found".into()))?;
        providers
            .audio
            .supports(&stream)
            .map_err(MediaError::Unsupported)?;
        let decoder = providers.audio.open(&stream, output)?;
        demuxer.set_active_streams(&[stream.index])?;
        Ok(Self {
            providers,
            url: url.to_string(),
            last_pts: None,
            reopened_at: None,
            heard_until: None,
            demuxer,
            decoder,
            stream,
            audio_streams: tracks,
            output,
            origin: info.origin(),
            relative,
            eof_sent: false,
            eof: false,
            seeking: false,
            empty_after_seek: 0,
            read_error: None,
        })
    }

    pub fn stream(&self) -> &StreamInfo {
        &self.stream
    }

    pub fn bytes_read(&self) -> Option<u64> {
        self.demuxer.bytes_read()
    }

    pub fn hls(&self) -> Option<crate::media_info::HlsCounters> {
        self.demuxer.hls()
    }

    pub fn adopt_origin(&mut self, origin: Duration) {
        self.origin = origin;
    }

    pub fn output(&self) -> AudioOutput {
        self.output
    }

    pub fn duration(&self) -> Option<Duration> {
        self.demuxer.info().duration
    }

    pub fn set_output_rate(&mut self, sample_rate: u32) {
        self.output.sample_rate = sample_rate.max(1);
        self.decoder.set_output_rate(sample_rate);
    }

    pub fn set_output_channels(&mut self, channels: u16) {
        self.decoder.set_output_channels(channels);
        self.output.channels = channels;
    }

    pub fn select_track(&mut self, track: u32) -> Result<(), MediaError> {
        let index = *self
            .audio_streams
            .get(track as usize)
            .ok_or_else(|| MediaError::Unsupported(format!("no audio track {track}")))?;
        let stream = self
            .demuxer
            .info()
            .streams
            .get(index)
            .cloned()
            .ok_or_else(|| MediaError::Unsupported(format!("no stream {index}")))?;
        self.providers
            .audio
            .supports(&stream)
            .map_err(MediaError::Unsupported)?;
        let decoder = self.providers.audio.open(&stream, self.output)?;
        self.demuxer.set_active_streams(&[index])?;
        self.decoder = decoder;
        self.stream = stream;
        self.eof = false;
        self.eof_sent = false;
        self.read_error = None;
        Ok(())
    }

    pub fn read_error(&self) -> Option<&str> {
        self.read_error.as_deref()
    }

    pub fn decode_next(&mut self) -> Result<Option<AudioSamples>, MediaError> {
        if self.eof {
            return Ok(None);
        }
        loop {
            match self.decoder.receive()? {
                Receive::Item(mut samples) => {
                    self.seeking = false;
                    self.empty_after_seek = 0;
                    if self.relative {
                        samples.pts = samples.pts.saturating_sub(self.origin);
                    }
                    if self.heard_until.is_some_and(|heard| samples.pts <= heard) {
                        continue;
                    }
                    self.heard_until = None;
                    self.last_pts = Some(samples.pts);
                    return Ok(Some(samples));
                }
                Receive::Finished => {
                    self.eof = true;
                    return Ok(None);
                }
                Receive::NeedInput => {
                    if self.eof_sent {
                        self.eof = true;
                        return Ok(None);
                    }
                    match self.demuxer.read() {
                        Ok(Some(p)) if p.stream == self.stream.index => {
                            if let Err(e) = self.decoder.send(&p) {
                                tracing::debug!("audio packet rejected: {e}");
                            }
                        }
                        Ok(Some(_)) => {}
                        Ok(None) => {
                            if self.seeking {
                                self.empty_after_seek += 1;
                                if self.empty_after_seek >= MAX_EMPTY_AFTER_SEEK {
                                    self.seeking = false;
                                    self.eof = true;
                                }
                                return Ok(None);
                            }
                            self.decoder.drain();
                            self.eof_sent = true;
                        }
                        Err(e) => {
                            if let Err(e) = self.reopen_after(e) {
                                self.read_error = Some(e.to_string());
                                return Err(e);
                            }
                        }
                    }
                }
            }
        }
    }

    pub fn is_eof(&self) -> bool {
        self.eof
    }

    fn reopen_after(&mut self, error: MediaError) -> Result<(), MediaError> {
        let at = self.last_pts.unwrap_or(Duration::ZERO);
        if !matches!(error, MediaError::Decode(_)) || self.reopened_at == Some(at) {
            return Err(error);
        }
        self.reopened_at = Some(at);
        let mut fresh = self.providers.demuxer.open(&self.url)?;
        fresh.set_active_streams(&[self.stream.index])?;
        if !fresh.is_live() {
            fresh.seek(at.saturating_add(self.origin))?;
        } else {
            self.heard_until = self.last_pts;
        }
        self.demuxer = fresh;
        self.decoder.flush();
        self.eof_sent = false;
        Ok(())
    }

    pub fn seek(&mut self, position: Duration) -> Result<(), MediaError> {
        if !self.demuxer.can_seek() {
            return Err(crate::read_ahead::live_seek_refused());
        }
        let target = if self.relative {
            position.saturating_add(self.origin)
        } else {
            position
        };
        self.demuxer.seek(target)?;
        self.decoder.flush();
        self.eof = false;
        self.eof_sent = false;
        self.seeking = true;
        self.empty_after_seek = 0;
        self.read_error = None;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::media_backend::ProgramInfo;

    fn video(index: usize, h: u32) -> StreamInfo {
        StreamInfo {
            index,
            kind: StreamKind::Video,
            codec: "h264".into(),
            extradata: Vec::new(),
            native: Default::default(),
            profile: None,
            bit_depth: Some(8),
            language: None,
            title: None,
            default: false,
            forced: false,
            hearing_impaired: false,
            bitmap_subtitle: false,
            width: h * 16 / 9,
            height: h,
            frame_rate: None,
            pixel_aspect_ratio: None,
            channels: 0,
            sample_rate: 0,
            bit_rate: 0,
            time_base: (1, 90_000),
            start_time: None,
        }
    }

    fn hls_info() -> ContainerInfo {
        ContainerInfo {
            streams: vec![video(0, 360), video(1, 180), video(2, 270)],
            programs: vec![
                ProgramInfo {
                    index: 0,
                    bit_rate: 1_500_000,
                    width: Some(640),
                    height: Some(360),
                    streams: vec![0],
                },
                ProgramInfo {
                    index: 1,
                    bit_rate: 400_000,
                    width: Some(320),
                    height: Some(180),
                    streams: vec![1],
                },
                ProgramInfo {
                    index: 2,
                    bit_rate: 800_000,
                    width: Some(480),
                    height: Some(270),
                    streams: vec![2],
                },
            ],
            ..Default::default()
        }
    }

    #[test]
    fn variants_are_ordered_by_height_and_map_back_to_programs() {
        let map = variant_map(&hls_info());
        let heights: Vec<_> = map.variants.iter().map(|v| v.height).collect();
        assert_eq!(heights, vec![Some(360), Some(270), Some(180)]);
        assert_eq!(map.program_of, vec![0, 2, 1]);
        assert!(map.variants.iter().all(|v| v.uri.is_none()));
        assert_eq!(map.variants[1].index, 1);
    }

    #[test]
    fn program_video_stream_finds_the_video_of_a_program() {
        let info = hls_info();
        assert_eq!(program_video_stream(&info, 2), Some(2));
        assert_eq!(program_video_stream(&info, 9), None);
    }

    fn audio(index: usize) -> StreamInfo {
        StreamInfo {
            kind: StreamKind::Audio,
            codec: "aac".into(),
            width: 0,
            height: 0,
            channels: 2,
            sample_rate: 48_000,
            ..video(index, 0)
        }
    }

    fn program(
        index: usize,
        bit_rate: u64,
        height: Option<u32>,
        streams: Vec<usize>,
    ) -> ProgramInfo {
        ProgramInfo {
            index,
            bit_rate,
            width: height.map(|h| h * 16 / 9),
            height,
            streams,
        }
    }

    #[test]
    fn an_audio_only_program_is_not_a_video_variant() {
        let info = ContainerInfo {
            streams: vec![audio(0), video(1, 360), audio(2), video(3, 180), audio(4)],
            programs: vec![
                program(0, 64_000, None, vec![0]),
                program(1, 1_500_000, Some(360), vec![1, 2]),
                program(2, 400_000, Some(180), vec![3, 4]),
            ],
            ..Default::default()
        };
        let map = variant_map(&info);
        assert_eq!(map.program_of, vec![1, 2]);
        assert!(map
            .program_of
            .iter()
            .all(|&p| program_video_stream(&info, p).is_some()));
        let abr = AbrController::new(&map.variants).expect("two video variants");
        let start = map.program_of[abr.current()];
        assert!(program_video_stream(&info, start).is_some());
    }

    #[test]
    fn a_shared_audio_rendition_stays_in_the_track_list() {
        let info = ContainerInfo {
            streams: vec![video(0, 360), video(1, 180), audio(2)],
            programs: vec![
                program(0, 1_500_000, Some(360), vec![0, 2]),
                program(1, 400_000, Some(180), vec![1, 2]),
            ],
            ..Default::default()
        };
        let media = MediaInfoHandle::new();
        tracks_from_info(&info, &media, &FakeAudioProvider);
        assert_eq!(media.snapshot().audio_tracks.len(), 1);
        assert_eq!(audio_track_indices(&info), vec![2]);
    }

    #[test]
    fn muxed_audio_of_each_variant_lists_only_the_cheapest_programs_track() {
        let info = ContainerInfo {
            streams: vec![video(0, 360), audio(1), video(2, 180), audio(3)],
            programs: vec![
                program(0, 1_500_000, Some(360), vec![0, 1]),
                program(1, 400_000, Some(180), vec![2, 3]),
            ],
            ..Default::default()
        };
        assert_eq!(audio_track_indices(&info), vec![3]);
    }

    #[test]
    fn the_audio_decoder_starts_on_the_cheapest_programs_audio() {
        let info = ContainerInfo {
            streams: vec![video(0, 360), audio(1), video(2, 180), audio(3)],
            programs: vec![
                program(0, 1_500_000, Some(360), vec![0, 1]),
                program(1, 400_000, Some(180), vec![2, 3]),
            ],
            ..Default::default()
        };
        assert_eq!(initial_audio_stream(&info).map(|s| s.index), Some(3));
    }

    #[test]
    fn the_default_audio_track_wins_inside_the_cheapest_program() {
        let mut dub = audio(4);
        dub.default = true;
        let info = ContainerInfo {
            streams: vec![video(0, 360), audio(1), video(2, 180), audio(3), dub],
            programs: vec![
                program(0, 1_500_000, Some(360), vec![0, 1]),
                program(1, 400_000, Some(180), vec![2, 3, 4]),
            ],
            ..Default::default()
        };
        assert_eq!(initial_audio_stream(&info).map(|s| s.index), Some(4));
    }

    struct BytesPayload(Vec<u8>);

    impl crate::media_backend::PacketPayload for BytesPayload {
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

    struct FakeDemuxer {
        live: bool,
        info: ContainerInfo,
        seek_works: bool,
        read_count: u64,
        first_key_at: u64,
        key_every: u64,
        active: Arc<std::sync::Mutex<Vec<usize>>>,
    }

    impl Demuxer for FakeDemuxer {
        fn can_seek(&self) -> bool {
            !self.live
        }
        fn info(&self) -> &ContainerInfo {
            &self.info
        }
        fn read(&mut self) -> Result<Option<Packet>, crate::media_backend::MediaError> {
            self.read_count += 1;
            let stream = self
                .active
                .lock()
                .map(|a| a.first().copied().unwrap_or(0))
                .unwrap_or(0);
            Ok(Some(Packet {
                stream,
                pts: Some(self.read_count as i64 * 40),
                dts: None,
                duration: 40,
                keyframe: self.read_count >= self.first_key_at
                    && (self.read_count - self.first_key_at).is_multiple_of(self.key_every),
                payload: Box::new(BytesPayload(vec![0u8; 64])),
            }))
        }
        fn seek(&mut self, _: Duration) -> Result<(), crate::media_backend::MediaError> {
            assert!(!self.live, "a live stream was asked to seek");
            if self.seek_works {
                Ok(())
            } else {
                Err(crate::media_backend::MediaError::Seek(
                    "not seekable".into(),
                ))
            }
        }
        fn set_active_streams(
            &mut self,
            streams: &[usize],
        ) -> Result<(), crate::media_backend::MediaError> {
            if let Ok(mut active) = self.active.lock() {
                *active = streams.to_vec();
            }
            Ok(())
        }
    }

    struct FakeDecoder {
        queued: Option<Duration>,
        height: u32,
    }

    impl VideoDecode for FakeDecoder {
        fn send(&mut self, packet: &Packet) -> Result<(), crate::media_backend::MediaError> {
            self.queued = Some(Duration::from_millis(packet.pts.unwrap_or(0) as u64));
            Ok(())
        }
        fn drain(&mut self) {}
        fn receive(
            &mut self,
        ) -> Result<Receive<crate::media_backend::DecodedVideo>, crate::media_backend::MediaError>
        {
            match self.queued.take() {
                Some(pts) => Ok(Receive::Item(crate::media_backend::DecodedVideo {
                    pts,
                    frame: crate::video::DecodedFrame::Cpu(crate::video::CpuFrame {
                        format: crate::video::PixelFormat::Yuv420p,
                        width: self.height * 16 / 9,
                        height: self.height,
                        planes: Vec::new(),
                    }),
                    side: Default::default(),
                })),
                None => Ok(Receive::NeedInput),
            }
        }
        fn flush(&mut self) {
            self.queued = None;
        }
    }

    struct FakeVideoProvider;

    impl crate::media_backend::VideoDecoderProvider for FakeVideoProvider {
        fn name(&self) -> &str {
            "fake"
        }
        fn supports(&self, _: &StreamInfo) -> Result<(), String> {
            Ok(())
        }
        fn supports_raw(&self, _: crate::media_backend::RawCodec) -> Result<(), String> {
            Err("raw not supported".into())
        }
        fn open_raw(
            &self,
            _: &crate::media_backend::RawVideoSpec,
        ) -> Result<crate::media_backend::RawVideoDecoder, crate::media_backend::MediaError>
        {
            Err(crate::media_backend::MediaError::Unsupported("raw".into()))
        }
        fn open(
            &self,
            stream: &StreamInfo,
            _: crate::media_backend::DecoderOptions,
        ) -> Result<Box<dyn VideoDecode>, crate::media_backend::MediaError> {
            Ok(Box::new(FakeDecoder {
                queued: None,
                height: stream.height,
            }))
        }
    }

    struct FakeAudioProvider;

    struct CodecAudioProvider(&'static [&'static str]);

    struct RejectsStreamsProvider(&'static [usize]);

    impl crate::media_backend::AudioDecoderProvider for RejectsStreamsProvider {
        fn name(&self) -> &str {
            "rejects-streams"
        }
        fn supports(&self, stream: &StreamInfo) -> Result<(), String> {
            if self.0.contains(&stream.index) {
                Err(format!("stream {} is not supported", stream.index))
            } else {
                Ok(())
            }
        }
        fn supports_codec(&self, _: &str) -> Result<(), String> {
            Ok(())
        }
        fn open(
            &self,
            _: &StreamInfo,
            _: AudioOutput,
        ) -> Result<Box<dyn crate::media_backend::AudioDecode>, crate::media_backend::MediaError>
        {
            Err(crate::media_backend::MediaError::Unsupported(
                "audio".into(),
            ))
        }
    }

    impl crate::media_backend::AudioDecoderProvider for CodecAudioProvider {
        fn name(&self) -> &str {
            "codecs"
        }
        fn supports(&self, stream: &StreamInfo) -> Result<(), String> {
            self.supports_codec(&stream.codec)
        }
        fn supports_codec(&self, codec: &str) -> Result<(), String> {
            if self.0.contains(&codec) {
                Ok(())
            } else {
                Err(format!("no decoder for {codec}"))
            }
        }
        fn open(
            &self,
            _: &StreamInfo,
            _: AudioOutput,
        ) -> Result<Box<dyn crate::media_backend::AudioDecode>, crate::media_backend::MediaError>
        {
            Err(crate::media_backend::MediaError::Unsupported(
                "audio".into(),
            ))
        }
    }

    fn audio_codec(index: usize, codec: &str) -> StreamInfo {
        StreamInfo {
            codec: codec.into(),
            ..audio(index)
        }
    }

    #[test]
    fn the_provider_skips_a_default_track_it_cannot_decode() {
        let mut dts = audio_codec(1, "dts");
        dts.default = true;
        let info = ContainerInfo {
            streams: vec![video(0, 360), dts, audio(2)],
            ..Default::default()
        };
        let provider = CodecAudioProvider(&["aac"]);
        assert_eq!(preferred_audio_stream(&info, &provider), Some(2));
        let media = MediaInfoHandle::new();
        tracks_from_info(&info, &media, &provider);
        let snap = media.snapshot();
        assert!(snap.audio_tracks[0].unavailable.is_some());
        assert!(snap.audio_tracks[1].unavailable.is_none());
        assert_eq!(snap.selected_audio, Some(1));
    }

    #[test]
    fn support_is_judged_per_stream_not_per_codec() {
        let mut first = audio_codec(1, "dts");
        first.default = true;
        let second = audio_codec(2, "dts");
        let info = ContainerInfo {
            streams: vec![video(0, 360), first, second],
            ..Default::default()
        };
        let provider = RejectsStreamsProvider(&[1]);
        assert_eq!(preferred_audio_stream(&info, &provider), Some(2));
        let media = MediaInfoHandle::new();
        tracks_from_info(&info, &media, &provider);
        let snap = media.snapshot();
        assert!(snap.audio_tracks[0].unavailable.is_some());
        assert!(snap.audio_tracks[1].unavailable.is_none());
        assert_eq!(snap.selected_audio, Some(1));
    }

    #[test]
    fn the_provider_keeps_the_default_track_when_it_can_decode_it() {
        let mut dub = audio(2);
        dub.default = true;
        let info = ContainerInfo {
            streams: vec![video(0, 360), audio(1), dub],
            ..Default::default()
        };
        let provider = CodecAudioProvider(&["aac"]);
        assert_eq!(preferred_audio_stream(&info, &provider), Some(2));
    }

    #[test]
    fn the_provider_choice_stays_inside_the_cheapest_program() {
        let info = ContainerInfo {
            streams: vec![
                video(0, 360),
                audio_codec(1, "opus"),
                video(2, 180),
                audio_codec(3, "ac3"),
                audio(4),
            ],
            programs: vec![
                program(0, 1_500_000, Some(360), vec![0, 1]),
                program(1, 400_000, Some(180), vec![2, 3, 4]),
            ],
            ..Default::default()
        };
        let provider = CodecAudioProvider(&["aac", "opus"]);
        assert_eq!(audio_track_indices(&info), vec![3, 4]);
        assert_eq!(preferred_audio_stream(&info, &provider), Some(4));
    }

    #[test]
    fn a_shared_rendition_the_provider_cannot_take_is_listed_unavailable() {
        let info = ContainerInfo {
            streams: vec![
                video(0, 360),
                video(1, 180),
                audio_codec(2, "eac3"),
                audio(3),
            ],
            programs: vec![
                program(0, 1_500_000, Some(360), vec![0, 2]),
                program(1, 400_000, Some(180), vec![1, 2, 3]),
            ],
            ..Default::default()
        };
        let provider = CodecAudioProvider(&["aac"]);
        assert_eq!(audio_track_indices(&info), vec![2, 3]);
        assert_eq!(preferred_audio_stream(&info, &provider), Some(3));
        let media = MediaInfoHandle::new();
        tracks_from_info(&info, &media, &provider);
        let snap = media.snapshot();
        assert_eq!(snap.audio_tracks.len(), 2);
        assert_eq!(snap.audio_tracks[0].id, "2");
        assert!(snap.audio_tracks[0].unavailable.is_some());
        assert_eq!(snap.selected_audio, Some(1));
    }

    #[test]
    fn a_lone_shared_rendition_the_provider_cannot_take_is_still_the_start_track() {
        let info = ContainerInfo {
            streams: vec![video(0, 360), video(1, 180), audio_codec(2, "eac3")],
            programs: vec![
                program(0, 1_500_000, Some(360), vec![0, 2]),
                program(1, 400_000, Some(180), vec![1, 2]),
            ],
            ..Default::default()
        };
        let provider = CodecAudioProvider(&["aac"]);
        assert_eq!(preferred_audio_stream(&info, &provider), Some(2));
        let media = MediaInfoHandle::new();
        tracks_from_info(&info, &media, &provider);
        let snap = media.snapshot();
        assert_eq!(snap.audio_tracks.len(), 1);
        assert!(snap.audio_tracks[0].unavailable.is_some());
    }

    impl crate::media_backend::AudioDecoderProvider for FakeAudioProvider {
        fn name(&self) -> &str {
            "fake"
        }
        fn supports(&self, _: &StreamInfo) -> Result<(), String> {
            Err("no audio".into())
        }
        fn supports_codec(&self, _: &str) -> Result<(), String> {
            Err("no audio".into())
        }
        fn open(
            &self,
            _: &StreamInfo,
            _: AudioOutput,
        ) -> Result<Box<dyn crate::media_backend::AudioDecode>, crate::media_backend::MediaError>
        {
            Err(crate::media_backend::MediaError::Unsupported(
                "audio".into(),
            ))
        }
    }

    struct FakeSubtitleProvider;

    impl crate::media_backend::SubtitleDecoderProvider for FakeSubtitleProvider {
        fn name(&self) -> &str {
            "fake"
        }
        fn supports(&self, _: &StreamInfo) -> Result<(), String> {
            Err("no subtitles".into())
        }
        fn open(
            &self,
            _: &StreamInfo,
        ) -> Result<Box<dyn crate::media_backend::SubtitleDecode>, crate::media_backend::MediaError>
        {
            Err(crate::media_backend::MediaError::Unsupported(
                "subtitle".into(),
            ))
        }
    }

    const LIVE_EDGE: &str = "fake://live-edge";

    fn wanted(target: usize) -> Wanted {
        Wanted {
            target,
            why: "the test asked".into(),
        }
    }

    fn source_files(dir: &std::path::Path) -> Vec<std::path::PathBuf> {
        std::fs::read_dir(dir)
            .unwrap()
            .flatten()
            .flat_map(|entry| {
                let path = entry.path();
                if path.is_dir() {
                    source_files(&path)
                } else {
                    vec![path]
                }
            })
            .collect()
    }

    fn functions_that_seek() -> std::collections::BTreeSet<String> {
        let src = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut found = std::collections::BTreeSet::new();
        for path in source_files(&src) {
            let Ok(text) = std::fs::read_to_string(&path) else {
                continue;
            };
            let code = text.split("\nmod tests {").next().unwrap_or("");
            let file = path.strip_prefix(&src).unwrap().with_extension("");
            let file = file.to_string_lossy().replace('\\', "/");
            let mut function = String::new();
            for line in code.lines() {
                if let Some((_, rest)) = line.split_once("fn ") {
                    function = rest.split(['(', '<']).next().unwrap_or("").to_string();
                }
                if line.contains(".seek(") {
                    found.insert(format!("{file}::{function}"));
                }
            }
        }
        found
    }

    fn live_audio() -> MediaAudioDecoder {
        let info = ContainerInfo {
            streams: vec![audio(0)],
            ..Default::default()
        };
        let mut providers = fake_providers(info, true);
        Arc::get_mut(&mut providers).unwrap().audio = Arc::new(SilentAudioProvider);
        let output = AudioOutput {
            sample_rate: 48_000,
            channels: 2,
        };
        MediaAudioDecoder::open(LIVE_EDGE, providers, output, true).expect("open audio")
    }

    struct SilentAudioProvider;

    impl AudioDecoderProvider for SilentAudioProvider {
        fn name(&self) -> &str {
            "silent"
        }
        fn supports(&self, _: &StreamInfo) -> Result<(), String> {
            Ok(())
        }
        fn supports_codec(&self, _: &str) -> Result<(), String> {
            Ok(())
        }
        fn open(&self, _: &StreamInfo, _: AudioOutput) -> Result<Box<dyn AudioDecode>, MediaError> {
            Ok(Box::new(SilentAudio(None)))
        }
    }

    struct SilentAudio(Option<Duration>);

    impl AudioDecode for SilentAudio {
        fn send(&mut self, packet: &Packet) -> Result<(), MediaError> {
            self.0 = packet.pts.map(|p| Duration::from_millis(p as u64));
            Ok(())
        }
        fn drain(&mut self) {}
        fn receive(&mut self) -> Result<Receive<AudioSamples>, MediaError> {
            Ok(self.0.take().map_or(Receive::NeedInput, |pts| {
                Receive::Item(AudioSamples {
                    data: vec![0.0; 2],
                    sample_rate: 48_000,
                    channels: 2,
                    pts,
                })
            }))
        }
        fn flush(&mut self) {
            self.0 = None;
        }
        fn set_output_rate(&mut self, _: u32) {}
        fn set_output_channels(&mut self, _: u16) {}
    }

    struct NullPassthrough;

    impl crate::audio_passthrough::PassthroughSink for NullPassthrough {
        fn open(
            &mut self,
            _: crate::audio_passthrough::Carrier,
        ) -> Result<(), crate::audio_passthrough::SinkError> {
            Ok(())
        }
        fn write(&mut self, _: &[u8]) -> Result<(), crate::audio_passthrough::SinkError> {
            Ok(())
        }
        fn close(&mut self) {}
    }

    fn live_passthrough_plays_on() {
        use crate::audio_passthrough::{
            AudioOutputCaps, BitstreamCodec, BitstreamReader, PassthroughPlayer,
        };
        let ac3 = || StreamInfo {
            codec: "ac3".into(),
            ..audio(0)
        };
        let info = ContainerInfo {
            streams: vec![ac3()],
            ..Default::default()
        };
        let mut providers = fake_providers(info, true);
        Arc::get_mut(&mut providers).unwrap().audio = Arc::new(SilentAudioProvider);
        let caps = AudioOutputCaps {
            pcm_layouts: Vec::new(),
            pcm_rates: Vec::new(),
            passthrough: vec![BitstreamCodec::Ac3],
            max_carrier_rate: 48_000,
            hbr: false,
        };
        let reader = BitstreamReader::open(LIVE_EDGE, &providers, true).expect("open");
        assert!(!reader.can_seek());
        let mut player = PassthroughPlayer::open(reader, &caps, NullPassthrough).expect("player");
        assert!(player.seek(Duration::from_secs(9)).is_err());
        player.select_track(0, &caps).expect("track change");
        let (mut reader, _) = player.into_parts();
        assert!(reader.read().unwrap().is_some());
    }

    fn live_plays_on(act: impl FnOnce(&mut MediaVideoDecoder)) {
        let mut decoder =
            MediaVideoDecoder::open(LIVE_EDGE, flaky_providers(None, None)).expect("open");
        assert!(decoder.media_info().unwrap().snapshot().live);
        let before = pull_pts(&mut decoder, 3);
        act(&mut decoder);
        let after = pull_pts(&mut decoder, 8);
        assert_eq!(after.len(), 8);
        assert!(after[0] > before[2], "{before:?} then {after:?}");
        assert!(after.windows(2).all(|w| w[1] > w[0]), "{after:?}");
    }

    const COVERED_BY_THE_PACKET_PLAYER_TESTS: [&str; 3] = [
        "packet_player::new",
        "packet_player::seek",
        "packet_player::switch_audio",
    ];
    const COVERED_BY_TESTS_IN_THEIR_OWN_FILE: [&str; 2] =
        ["decode_path::hand_over", "player::seek"];
    const FORWARDS_TO_A_SEEK_LISTED_HERE: [&str; 7] = [
        "player_builder::seek",
        "presented/player::restart",
        "decode_path::seek",
        "video::seek",
        "video_decoder::seek",
        "audio_decoder::seek",
        "audio_passthrough/thread::pump_loop",
    ];
    const REACHED_ONLY_THROUGH_THE_PLAYER_OR_LOGS_THE_REFUSAL: [&str; 2] = [
        "frame_queue::process_decode_command",
        "frame_queue::process_audio_command",
    ];
    const MOVES_A_CLOCK_NOT_A_STREAM: [&str; 1] = ["frame_scheduler::seek_at"];
    const SEEKS_THE_PLATFORMS_OWN_PLAYER: [&str; 1] = ["macos_video::select_subtitle_track"];
    const ASKED_FOR_BY_THE_CLI: [&str; 2] = ["probe::read_rate", "probe::check"];
    const REFUSES_ON_A_LIVE_STREAM_ITSELF: [&str; 3] = [
        "ffmpeg_media::seek",
        "ffmpeg_media/hls::seek",
        "probe::measure_software_decode",
    ];

    #[test]
    fn no_action_on_a_live_stream_seeks_it() {
        let sites = functions_that_seek();
        assert!(sites.contains("media_decoder::switch_by_seek"), "{sites:?}");
        for site in sites {
            let exempt = COVERED_BY_THE_PACKET_PLAYER_TESTS
                .iter()
                .chain(&ASKED_FOR_BY_THE_CLI)
                .chain(&COVERED_BY_TESTS_IN_THEIR_OWN_FILE)
                .chain(&FORWARDS_TO_A_SEEK_LISTED_HERE)
                .chain(&REACHED_ONLY_THROUGH_THE_PLAYER_OR_LOGS_THE_REFUSAL)
                .chain(&MOVES_A_CLOCK_NOT_A_STREAM)
                .chain(&SEEKS_THE_PLATFORMS_OWN_PLAYER)
                .chain(&REFUSES_ON_A_LIVE_STREAM_ITSELF)
                .any(|e| *e == site);
            if exempt {
                continue;
            }
            match site.as_str() {
                "media_decoder::seek_raw" | "read_ahead::run" => live_plays_on(|d| {
                    assert!(d.seek(Duration::from_secs(9)).is_err());
                    d.select_subtitle_track(None).unwrap();
                }),
                "media_decoder::hand_over_to_software" => {
                    live_plays_on(|d| d.hand_over_to_software("lost".into()).unwrap())
                }
                "media_decoder::switch_by_seek" | "media_decoder::start_join" => {
                    live_plays_on(|d| d.select_variant(Some(0)).unwrap())
                }
                "media_decoder::reopen_after" => {
                    let mut d = live_audio();
                    let heard: Vec<_> = (0..3)
                        .map(|_| d.decode_next().unwrap().unwrap().pts)
                        .collect();
                    d.reopen_after(MediaError::Decode("lost".into())).unwrap();
                    let next = d.decode_next().unwrap().unwrap().pts;
                    assert!(next > heard[2], "{heard:?} then {next:?}");
                }
                "audio_passthrough/bitstream::seek"
                | "audio_passthrough/bitstream::select_track" => live_passthrough_plays_on(),
                "media_decoder::seek" => {
                    let mut d = live_audio();
                    assert!(matches!(
                        d.seek(Duration::from_secs(9)),
                        Err(MediaError::Seek(_))
                    ));
                    assert!(d.decode_next().unwrap().is_some());
                }
                other => panic!("{other} seeks a stream: say here what it does on a live one"),
            }
        }
    }

    #[test]
    fn a_refused_live_switch_opens_no_decoder_and_is_not_tried_again_at_once() {
        let mut decoder =
            MediaVideoDecoder::open(LIVE_EDGE, fake_providers(two_variant_info(), true))
                .expect("open");
        let media = decoder.media_info().unwrap();
        let mut pts = pull_pts(&mut decoder, 2);
        let before: *const dyn VideoDecode = &*decoder.decoder;
        for _ in 0..5 {
            if let Some(a) = decoder.adaptive.as_mut() {
                a.decided(AbrDecision::Switch(0));
            }
            pts.extend(pull_pts(&mut decoder, 3));
            let started = Instant::now();
            while decoder.join.is_some() && started.elapsed() < Duration::from_secs(5) {
                pts.extend(pull_pts(&mut decoder, 1));
            }
        }
        let switches = media.variant_switches();
        assert_eq!((switches.switched, switches.refused), (0, 1));
        let refused = switches.recent[0].refused.clone().unwrap();
        assert!(refused.contains("cannot open one variant"), "{refused}");
        assert!(std::ptr::addr_eq(before, &*decoder.decoder));
        assert_eq!(decoder.active_variant(), Some(1));
        assert_eq!(decoder.abr_current(), Some(1));
        assert!(
            pts.windows(2)
                .all(|w| w[1] - w[0] == Duration::from_millis(40)),
            "pictures went missing: {pts:?}"
        );
    }

    struct FakeDemuxerProvider {
        info: ContainerInfo,
        seek_works: bool,
        first_key_at: u64,
        key_every: u64,
    }

    impl crate::media_backend::DemuxerProvider for FakeDemuxerProvider {
        fn name(&self) -> &str {
            "fake"
        }
        fn open(&self, url: &str) -> Result<Box<dyn Demuxer>, crate::media_backend::MediaError> {
            let first = program_video_stream(&self.info, 1).unwrap_or(0);
            Ok(Box::new(FakeDemuxer {
                live: url == LIVE_EDGE,
                info: self.info.clone(),
                seek_works: self.seek_works,
                read_count: 0,
                first_key_at: self.first_key_at,
                key_every: self.key_every,
                active: Arc::new(std::sync::Mutex::new(vec![first])),
            }))
        }
    }

    fn fake_providers(info: ContainerInfo, seek_works: bool) -> Arc<MediaProviders> {
        Arc::new(MediaProviders {
            demuxer: Arc::new(FakeDemuxerProvider {
                info,
                seek_works,
                first_key_at: 0,
                key_every: 1,
            }),
            hardware_video: Vec::new(),
            software_video: Arc::new(FakeVideoProvider),
            audio: Arc::new(FakeAudioProvider),
            subtitle: Arc::new(FakeSubtitleProvider),
            decoder_override: None,
            gpu: None,
        })
    }

    fn two_variant_info() -> ContainerInfo {
        ContainerInfo {
            streams: vec![video(0, 360), video(1, 180)],
            programs: vec![
                program(0, 1_500_000, Some(360), vec![0]),
                program(1, 400_000, Some(180), vec![1]),
            ],
            ..Default::default()
        }
    }

    fn pull_frames(decoder: &mut MediaVideoDecoder, n: usize) {
        for _ in 0..n {
            decoder.decode_next().expect("decode").expect("frame");
        }
    }

    struct FlakyHardwareDecoder {
        warmup_packets: u32,
        since_sync: u32,
        queued: Option<Duration>,
        frames_before_failure: Option<u32>,
        stall_after: Option<u32>,
        delivered: u32,
        sent: u32,
        synced: bool,
        height: u32,
    }

    impl VideoDecode for FlakyHardwareDecoder {
        fn send(&mut self, packet: &Packet) -> Result<(), crate::media_backend::MediaError> {
            self.sent += 1;
            if packet.keyframe {
                self.synced = true;
            }
            if self.synced {
                self.queued = Some(Duration::from_millis(packet.pts.unwrap_or(0) as u64));
                self.since_sync += 1;
            }
            Ok(())
        }
        fn drain(&mut self) {}
        fn receive(
            &mut self,
        ) -> Result<Receive<crate::media_backend::DecodedVideo>, crate::media_backend::MediaError>
        {
            if let Some(limit) = self.frames_before_failure {
                if self.delivered >= limit {
                    return Err(crate::media_backend::MediaError::Decode(
                        "device lost".into(),
                    ));
                }
            }
            if let Some(limit) = self.stall_after {
                if self.delivered >= limit {
                    self.queued = None;
                    return Ok(Receive::NeedInput);
                }
            }
            if self.since_sync <= self.warmup_packets {
                self.queued = None;
                return Ok(Receive::NeedInput);
            }
            match self.queued.take() {
                Some(pts) => {
                    self.delivered += 1;
                    Ok(Receive::Item(crate::media_backend::DecodedVideo {
                        pts,
                        frame: crate::video::DecodedFrame::Cpu(crate::video::CpuFrame {
                            format: crate::video::PixelFormat::Yuv420p,
                            width: self.height * 16 / 9,
                            height: self.height,
                            planes: Vec::new(),
                        }),
                        side: Default::default(),
                    }))
                }
                None => Ok(Receive::NeedInput),
            }
        }
        fn flush(&mut self) {
            self.queued = None;
        }
    }

    struct FlakyHardwareProvider {
        warmup_packets: u32,
        frames_before_failure: Option<u32>,
        stall_after: Option<u32>,
    }

    impl crate::media_backend::VideoDecoderProvider for FlakyHardwareProvider {
        fn name(&self) -> &str {
            "flaky-hw"
        }
        fn supports(&self, _: &StreamInfo) -> Result<(), String> {
            Ok(())
        }
        fn supports_raw(&self, _: crate::media_backend::RawCodec) -> Result<(), String> {
            Err("raw not supported".into())
        }
        fn open_raw(
            &self,
            _: &crate::media_backend::RawVideoSpec,
        ) -> Result<crate::media_backend::RawVideoDecoder, crate::media_backend::MediaError>
        {
            Err(crate::media_backend::MediaError::Unsupported("raw".into()))
        }
        fn open(
            &self,
            stream: &StreamInfo,
            _: crate::media_backend::DecoderOptions,
        ) -> Result<Box<dyn VideoDecode>, crate::media_backend::MediaError> {
            Ok(Box::new(FlakyHardwareDecoder {
                warmup_packets: self.warmup_packets,
                since_sync: 0,
                queued: None,
                frames_before_failure: self.frames_before_failure,
                stall_after: self.stall_after,
                delivered: 0,
                sent: 0,
                synced: false,
                height: stream.height,
            }))
        }
    }

    fn flaky_providers(
        frames_before_failure: Option<u32>,
        stall_after: Option<u32>,
    ) -> Arc<MediaProviders> {
        flaky_providers_joined_at(frames_before_failure, stall_after, 0)
    }

    fn flaky_providers_joined_at(
        frames_before_failure: Option<u32>,
        stall_after: Option<u32>,
        join_at: u64,
    ) -> Arc<MediaProviders> {
        Arc::new(MediaProviders {
            demuxer: Arc::new(FakeDemuxerProvider {
                info: two_variant_info(),
                seek_works: true,
                first_key_at: join_at,
                key_every: 1,
            }),
            hardware_video: vec![Arc::new(FlakyHardwareProvider {
                warmup_packets: 0,
                frames_before_failure,
                stall_after,
            })],
            software_video: Arc::new(FakeVideoProvider),
            audio: Arc::new(FakeAudioProvider),
            subtitle: Arc::new(FakeSubtitleProvider),
            decoder_override: None,
            gpu: None,
        })
    }

    fn pull_pts(decoder: &mut MediaVideoDecoder, n: usize) -> Vec<Duration> {
        (0..n)
            .map(|_| decoder.decode_next().expect("decode").expect("frame").pts)
            .collect()
    }

    #[test]
    fn a_hardware_decoder_that_fails_after_open_hands_over_to_software() {
        let mut decoder =
            MediaVideoDecoder::open("fake://vod", flaky_providers(Some(5), None)).expect("open");
        assert!(!decoder.decode_path().is_software());
        let pts = pull_pts(&mut decoder, 12);
        assert!(pts.windows(2).all(|w| w[1] > w[0]), "{pts:?}");
        let info = decoder.decode_path();
        assert!(info.is_software());
        assert!(matches!(
            info.reason,
            DecodePathReason::HardwareFailedDuringPlayback(ref why) if why.contains("device lost")
        ));
        assert_eq!(info.switched_at, Some(pts[4]));
        assert_eq!(decoder.hw_accel_type(), HwAccelType::None);
    }

    #[test]
    fn the_published_path_follows_a_handover_and_a_variant_switch() {
        let mut decoder =
            MediaVideoDecoder::open("fake://vod", flaky_providers(Some(5), None)).expect("open");
        let handle = decoder.decode_path_handle().expect("handle");
        assert!(!handle.get().is_software());
        pull_pts(&mut decoder, 12);
        let published = handle.get();
        assert!(published.is_software());
        assert!(matches!(
            published.reason,
            DecodePathReason::HardwareFailedDuringPlayback(_)
        ));
        assert_eq!(published, decoder.decode_path());
    }

    #[test]
    fn a_handover_before_the_first_frame_after_a_seek_keeps_the_seek_target() {
        let mut decoder =
            MediaVideoDecoder::open("fake://vod", flaky_providers(None, None)).expect("open");
        decoder.seek(Duration::from_secs(30)).expect("seek");
        assert_eq!(decoder.last_pts, None);
        decoder
            .hand_over_to_software("lost".into())
            .expect("handover");
        assert_eq!(decoder.discard_until, Some(Duration::from_secs(30)));
        assert_eq!(decoder.last_pts, None);
    }

    #[test]
    fn a_new_decoder_from_a_variant_switch_starts_with_a_clean_watchdog() {
        let mut decoder =
            MediaVideoDecoder::open("fake://vod", flaky_providers(None, None)).expect("open");
        pull_pts(&mut decoder, 2);
        decoder.hardware_silent_packets = HARDWARE_MAX_PACKETS_WITHOUT_OUTPUT - 1;
        decoder.hardware_errors = HARDWARE_MAX_CONSECUTIVE_ERRORS - 1;
        decoder.select_variant(Some(0)).expect("switch");
        assert_eq!(decoder.hardware_silent_packets, 0);
        assert_eq!(decoder.hardware_errors, 0);
    }

    #[test]
    fn the_caller_supplied_cancel_flag_is_the_one_the_decoder_exposes() {
        let cancel = Arc::new(AtomicBool::new(false));
        let decoder = MediaVideoDecoder::open_with_cancel(
            "fake://vod",
            flaky_providers(None, None),
            false,
            Arc::clone(&cancel),
        )
        .expect("open");
        assert!(Arc::ptr_eq(
            &decoder.cancel_handle().expect("flag"),
            &cancel
        ));
    }

    #[test]
    fn a_decoder_without_software_fallback_reports_hardware_failure_instead_of_switching() {
        let mut decoder = MediaVideoDecoder::open("fake://vod", flaky_providers(Some(5), None))
            .expect("open")
            .without_software_fallback();
        let mut failure = None;
        for _ in 0..12 {
            if let Err(e) = decoder.decode_next() {
                failure = Some(e);
                break;
            }
        }
        assert!(failure.is_some());
        assert!(!decoder.decode_path().is_software());
    }

    #[test]
    fn a_hardware_decoder_that_stops_producing_frames_hands_over_to_software() {
        let mut decoder =
            MediaVideoDecoder::open("fake://vod", flaky_providers(None, Some(3))).expect("open");
        let pts = pull_pts(&mut decoder, 10);
        assert!(pts.windows(2).all(|w| w[1] > w[0]), "{pts:?}");
        let info = decoder.decode_path();
        assert!(info.is_software());
        assert!(matches!(
            info.reason,
            DecodePathReason::HardwareFailedDuringPlayback(ref why) if why.contains("no frame")
        ));
    }

    #[test]
    fn a_live_join_in_the_middle_of_a_gop_stays_on_hardware_until_the_key_frame() {
        let join_at = 3 * HARDWARE_MAX_PACKETS_WITHOUT_OUTPUT as u64;
        let mut decoder = MediaVideoDecoder::open(
            "fake://live",
            flaky_providers_joined_at(None, None, join_at),
        )
        .expect("open");
        let pts = pull_pts(&mut decoder, 5);
        assert!(pts.windows(2).all(|w| w[1] > w[0]), "{pts:?}");
        assert!(!decoder.decode_path().is_software());
    }

    #[test]
    fn a_hardware_decoder_still_filling_its_pipeline_is_not_a_failure() {
        let providers = Arc::new(MediaProviders {
            demuxer: Arc::new(FakeDemuxerProvider {
                info: two_variant_info(),
                seek_works: true,
                first_key_at: 0,
                key_every: 100,
            }),
            hardware_video: vec![Arc::new(FlakyHardwareProvider {
                warmup_packets: 120,
                frames_before_failure: None,
                stall_after: None,
            })],
            software_video: Arc::new(FakeVideoProvider),
            audio: Arc::new(FakeAudioProvider),
            subtitle: Arc::new(FakeSubtitleProvider),
            decoder_override: None,
            gpu: None,
        });
        let mut decoder = MediaVideoDecoder::open("fake://live", providers).expect("open");
        let pts = pull_pts(&mut decoder, 5);
        assert!(pts.windows(2).all(|w| w[1] > w[0]), "{pts:?}");
        assert!(!decoder.decode_path().is_software());
    }

    #[test]
    fn a_long_key_frame_interval_widens_the_silence_tolerance() {
        let mut decoder =
            MediaVideoDecoder::open("fake://live", flaky_providers(None, None)).expect("open");
        decoder.key_interval_packets = 200;
        assert_eq!(decoder.silent_packet_limit(), 400);
        decoder.key_interval_packets = 5;
        assert_eq!(
            decoder.silent_packet_limit(),
            HARDWARE_MAX_PACKETS_WITHOUT_OUTPUT
        );
    }

    #[test]
    fn a_software_decoder_error_is_still_reported() {
        let mut decoder =
            MediaVideoDecoder::open("fake://vod", fake_providers(two_variant_info(), true))
                .expect("open");
        assert!(decoder.decode_next().is_ok());
        assert!(decoder.decode_path().is_software());
    }

    #[test]
    fn the_demuxer_reads_ahead_of_the_frames_the_caller_has_pulled() {
        let providers = fake_providers(two_variant_info(), true);
        let mut decoder = MediaVideoDecoder::open("fake://live", providers).expect("open");
        pull_frames(&mut decoder, 1);
        let started = Instant::now();
        while decoder.demuxer.bytes_read().unwrap_or(0) < 64 * 10
            && started.elapsed() < Duration::from_secs(5)
        {
            std::thread::sleep(Duration::from_millis(2));
        }
        assert!(decoder.demuxer.bytes_read().unwrap_or(0) >= 64 * 10);
    }

    struct SlowDecoder(FakeDecoder);

    impl VideoDecode for SlowDecoder {
        fn send(&mut self, packet: &Packet) -> Result<(), crate::media_backend::MediaError> {
            self.0.send(packet)
        }
        fn drain(&mut self) {}
        fn receive(
            &mut self,
        ) -> Result<Receive<crate::media_backend::DecodedVideo>, crate::media_backend::MediaError>
        {
            let got = self.0.receive()?;
            if matches!(got, Receive::Item(_)) {
                std::thread::sleep(Duration::from_micros(u64::from(self.0.height) * 20));
            }
            Ok(got)
        }
        fn flush(&mut self) {
            self.0.flush();
        }
    }

    struct SlowProvider;

    impl crate::media_backend::VideoDecoderProvider for SlowProvider {
        fn name(&self) -> &str {
            "slow"
        }
        fn supports(&self, _: &StreamInfo) -> Result<(), String> {
            Ok(())
        }
        fn supports_raw(&self, _: crate::media_backend::RawCodec) -> Result<(), String> {
            Err("raw not supported".into())
        }
        fn open_raw(
            &self,
            _: &crate::media_backend::RawVideoSpec,
        ) -> Result<crate::media_backend::RawVideoDecoder, crate::media_backend::MediaError>
        {
            Err(crate::media_backend::MediaError::Unsupported("raw".into()))
        }
        fn open(
            &self,
            stream: &StreamInfo,
            _: crate::media_backend::DecoderOptions,
        ) -> Result<Box<dyn VideoDecode>, crate::media_backend::MediaError> {
            Ok(Box::new(SlowDecoder(FakeDecoder {
                queued: None,
                height: stream.height,
            })))
        }
    }

    #[test]
    fn a_software_decoder_slower_than_the_frame_interval_moves_playback_to_a_smaller_variant() {
        let mut info = two_variant_info();
        info.streams
            .iter_mut()
            .for_each(|s| s.frame_rate = Some(200.0));
        let mut providers = fake_providers(info, true);
        if let Some(p) = Arc::get_mut(&mut providers) {
            p.software_video = Arc::new(SlowProvider);
        }
        let mut decoder = MediaVideoDecoder::open("fake://live", providers).expect("open");
        pull_frames(&mut decoder, 2);
        assert_eq!(decoder.active_variant(), Some(1));
        if let Some(a) = decoder.adaptive.as_mut() {
            a.abr.pin(0);
        }
        decoder
            .switch_variant(wanted(0))
            .expect("to the larger variant");
        assert_eq!(decoder.active_variant(), Some(0));
        pull_frames(&mut decoder, 6);
        assert_eq!(decoder.active_variant(), Some(1));
    }

    #[test]
    fn frames_discarded_after_a_seek_are_not_counted_as_one_slow_frame() {
        let mut info = two_variant_info();
        info.streams
            .iter_mut()
            .for_each(|s| s.frame_rate = Some(25.0));
        let mut providers = fake_providers(info, true);
        if let Some(p) = Arc::get_mut(&mut providers) {
            p.software_video = Arc::new(SlowProvider);
        }
        let mut decoder = MediaVideoDecoder::open("fake://vod", providers).expect("open");
        pull_frames(&mut decoder, 2);
        if let Some(a) = decoder.adaptive.as_mut() {
            a.abr.pin(0);
        }
        decoder
            .switch_variant(wanted(0))
            .expect("to the larger variant");
        pull_frames(&mut decoder, 1);
        decoder.discard_until = decoder.last_pts.map(|at| at + Duration::from_millis(1200));
        pull_frames(&mut decoder, 4);
        assert_eq!(decoder.active_variant(), Some(0));
    }

    #[test]
    fn a_refused_switch_does_not_show_played_frames_again() {
        let providers = fake_providers(two_variant_info(), false);
        let mut decoder = MediaVideoDecoder::open("fake://vod", providers).expect("open");
        pull_frames(&mut decoder, 3);
        assert!(decoder.switch_variant(wanted(0)).is_err());
        assert!(decoder.last_pts.is_some());
        assert_eq!(decoder.discard_until, decoder.last_pts);
    }

    #[test]
    fn a_refused_manual_switch_does_not_leave_the_stream_pinned() {
        let providers = fake_providers(two_variant_info(), false);
        let mut decoder = MediaVideoDecoder::open("fake://live", providers).expect("open");
        pull_frames(&mut decoder, 2);
        assert!(decoder.select_variant(Some(0)).is_err());
        let snap = decoder.media_info().expect("media").snapshot();
        assert_eq!(snap.selected_variant, None);
        assert_eq!(snap.active_variant, Some(1));
        assert!(decoder
            .adaptive
            .as_ref()
            .is_some_and(|a| a.pinned.is_none()));
    }

    #[test]
    fn pinning_the_active_variant_still_establishes_the_pin() {
        let providers = fake_providers(two_variant_info(), true);
        let mut decoder = MediaVideoDecoder::open("fake://vod", providers).expect("open");
        pull_frames(&mut decoder, 2);
        decoder.select_variant(Some(1)).expect("pin");
        let snap = decoder.media_info().expect("media").snapshot();
        assert_eq!(snap.selected_variant, Some(1));
        assert!(decoder
            .adaptive
            .as_ref()
            .is_some_and(|a| a.pinned == Some(1)));
    }

    #[test]
    fn the_abr_follows_the_active_variant_when_no_decoder_can_open_the_target() {
        let mut providers = fake_providers(two_variant_info(), true);
        if let Some(p) = Arc::get_mut(&mut providers) {
            p.software_video = Arc::new(OpensOnlyHeight(180));
        }
        let mut decoder = MediaVideoDecoder::open("fake://vod", providers).expect("open");
        pull_frames(&mut decoder, 2);
        assert_eq!(decoder.abr_current(), Some(1));
        if let Some(a) = decoder.adaptive.as_mut() {
            a.abr.pin(0);
        }
        assert_eq!(decoder.abr_current(), Some(0));
        assert!(decoder.switch_variant(wanted(0)).is_err());
        assert_eq!(decoder.active_variant(), Some(1));
        assert_eq!(decoder.abr_current(), Some(1));
    }

    struct OpensOnlyHeight(u32);

    impl crate::media_backend::VideoDecoderProvider for OpensOnlyHeight {
        fn name(&self) -> &str {
            "one-height"
        }
        fn supports(&self, _: &StreamInfo) -> Result<(), String> {
            Ok(())
        }
        fn supports_raw(&self, _: crate::media_backend::RawCodec) -> Result<(), String> {
            Err("raw not supported".into())
        }
        fn open_raw(
            &self,
            _: &crate::media_backend::RawVideoSpec,
        ) -> Result<crate::media_backend::RawVideoDecoder, crate::media_backend::MediaError>
        {
            Err(crate::media_backend::MediaError::Unsupported("raw".into()))
        }
        fn open(
            &self,
            stream: &StreamInfo,
            _: crate::media_backend::DecoderOptions,
        ) -> Result<Box<dyn VideoDecode>, crate::media_backend::MediaError> {
            if stream.height != self.0 {
                return Err(crate::media_backend::MediaError::Unsupported(
                    "height".into(),
                ));
            }
            Ok(Box::new(FakeDecoder {
                queued: None,
                height: stream.height,
            }))
        }
    }

    #[test]
    fn a_variant_switch_whose_seek_is_refused_keeps_the_current_variant() {
        let providers = fake_providers(two_variant_info(), false);
        let mut decoder = MediaVideoDecoder::open("fake://live", providers).expect("open");
        assert_eq!(decoder.active_variant(), Some(1));
        pull_frames(&mut decoder, 3);
        let before = decoder.metadata().height;
        let switched = decoder.select_variant(Some(0));
        assert!(switched.is_err());
        assert_eq!(decoder.active_variant(), Some(1));
        assert_eq!(decoder.metadata().height, before);
        decoder.decode_next().expect("decode").expect("frame");
        assert_eq!(
            decoder
                .media_info()
                .expect("media")
                .snapshot()
                .active_variant,
            Some(1)
        );
    }

    #[test]
    fn a_variant_switch_with_a_working_seek_moves_to_the_new_variant() {
        let providers = fake_providers(two_variant_info(), true);
        let mut decoder = MediaVideoDecoder::open("fake://vod", providers).expect("open");
        pull_frames(&mut decoder, 3);
        decoder.select_variant(Some(0)).expect("switch");
        assert_eq!(decoder.active_variant(), Some(0));
        assert_eq!(decoder.metadata().height, 360);
    }

    #[test]
    fn a_variant_switch_drops_the_old_stream_metadata_only_when_it_succeeds() {
        let mastering = Some(crate::colour::MasteringDisplay::default());
        let mut decoder =
            MediaVideoDecoder::open("fake://live", fake_providers(two_variant_info(), false))
                .expect("open");
        pull_frames(&mut decoder, 2);
        decoder.last_side.mastering = mastering;
        assert!(decoder.switch_variant(wanted(0)).is_err());
        assert_eq!(decoder.last_side.mastering, mastering);

        let mut decoder =
            MediaVideoDecoder::open("fake://vod", fake_providers(two_variant_info(), true))
                .expect("open");
        pull_frames(&mut decoder, 3);
        decoder.last_side.mastering = mastering;
        decoder.select_variant(Some(0)).expect("switch");
        assert_eq!(decoder.last_side.mastering, None);
    }

    #[test]
    fn a_refused_automatic_switch_does_not_stop_playback() {
        let providers = fake_providers(two_variant_info(), false);
        let mut decoder = MediaVideoDecoder::open("fake://live", providers).expect("open");
        pull_frames(&mut decoder, 2);
        let target = decoder.adaptive.as_ref().map(|a| a.map.variants.len() - 1);
        assert_eq!(target, Some(1));
        if let Some(a) = decoder.adaptive.as_mut() {
            a.abr.pin(0);
        }
        let result = decoder.switch_variant(wanted(0));
        assert!(result.is_err());
        pull_frames(&mut decoder, 5);
        assert_eq!(decoder.active_variant(), Some(1));
    }

    #[test]
    fn the_abr_is_told_to_go_back_when_a_switch_fails() {
        let providers = fake_providers(two_variant_info(), false);
        let mut decoder = MediaVideoDecoder::open("fake://live", providers).expect("open");
        pull_frames(&mut decoder, 2);
        let _ = decoder.select_variant(Some(0));
        assert_eq!(decoder.abr_current(), Some(1));
    }

    #[test]
    fn a_file_without_programs_lists_every_audio_stream() {
        let info = ContainerInfo {
            streams: vec![video(0, 360), audio(1), audio(2)],
            ..Default::default()
        };
        assert_eq!(audio_track_indices(&info), vec![1, 2]);
    }

    #[test]
    fn markup_is_stripped_once_so_an_escaped_heart_survives() {
        let raw = "I &lt;3 you <i>so</i> much";
        let once = strip_markup(raw);
        assert_eq!(once, "I <3 you so much");
        let twice = strip_markup(&once);
        assert_ne!(
            twice, once,
            "a second pass eats the text, so the pipeline must strip once"
        );
    }

    #[test]
    fn programs_without_a_bitrate_are_not_variants() {
        let mut info = hls_info();
        for p in &mut info.programs {
            p.bit_rate = 0;
        }
        assert!(variant_map(&info).variants.is_empty());
    }

    struct Costed<P> {
        inner: P,
        caps: DecoderCaps,
    }

    impl<P: VideoDecoderProvider> VideoDecoderProvider for Costed<P> {
        fn name(&self) -> &str {
            self.inner.name()
        }
        fn decoder_caps(&self, _: &StreamInfo) -> Option<DecoderCaps> {
            Some(self.caps.clone())
        }
        fn supports(&self, stream: &StreamInfo) -> Result<(), String> {
            self.inner.supports(stream)
        }
        fn supports_raw(&self, codec: crate::media_backend::RawCodec) -> Result<(), String> {
            self.inner.supports_raw(codec)
        }
        fn open_raw(
            &self,
            spec: &crate::media_backend::RawVideoSpec,
        ) -> Result<crate::media_backend::RawVideoDecoder, crate::media_backend::MediaError>
        {
            self.inner.open_raw(spec)
        }
        fn open(
            &self,
            stream: &StreamInfo,
            options: crate::media_backend::DecoderOptions,
        ) -> Result<Box<dyn VideoDecode>, crate::media_backend::MediaError> {
            self.inner.open(stream, options)
        }
    }

    #[derive(Debug, Clone, Copy)]
    struct RouteRates {
        detile: Option<f64>,
        upload: Option<f64>,
        software_decode: Option<f64>,
        import: bool,
        hardware: bool,
        request: Option<crate::playback_plan::DecoderOverride>,
    }

    const FAKE_HARDWARE: &str = "fake hardware";
    const FAKE_SOFTWARE: &str = "fake software";

    fn costed_caps(name: &str, hardware: bool, stream: &StreamInfo) -> DecoderCaps {
        DecoderCaps {
            name: name.into(),
            hardware,
            codec: stream.codec.clone(),
            max_width: crate::capabilities::UNBOUNDED,
            max_height: crate::capabilities::UNBOUNDED,
            bit_depths: vec![8],
            native: if hardware {
                vec![
                    crate::playback_plan::DMABUF.into(),
                    crate::playback_plan::SAND_DETILE.into(),
                ]
            } else {
                Vec::new()
            },
            pci_bus_id: None,
            decode_ms_per_frame: None,
            decode_spread_ms: None,
            decode_source: None,
            cpu_share: Some(if hardware { 0.0 } else { 1.0 }),
        }
    }

    fn played_stream() -> StreamInfo {
        MediaVideoDecoder::open("fake://vod", fake_providers(two_variant_info(), true))
            .expect("open")
            .video
            .clone()
    }

    fn costed_inputs(rates: RouteRates) -> crate::playback_plan::PlaybackInputs {
        use crate::playback_plan::*;
        let stream = played_stream();
        let spread = Some(0.0);
        let mut software = costed_caps(FAKE_SOFTWARE, false, &stream);
        software.decode_ms_per_frame = rates.software_decode;
        software.decode_spread_ms = spread;
        let mut video_decoders = Vec::new();
        if rates.hardware {
            video_decoders.push(costed_caps(FAKE_HARDWARE, true, &stream));
        }
        video_decoders.push(software);
        PlaybackInputs {
            video: Some(VideoSource {
                codec: stream.codec.clone(),
                width: stream.width,
                height: stream.height,
                frame_rate: 25.0,
                field_order: FieldOrder::Progressive,
                colour: crate::colour::ColourInfo {
                    bit_depth: 8,
                    ..Default::default()
                },
            }),
            audio: None,
            video_decoders,
            audio_decoders: vec![],
            gpu: GpuCaps {
                name: "fake gpu".into(),
                max_texture_dimension: crate::capabilities::UNBOUNDED,
                sand_detile: true,
                dmabuf_import: if rates.import {
                    Ok(())
                } else {
                    Err("scripted refusal".into())
                },
                detile_ms_per_megapixel: rates.detile,
                detile_spread_ms_per_megapixel: spread,
                upload_8bit_ms_per_megapixel: rates.upload,
                upload_8bit_spread_ms_per_megapixel: spread,
                upload_10bit_ms_per_megapixel: rates.upload,
                upload_10bit_spread_ms_per_megapixel: spread,
                ..GpuCaps::unread()
            },
            display: DisplayModes {
                caps: crate::colour::DisplayCaps::sdr(),
                surface: Some(Default::default()),
                refresh_mhz: vec![],
                link_bit_depths: vec![8],
            },
            sink: SinkRange {
                name: "fake sink".into(),
                caps: crate::audio_policy::SinkCaps::pcm(2),
                rates: None,
                buffer_frames: None,
            },
            sink_unread: None,
            preference: Default::default(),
            preferred_language: None,
            buffer_history: Default::default(),
            decoders_not_offered: vec![],
            deinterlacer: Default::default(),
            passthrough_routes: vec![],
            player_output: None,
            decoder_override: rates.request,
        }
    }

    fn costed_providers(inputs: &crate::playback_plan::PlaybackInputs) -> Arc<MediaProviders> {
        let caps_named = |name: &str| {
            inputs
                .video_decoders
                .iter()
                .find(|d| d.name == name)
                .cloned()
        };
        let hardware_video: Vec<Arc<dyn VideoDecoderProvider>> = caps_named(FAKE_HARDWARE)
            .map(|caps| {
                Arc::new(Costed {
                    inner: FlakyHardwareProvider {
                        warmup_packets: 0,
                        frames_before_failure: None,
                        stall_after: None,
                    },
                    caps,
                }) as Arc<dyn VideoDecoderProvider>
            })
            .into_iter()
            .collect();
        Arc::new(MediaProviders {
            demuxer: Arc::new(FakeDemuxerProvider {
                info: two_variant_info(),
                seek_works: true,
                first_key_at: 0,
                key_every: 1,
            }),
            hardware_video,
            software_video: Arc::new(Costed {
                inner: FakeVideoProvider,
                caps: caps_named(FAKE_SOFTWARE).expect("software caps"),
            }),
            audio: Arc::new(FakeAudioProvider),
            subtitle: Arc::new(FakeSubtitleProvider),
            decoder_override: inputs.decoder_override,
            gpu: Some(inputs.gpu.clone()),
        })
    }

    fn opened_decoder(rates: RouteRates) -> Option<String> {
        let providers = costed_providers(&costed_inputs(rates));
        let mut decoder = MediaVideoDecoder::open("fake://vod", providers).expect("open");
        pull_pts(&mut decoder, 2);
        decoder.decode_path().decoder
    }

    const BOTH_MEASURED: RouteRates = RouteRates {
        detile: Some(100.0),
        upload: Some(1.0),
        software_decode: Some(2.0),
        import: true,
        hardware: true,
        request: None,
    };

    #[test]
    fn a_plan_that_ranks_software_first_opens_the_software_decoder() {
        assert_eq!(
            opened_decoder(BOTH_MEASURED).as_deref(),
            Some(FAKE_SOFTWARE)
        );
        let providers = costed_providers(&costed_inputs(BOTH_MEASURED));
        let decoder = MediaVideoDecoder::open("fake://vod", providers).expect("open");
        let DecodePathReason::CapabilityQuery(why) = decoder.decode_path().reason else {
            panic!("{:?}", decoder.decode_path());
        };
        assert!(why.contains("ms per frame"), "{why}");
    }

    #[test]
    fn a_plan_that_ranks_hardware_first_opens_the_hardware_decoder() {
        let rates = RouteRates {
            detile: Some(1.0),
            software_decode: Some(60.0),
            ..BOTH_MEASURED
        };
        assert_eq!(opened_decoder(rates).as_deref(), Some(FAKE_HARDWARE));
    }

    #[test]
    fn a_software_route_with_no_measured_decode_rate_opens_hardware_first() {
        let rates = RouteRates {
            software_decode: None,
            ..BOTH_MEASURED
        };
        assert_eq!(opened_decoder(rates).as_deref(), Some(FAKE_HARDWARE));
    }

    #[test]
    fn a_decode_rate_measured_for_a_source_ranks_the_next_open_of_that_source_only() {
        let unmeasured = RouteRates {
            software_decode: None,
            ..BOTH_MEASURED
        };
        let open = |url: &str| {
            let providers = costed_providers(&costed_inputs(unmeasured));
            let decoder = MediaVideoDecoder::open(url, providers).expect("open");
            decoder.decode_path().decoder
        };
        let measured = "fake://measured-source";
        assert_eq!(open(measured).as_deref(), Some(FAKE_HARDWARE));
        let rate = crate::capabilities::SoftwareDecodeRate {
            ms_per_frame: 2.0,
            spread_ms: 0.0,
            source: "measured in a test".into(),
        };
        let playing = played_stream();
        let other = video(playing.index + 1, playing.height * 2);
        crate::capabilities::remember_decode_rate(measured, &other, rate.clone());
        assert_eq!(open(measured).as_deref(), Some(FAKE_HARDWARE));
        crate::capabilities::remember_decode_rate(measured, &playing, rate);
        assert_eq!(open(measured).as_deref(), Some(FAKE_SOFTWARE));
        assert_eq!(
            open("fake://another-source").as_deref(),
            Some(FAKE_HARDWARE)
        );
    }

    #[test]
    fn the_opened_decoder_is_the_planned_decoder_in_every_cell_the_plan_opens() {
        use crate::playback_plan::DecoderOverride;
        let rate_cells = [None, Some(1.0), Some(100.0)];
        let requests = [
            None,
            Some(DecoderOverride::Software),
            Some(DecoderOverride::Hardware),
            Some(DecoderOverride::HardwareDisabled),
        ];
        let (mut cells, mut opened) = (0usize, 0usize);
        for detile in rate_cells {
            for upload in rate_cells {
                for software_decode in rate_cells {
                    for import in [true, false] {
                        for hardware in [true, false] {
                            for request in requests {
                                cells += 1;
                                let rates = RouteRates {
                                    detile,
                                    upload,
                                    software_decode,
                                    import,
                                    hardware,
                                    request,
                                };
                                let planned =
                                    crate::playback_plan::plan(&costed_inputs(rates), &[]);
                                let Some(Ok(video)) = planned.video else {
                                    assert!(
                                        !hardware && request == Some(DecoderOverride::Hardware),
                                        "{rates:?} has no planned decoder"
                                    );
                                    continue;
                                };
                                opened += 1;
                                assert_eq!(
                                    opened_decoder(rates),
                                    Some(video.decoder.name),
                                    "{rates:?}"
                                );
                            }
                        }
                    }
                }
            }
        }
        assert_eq!(cells, rate_cells.len().pow(3) * 2 * 2 * requests.len());
        assert!(opened > cells / 2, "{opened} of {cells}");
    }
}
