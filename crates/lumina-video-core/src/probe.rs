use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use crate::audio_outlook::{AudioAbility, FrameSink};
use crate::audio_policy::{AudioCodec, SinkCaps, TrackDesc};
use crate::capabilities::{open_gpu, software_decoders, GpuSelection, UNBOUNDED};
use crate::colour::{DisplayCaps, DisplayKind};
use crate::display_probe::{connected_displays, display_caps, ConnectedDisplay, SurfaceHdr};
use crate::media_backend::{default_providers, StreamKind};
use crate::media_info::redact_credentials;
use crate::playback_plan::{
    plan as negotiate, AudioSource, DecoderCaps, DisplayModes, PlaybackInputs, PlaybackPlan,
    SinkRange, VideoSource,
};
use crate::report::route_json;
pub use crate::report::{
    options_json, AudioSwitch, CheckOptions, ProbeOptions, RefreshPolicy, Report, SubtitleChoice,
};

fn dec_json(d: &DecoderCaps) -> Value {
    let size = |v: u32| {
        if v == UNBOUNDED {
            Value::Null
        } else {
            json!(v)
        }
    };
    json!({
        "name": d.name,
        "hardware": d.hardware,
        "codec": d.codec,
        "bit_depths": d.bit_depths,
        "max_width": size(d.max_width),
        "max_height": size(d.max_height),
        "native": d.native,
    })
}

fn gpu_json(a: &wgpu::Adapter, selection: &GpuSelection) -> Value {
    let info = a.get_info();
    let features = a.features();
    let usable = features - selection.masked;
    let limits = a.limits();
    let formats = [
        wgpu::TextureFormat::R8Unorm,
        wgpu::TextureFormat::Rg8Unorm,
        wgpu::TextureFormat::Rgba8Unorm,
        wgpu::TextureFormat::Bgra8Unorm,
        wgpu::TextureFormat::Rgb10a2Unorm,
        wgpu::TextureFormat::Rgba16Float,
        wgpu::TextureFormat::R16Unorm,
        wgpu::TextureFormat::Rg16Unorm,
        wgpu::TextureFormat::R16Float,
        wgpu::TextureFormat::Rg16Float,
    ];
    let format_rows: Vec<Value> = formats
        .iter()
        .map(|f| {
            let caps = a.get_texture_format_features(*f);
            json!({
                "format": format!("{f:?}"),
                "usages": format!("{:?}", caps.allowed_usages),
            })
        })
        .collect();
    json!({
        "name": info.name,
        "backend": format!("{:?}", info.backend),
        "type": format!("{:?}", info.device_type),
        "driver": info.driver,
        "pci_bus": info.device_pci_bus_id,
        "texture_format_16bit_norm": usable.contains(wgpu::Features::TEXTURE_FORMAT_16BIT_NORM),
        "masked": format!("{:?}", selection.masked),
        "rgb10a2_render_target": a
            .get_texture_format_features(wgpu::TextureFormat::Rgb10a2Unorm)
            .allowed_usages
            .contains(wgpu::TextureUsages::RENDER_ATTACHMENT),
        "max_texture_dimension_2d": limits.max_texture_dimension_2d,
        "features": format!("{features:?}").split(" | ").collect::<Vec<_>>(),
        "formats": format_rows,
    })
}

fn compositor_outputs_json(unread: &mut Vec<String>) -> Value {
    #[cfg(target_os = "linux")]
    let read = crate::compositor_output::read_outputs();
    #[cfg(not(target_os = "linux"))]
    let read: Result<Vec<crate::display_probe::OutputNow>, String> =
        Err("not read on this platform".into());
    match read {
        Ok(outputs) => outputs
            .iter()
            .map(|o| {
                json!({
                    "name": o.name,
                    "mode": match o.mode {
                        crate::display_probe::OutputMode::Sdr => "sdr",
                        crate::display_probe::OutputMode::Pq => "pq",
                        crate::display_probe::OutputMode::Hlg => "hlg",
                    },
                    "transfer": o.transfer,
                    "max_nits": o.max_nits,
                    "reference_nits": o.reference_nits,
                })
            })
            .collect(),
        Err(why) => {
            unread.push(format!("compositor outputs: {why}"));
            Value::Null
        }
    }
}

fn colour_pipelines_json(unread: &mut Vec<String>) -> Value {
    match crate::colour_pipeline::output_pipelines(Path::new("/dev/dri")) {
        Ok(outputs) => outputs
            .iter()
            .map(|o| {
                let white = DisplayCaps::sdr().sdr_white_nits;
                json!({
                    "connector": o.connector,
                    "alters_signal": o.pipeline.alters_signal(),
                    "pq_reference_white_shown_as_nits": o
                        .pipeline
                        .pq_light([white; 3])
                        .map(|n| (f64::from(n) * 10.0).round() / 10.0),
                })
            })
            .collect(),
        Err(e) => {
            unread.push(format!("output colour pipelines: {e}"));
            Value::Null
        }
    }
}

fn display_json(d: &ConnectedDisplay) -> Value {
    json!({
        "connector": d.connector,
        "edid_bytes": d.edid_bytes,
        "hdr": d.hdr.map(|h| json!({
            "sdr": h.eotf_sdr,
            "pq": h.eotf_pq,
            "hlg": h.eotf_hlg,
            "hdr_gamma": h.eotf_hdr_gamma,
            "static_metadata_type1": h.type1_metadata,
            "bt2020_rgb": h.bt2020_rgb,
            "ycbcr422": h.ycbcr422,
            "ycbcr420": h.ycbcr420,
            "max_nits": h.max_nits,
            "max_frame_average_nits": h.max_frame_average_nits,
            "min_nits": h.min_nits,
        })),
        "refresh_mhz": d.refresh_mhz,
    })
}

#[cfg(feature = "hwmedia")]
fn platform_audio() -> Vec<crate::audio_passthrough::PlatformAudio> {
    let (caps, _) = crate::capabilities::hwmedia_backend_report();
    caps.entries
        .iter()
        .filter(|e| {
            e.direction == hwmedia::Direction::Decode
                && e.media == hwmedia::Media::Audio
                && e.output.present.is_some()
        })
        .cloned()
        .collect()
}

#[cfg(not(feature = "hwmedia"))]
fn platform_audio() -> Vec<crate::audio_passthrough::PlatformAudio> {
    Vec::new()
}

pub fn passthrough_table(report: &Report) -> String {
    let mut out = String::new();
    let text = |v: &Value| v.as_str().unwrap_or_default().to_string();
    for route in report.json["passthrough"].as_array().into_iter().flatten() {
        out.push_str(&format!(
            "{} [{}], read from {}, PCM up to {} channels\n",
            text(&route["name"]),
            text(&route["route"]),
            text(&route["read_from"]),
            route["pcm_channels"]
        ));
        for f in route["formats"].as_array().into_iter().flatten() {
            let detail = match (f["reason"].as_str(), f["max_channels"].as_u64()) {
                (Some(why), _) => why.to_string(),
                (None, Some(ch)) => format!("up to {ch} channels at {} Hz", f["rates_hz"]),
                (None, None) => String::new(),
            };
            out.push_str(&format!(
                "  {:<34} {:<8} {detail}\n",
                text(&f["format"]),
                text(&f["supported"])
            ));
        }
    }
    for line in report.json["unread"].as_array().into_iter().flatten() {
        out.push_str(&format!("unread: {}\n", text(line)));
    }
    out
}

pub fn passthrough_report(drm_dir: &Path, asound: &Path) -> Report {
    let mut unread = Vec::new();
    let routes = passthrough_routes(&connected_displays(drm_dir), drm_dir, asound, &mut unread);
    Report {
        json: json!({ "passthrough": routes, "unread": unread }),
    }
}

fn passthrough_routes(
    displays: &[ConnectedDisplay],
    drm: &Path,
    asound: &Path,
    unread: &mut Vec<String>,
) -> Vec<Value> {
    detected_routes(displays, drm, asound, unread)
        .iter()
        .map(route_json)
        .collect()
}

pub fn detected_routes(
    displays: &[ConnectedDisplay],
    drm: &Path,
    asound: &Path,
    unread: &mut Vec<String>,
) -> Vec<crate::audio_passthrough::PassthroughRoute> {
    use crate::audio_passthrough::{
        hdmi_route, platform_route, sink_route, OutputKind, SinkReading,
    };
    let mut routes = Vec::new();
    for d in displays {
        match &d.audio {
            Some(eld) => routes.push(hdmi_route(&d.connector, "the connector EDID", eld)),
            None => unread.push(format!(
                "passthrough: {} has no audio block in its EDID",
                d.connector
            )),
        }
    }
    let hdmi_from_displays = !routes.is_empty();
    for reading in sink_readings(drm, asound) {
        match reading {
            SinkReading::Read(sink) => {
                if sink.kind == OutputKind::Hdmi && hdmi_from_displays {
                    continue;
                }
                routes.extend(sink_route(&sink));
            }
            SinkReading::Unread(_) => {}
        }
    }
    let platform = platform_audio();
    if !platform.is_empty() {
        routes.push(platform_route("platform", &platform));
    }
    if routes.is_empty() {
        unread.push(
            "passthrough: no HDMI sink, S/PDIF output or platform audio pipeline was found".into(),
        );
    }
    routes
}

fn sink_readings(drm: &Path, asound: &Path) -> Vec<crate::audio_passthrough::SinkReading> {
    hwmedia::sink::read_asound(&hwmedia::sink::LinuxPaths { asound, drm })
}

fn sink_rows(drm: &Path, asound: &Path) -> Vec<Value> {
    sink_readings(drm, asound)
        .iter()
        .filter_map(|reading| serde_json::from_str(&hwmedia::sink::json(reading)).ok())
        .collect()
}

#[cfg(device_audio_backend)]
fn sinks_json(unread: &mut Vec<String>) -> Vec<Value> {
    use cpal::traits::{DeviceTrait, HostTrait};
    let host = crate::audio_output::system_host();
    let Ok(devices) = host.output_devices() else {
        unread.push("audio sinks: the cpal host lists no output devices".into());
        return Vec::new();
    };
    let listed = crate::audio_output::output_devices();
    let sinks: Vec<Value> = devices
        .filter(|d| {
            d.id()
                .is_ok_and(|i| listed.iter().any(|l| l.id == i.to_string()))
        })
        .map(|d| {
            let name = crate::audio_output::device_name_of(&d);
            match crate::capabilities::sink_range(&d) {
                Ok(r) => json!({
                    "name": name,
                    "channels_max": r.caps.max_channels,
                    "rate_min": r.rates.map(|x| x.0),
                    "rate_max": r.rates.map(|x| x.1),
                    "buffer_min_frames": r.buffer_frames.map(|x| x.0),
                    "buffer_max_frames": r.buffer_frames.map(|x| x.1),
                }),
                Err(why) => {
                    unread.push(format!("audio sink {name}: {why}"));
                    json!({ "name": name, "unread": why })
                }
            }
        })
        .collect();
    if sinks.is_empty() {
        unread.push("audio sinks: the cpal host listed no output".into());
    }
    sinks
}

#[cfg(device_audio_backend)]
fn audio_host_name() -> String {
    crate::audio_output::system_host().id().name().to_string()
}

#[cfg(not(device_audio_backend))]
fn audio_host_name() -> String {
    "none".to_string()
}

#[cfg(not(device_audio_backend))]
fn sinks_json(unread: &mut Vec<String>) -> Vec<Value> {
    unread.push("audio sinks: built without device audio".into());
    Vec::new()
}

fn software_json() -> Vec<Value> {
    software_decoders().iter().map(dec_json).collect()
}

#[cfg(feature = "hwmedia")]
fn hardware_json() -> Vec<Value> {
    let (caps, absent) = crate::capabilities::hwmedia_backend_report();
    let offered = crate::capabilities::hardware_decoders(&caps)
        .iter()
        .map(dec_json)
        .collect::<Vec<_>>();
    let refused = crate::capabilities::decoders_not_offered(&caps, &absent)
        .into_iter()
        .map(|r| json!({ "name": r.option, "not_offered": r.reason }));
    offered.into_iter().chain(refused).collect()
}

#[cfg(not(feature = "hwmedia"))]
fn hardware_json() -> Vec<Value> {
    Vec::new()
}

#[cfg(all(feature = "hwmedia", target_os = "linux"))]
pub fn dmabuf_probe(options: &ProbeOptions) -> Result<Report, String> {
    use hwmedia::wgpu_import::dma_heap::{heap_names, probe_heap};
    let instance = wgpu::Instance::default();
    let (adapter, device, _queue) =
        open_gpu(&instance, None, &options.selection).map_err(|e| format!("gpu: {e}"))?;
    let info = adapter.get_info();
    let heaps: Vec<Value> = heap_names()
        .iter()
        .map(|heap| {
            let probe = probe_heap(&device, heap);
            json!({
                "heap": heap,
                "ok": probe.ok,
                "refusal": probe.refusal,
                "detail": probe.detail,
            })
        })
        .collect();
    let verdict = match crate::capabilities::dmabuf_import(&device) {
        Ok(()) => json!({ "ok": true }),
        Err(why) => json!({ "ok": false, "refusal": why }),
    };
    Ok(Report {
        json: json!({
            "adapter": info.name,
            "driver": info.driver,
            "driver_info": info.driver_info,
            "heaps": heaps,
            "plan_verdict": verdict,
        }),
    })
}

#[cfg(not(all(feature = "hwmedia", target_os = "linux")))]
pub fn dmabuf_probe(_options: &ProbeOptions) -> Result<Report, String> {
    Err("the dmabuf probe needs the hwmedia feature on Linux".into())
}

pub fn caps(options: &ProbeOptions) -> Report {
    let mut unread: Vec<String> = Vec::new();
    let instance = wgpu::Instance::default();
    let adapters = pollster::block_on(instance.enumerate_adapters(wgpu::Backends::all()));
    if adapters.is_empty() {
        unread.push("gpu: no wgpu adapter found".into());
    }
    let gpus: Vec<Value> = adapters
        .iter()
        .map(|a| gpu_json(a, &options.selection))
        .collect();
    let drm = options
        .drm_dir
        .clone()
        .unwrap_or_else(|| "/sys/class/drm".into());
    let displays = connected_displays(&drm);
    if displays.is_empty() {
        unread.push(format!(
            "displays: no connected output with an EDID under {}",
            drm.display()
        ));
    }
    let asound = Path::new(hwmedia::sink::ASOUND_DIR);
    let sink_rows = sink_rows(&drm, asound);
    let passthrough = passthrough_routes(&displays, &drm, asound, &mut unread);
    let sinks = sinks_json(&mut unread);
    let compositor_outputs = compositor_outputs_json(&mut unread);
    let colour_pipelines = colour_pipelines_json(&mut unread);
    Report {
        json: json!({
            "gpus": gpus,
            "video_decoders": {
                "hardware": hardware_json(),
                "software": software_json(),
            },
            "displays": displays.iter().map(display_json).collect::<Vec<_>>(),
            "compositor_outputs": compositor_outputs,
            "colour_pipelines": colour_pipelines,
            "audio": {
                "host": audio_host_name(),
                "sinks": sinks,
                "sink_readings": sink_rows,
                "passthrough": passthrough,
            },
            "unread": unread,
        }),
    }
}

pub struct Probed {
    pub inputs: PlaybackInputs,
    pub colour: Option<crate::colour::ColourInfo>,
    pub notes: Vec<String>,
}

pub(crate) fn url_of(source: &str) -> String {
    if source.contains("://") {
        source.to_string()
    } else {
        format!("file://{source}")
    }
}

fn pick_display(
    options: &ProbeOptions,
    video: Option<&VideoSource>,
    notes: &mut Vec<String>,
) -> DisplayModes {
    let drm = options
        .drm_dir
        .clone()
        .unwrap_or_else(|| "/sys/class/drm".into());
    let shown = connected_displays(&drm).into_iter().next();
    notes.push("window surface: not opened headless, reported as unread".into());
    let refresh = |edid: Vec<u32>| match (&options.refresh_for, video) {
        (Some(policy), Some(v)) => (policy.0)(v.frame_rate, v.height),
        _ => edid,
    };
    match shown {
        Some(d) => {
            let refresh_mhz = refresh(d.refresh_mhz.clone());
            notes.push(format!("display: {}", d.connector));
            DisplayModes {
                caps: display_caps(
                    d.hdr.as_ref(),
                    SurfaceHdr {
                        pq: true,
                        hlg: true,
                        scrgb: false,
                    },
                ),
                surface: None,
                refresh_mhz,
                link_bit_depths: Vec::new(),
            }
        }
        None => {
            notes.push("display: none connected, planning for SDR".into());
            let refresh_mhz = refresh(Vec::new());
            DisplayModes {
                caps: DisplayCaps::sdr(),
                surface: None,
                refresh_mhz,
                link_bit_depths: Vec::new(),
            }
        }
    }
}

fn pick_sink(notes: &mut Vec<String>) -> Result<SinkRange, String> {
    #[cfg(device_audio_backend)]
    {
        if crate::audio_output::null_output() {
            use crate::packet_audio::{OUTPUT_CHANNELS, OUTPUT_RATE};
            return Ok(SinkRange {
                name: "null".into(),
                caps: SinkCaps::pcm(u32::from(OUTPUT_CHANNELS)),
                rates: Some((OUTPUT_RATE, OUTPUT_RATE)),
                buffer_frames: None,
            });
        }
        let host = crate::audio_output::system_host();
        let device = crate::audio_output::open_output_device(&host)?;
        crate::capabilities::sink_range(&device).map_err(|why| {
            let name = crate::audio_output::device_name_of(&device);
            notes.push(format!("audio sink {name}: could not read it, {why}"));
            format!("could not read the audio sink {name}: {why}")
        })
    }
    #[cfg(not(device_audio_backend))]
    {
        let _ = notes;
        Err("built without device audio".into())
    }
}

pub fn frame_sink(options: &ProbeOptions, notes: &mut Vec<String>) -> FrameSink {
    let (mut sink, sink_unread) = match pick_sink(notes) {
        Ok(r) => (r, None),
        Err(why) => (
            SinkRange {
                name: "unreadable sink".into(),
                caps: SinkCaps::pcm(2),
                rates: None,
                buffer_frames: None,
            },
            Some(why),
        ),
    };
    if let Some(limit) = options.sink_max_channels {
        sink.caps.max_channels = sink.caps.max_channels.min(limit.max(1));
        notes.push(format!(
            "audio sink limited to {limit} channels by the app's speaker setting"
        ));
    }
    let drm = options
        .drm_dir
        .clone()
        .unwrap_or_else(|| "/sys/class/drm".into());
    let asound = options
        .asound_dir
        .clone()
        .unwrap_or_else(|| hwmedia::sink::ASOUND_DIR.into());
    FrameSink {
        sink,
        sink_unread,
        routes: match &options.bitstream {
            Some(output) => vec![output.route()],
            None => detected_routes(&connected_displays(&drm), &drm, &asound, notes),
        },
        player: match &options.bitstream {
            Some(_) => crate::audio_passthrough::player_caps(&options.player_output),
            None => options.player_output.clone(),
        },
    }
}

pub fn frame_ability(options: &ProbeOptions) -> Result<AudioAbility, String> {
    let providers = default_providers().ok_or("this build has no media backend")?;
    Ok(AudioAbility::of_frames(
        frame_sink(options, &mut Vec::new()),
        providers.audio,
    ))
}

const DECODE_PROBE_PASSES: usize = 2;

struct SoftwareDecode {
    ms_per_frame: f64,
    spread_ms: f64,
    source: String,
    frames: usize,
    elapsed_ms: f64,
    bound_ms: f64,
    threads: usize,
}

fn keyframe_span(
    demuxer: &mut dyn crate::media_backend::Demuxer,
    stream: &crate::media_backend::StreamInfo,
    frame_interval_ms: Option<f64>,
) -> Result<usize, String> {
    let started = Instant::now();
    let mut frames = 0usize;
    let mut keyframes = 0usize;
    loop {
        let packet = match demuxer.read() {
            Ok(Some(packet)) => packet,
            _ => break,
        };
        if packet.stream != stream.index {
            continue;
        }
        frames += 1;
        if packet.keyframe {
            keyframes += 1;
            if keyframes == 2 {
                return Ok(frames - 1);
            }
        }
        if let Some(interval) = frame_interval_ms {
            let media_ms = frames as f64 * interval;
            if started.elapsed().as_secs_f64() * crate::playback_plan::MS_PER_SECOND > media_ms {
                return Ok(frames);
            }
        }
    }
    if frames == 0 {
        return Err("the stream gave no video packet".into());
    }
    Ok(frames)
}

fn decode_pass(
    providers: &crate::media_backend::MediaProviders,
    demuxer: &mut dyn crate::media_backend::Demuxer,
    stream: &crate::media_backend::StreamInfo,
    threads: usize,
    window_frames: usize,
    bound_ms: f64,
) -> Result<(f64, usize), String> {
    use crate::media_backend::{DecoderOptions, Receive};
    let mut decoder = providers
        .software_video
        .open(stream, DecoderOptions { threads })
        .map_err(|e| format!("open software decoder: {e}"))?;
    demuxer
        .set_active_streams(&[stream.index])
        .map_err(|e| format!("select the video stream: {e}"))?;
    let started = Instant::now();
    let mut decoded = 0usize;
    let mut sent = 0usize;
    while decoded < window_frames {
        if started.elapsed().as_secs_f64() * crate::playback_plan::MS_PER_SECOND >= bound_ms
            && decoded > 0
        {
            break;
        }
        let packet = match demuxer.read() {
            Ok(Some(packet)) => packet,
            _ => break,
        };
        if packet.stream != stream.index {
            continue;
        }
        sent += 1;
        if decoder.send(&packet).is_err() {
            break;
        }
        loop {
            match decoder.receive() {
                Ok(Receive::Item(_)) => decoded += 1,
                Ok(Receive::NeedInput | Receive::Finished) => break,
                Err(e) => return Err(format!("software decode: {e}")),
            }
        }
    }
    if decoded == 0 {
        return Err(format!(
            "the software decoder produced no frame from {sent} packets in {bound_ms:.0} ms"
        ));
    }
    let elapsed_ms = started.elapsed().as_secs_f64() * crate::playback_plan::MS_PER_SECOND;
    Ok((elapsed_ms, decoded))
}

fn measure_software_decode(
    providers: &crate::media_backend::MediaProviders,
    demuxer: &mut dyn crate::media_backend::Demuxer,
    stream: &crate::media_backend::StreamInfo,
    url: &str,
) -> Result<SoftwareDecode, String> {
    let threads = crate::media_decoder::decoder_options().threads;
    if !demuxer.can_seek() {
        return Err("the stream cannot seek, the probe does not read it ahead".into());
    }
    let interval = crate::playback_plan::frame_interval_ms(stream.frame_rate.unwrap_or(0.0));
    let window_frames = keyframe_span(demuxer, stream, interval)?;
    let bound_ms = match interval {
        Some(interval) => window_frames as f64 * interval,
        None => crate::playback_plan::MS_PER_SECOND,
    };
    let mut samples = Vec::new();
    let mut frames = 0usize;
    let mut elapsed = 0f64;
    for pass in 0..DECODE_PROBE_PASSES {
        demuxer
            .seek(Duration::ZERO)
            .map_err(|e| format!("rewind for pass {pass}: {e}"))?;
        let (took_ms, decoded) =
            decode_pass(providers, demuxer, stream, threads, window_frames, bound_ms)?;
        samples.push(took_ms / decoded as f64);
        frames += decoded;
        elapsed += took_ms;
    }
    demuxer
        .seek(Duration::ZERO)
        .map_err(|e| format!("rewind after the probe: {e}"))?;
    let ms_per_frame = samples.iter().sum::<f64>() / samples.len() as f64;
    let spread_ms = samples.iter().fold(f64::NEG_INFINITY, |m, v| m.max(*v))
        - samples.iter().fold(f64::INFINITY, |m, v| m.min(*v));
    let source = format!(
        "wall time per frame on {} threads, the count playback uses, {} frames over {} passes in {:.0} ms of a {:.0} ms window",
        threads,
        frames,
        DECODE_PROBE_PASSES,
        elapsed,
        bound_ms * DECODE_PROBE_PASSES as f64
    );
    crate::capabilities::remember_decode_rate(
        url,
        stream,
        crate::capabilities::SoftwareDecodeRate {
            ms_per_frame,
            spread_ms,
            source: source.clone(),
        },
    );
    Ok(SoftwareDecode {
        ms_per_frame,
        spread_ms,
        source,
        frames,
        elapsed_ms: elapsed,
        bound_ms: bound_ms * DECODE_PROBE_PASSES as f64,
        threads,
    })
}

pub fn probe_source(source: &str, options: &ProbeOptions) -> Result<Probed, String> {
    let mut notes = Vec::new();
    let providers = default_providers().ok_or("this build has no media backend")?;
    let url = crate::hls_open::with_wanted_height(&url_of(source), options.variant_height);
    let mut demuxer = providers
        .demuxer
        .open_adaptive(&url, Default::default())
        .map_err(|e| redact_credentials(&format!("open {source}: {e:?}")))?;
    let info = demuxer.info().clone();
    let video_stream = info.best(StreamKind::Video);
    let colour = video_stream.and_then(crate::ffmpeg_media::stream_colour);
    let video = video_stream.map(|s| VideoSource {
        codec: s.codec.clone(),
        width: s.width,
        height: s.height,
        frame_rate: s.frame_rate.unwrap_or(0.0),
        field_order: crate::ffmpeg_media::stream_field_order(s),
        colour: colour.clone().unwrap_or_default(),
    });
    let measured = video_stream
        .filter(|_| video.is_some())
        .map(|stream| measure_software_decode(&providers, &mut *demuxer, stream, &url));
    let software_decode = match measured {
        Some(Ok(probe)) => {
            tracing::info!(
                frames = probe.frames,
                ms_per_frame = probe.ms_per_frame,
                spread_ms = probe.spread_ms,
                elapsed_ms = probe.elapsed_ms,
                bound_ms = probe.bound_ms,
                threads = probe.threads,
                "software decode measured: {:.1} ms per frame over {} frames in {:.0} ms of the {:.0} ms window bound on {} threads",
                probe.ms_per_frame,
                probe.frames,
                probe.elapsed_ms,
                probe.bound_ms,
                probe.threads
            );
            Some(probe)
        }
        Some(Err(why)) => {
            tracing::warn!("software decode cost not measured: {why}");
            notes.push(format!("software decode cost not measured: {why}"));
            None
        }
        None => None,
    };
    drop(demuxer);
    if let Some(v) = &video {
        if v.field_order == crate::playback_plan::FieldOrder::Unknown {
            notes.push("interlace: the container does not say, planned as progressive".into());
        }
    }
    let tracks: Vec<TrackDesc> = info.audio_track_descs();
    let rate = info
        .best(StreamKind::Audio)
        .map(|s| s.sample_rate)
        .unwrap_or(0);
    let audio = (!tracks.is_empty()).then_some(AudioSource {
        tracks,
        sample_rate: rate,
    });
    let instance = wgpu::Instance::default();
    let (adapter, device, queue) =
        open_gpu(&instance, None, &options.selection).map_err(|e| format!("gpu: {e}"))?;
    let mut gpu = crate::capabilities::gpu_caps_measured(&adapter, &device, &queue);
    let deinterlacer = match video.as_ref().filter(|v| v.field_order.interlaced()) {
        Some(v) => crate::capabilities::deinterlace_caps(&device, &queue, v.width, v.height),
        None => crate::capabilities::deinterlace_caps_unmeasured(&device),
    };
    let display = pick_display(options, video.as_ref(), &mut notes);
    crate::capabilities::measure_route_rates(
        &device,
        &queue,
        &mut gpu,
        colour.as_ref(),
        &display.caps,
    );
    let FrameSink {
        sink,
        sink_unread,
        routes: passthrough_routes,
        player,
    } = frame_sink(options, &mut notes);
    #[cfg(feature = "hwmedia")]
    let (decoders, decoders_not_offered) = {
        let (caps, absent) = crate::capabilities::hwmedia_backend_report();
        (
            crate::capabilities::video_decoders(&caps),
            crate::capabilities::decoders_not_offered(&caps, &absent),
        )
    };
    #[cfg(not(feature = "hwmedia"))]
    let (decoders, decoders_not_offered) = (software_decoders(), Vec::new());
    let mut audio_decoders: Vec<AudioCodec> = Vec::new();
    for stream in info.streams_of(StreamKind::Audio) {
        let codec = AudioCodec::classify(&stream.codec);
        if providers.audio.supports(stream).is_ok() && !audio_decoders.contains(&codec) {
            audio_decoders.push(codec);
        }
    }
    let mut decoders = decoders;
    if let (Some(probe), Some(v)) = (&software_decode, &video) {
        for d in decoders
            .iter_mut()
            .filter(|d| !d.hardware && d.codec.eq_ignore_ascii_case(&v.codec))
        {
            d.decode_ms_per_frame = Some(probe.ms_per_frame);
            d.decode_spread_ms = Some(probe.spread_ms);
            d.decode_source = Some(probe.source.clone());
        }
    }
    Ok(Probed {
        inputs: PlaybackInputs {
            video,
            audio,
            video_decoders: decoders,
            audio_decoders,
            gpu,
            display,
            sink,
            sink_unread,
            preference: options.preference,
            preferred_language: options.preferred_language.clone(),
            buffer_history: crate::audio_buffer::load_history(options.audio_history.as_deref()),
            decoders_not_offered,
            deinterlacer,
            passthrough_routes,
            player_output: Some(player),
            decoder_override: options.decoder_override,
        },
        colour,
        notes,
    })
}

fn deinterlace_json(d: crate::playback_plan::Deinterlace) -> Value {
    match d {
        crate::playback_plan::Deinterlace::None => json!("none"),
        crate::playback_plan::Deinterlace::Fields {
            method,
            bottom_first,
        } => json!({
            "method": match method {
                crate::playback_plan::DeinterlaceMethod::Bob => "bob",
                crate::playback_plan::DeinterlaceMethod::MotionAdaptive => "motion adaptive",
            },
            "first_field": if bottom_first { "bottom" } else { "top" },
        }),
    }
}

fn plan_json(p: &PlaybackPlan) -> Value {
    json!({
        "video": p.video.as_ref().map(|v| match v {
            Ok(v) => {
                let mut video = json!({
                    "decoder": dec_json(&v.decoder),
                    "over_frame_interval_ms": v.over_frame_interval_ms,
                    "frames": format!("{:?}", v.frames),
                    "deinterlace": deinterlace_json(v.deinterlace),
                    "planes": format!("{:?}", v.planes),
                    "texture_bit_depth": v.texture_bit_depth,
                    "colour_path": format!("{:?}", v.colour_path),
                    "render": format!("{:?}", v.render),
                    "refresh_mhz": v.refresh_mhz,
                });
                if let (Some(map), Value::Object(cost)) =
                    (video.as_object_mut(), crate::report::cost_json(v.decoder_cost.as_ref()))
                {
                    for (k, value) in cost {
                        map.insert(format!("decoder_{k}"), value);
                    }
                }
                video
            }
            Err(r) => json!({ "refused": { "stage": r.stage, "reason": r.reason } }),
        }),
        "audio": p.audio.as_ref().map(|a| match a {
            Ok(a) => json!({
                "route": format!("{:?}", a.choice),
                "via": a.via,
                "rate": a.rate,
                "channels": a.channels,
                "buffer": format!("{:?}", a.buffer),
            }),
            Err(r) => json!({ "refused": { "stage": r.stage, "reason": r.reason } }),
        }),
        "rejected": p.rejected.iter().map(|r| {
            let mut entry = json!({
                "stage": r.stage,
                "option": r.option,
                "reason": r.reason,
            });
            if let (Some(map), Value::Object(cost)) =
                (entry.as_object_mut(), crate::report::cost_json(r.cost.as_ref()))
            {
                for (k, value) in cost {
                    map.insert(k, value);
                }
            }
            entry
        }).collect::<Vec<_>>(),
        "options": options_json(&crate::playback_plan::options(p)),
    })
}

pub fn plan_options(
    source: &str,
    options: &ProbeOptions,
) -> Result<Vec<crate::playback_plan::PlanOption>, String> {
    let probed = probe_source(source, options)?;
    Ok(crate::playback_plan::options(&negotiate(
        &probed.inputs,
        &[],
    )))
}

pub fn read_rate(source: &str, start_secs: u64, seconds: f64) -> Result<Report, String> {
    let providers = default_providers().ok_or("this build has no demuxer")?;
    let url = url_of(source);
    let opened = Instant::now();
    let mut demux = providers.demuxer.open(&url).map_err(|e| e.to_string())?;
    let open_ms = opened.elapsed().as_secs_f64() * 1000.0;
    let sought = Instant::now();
    if start_secs > 0 {
        demux
            .seek(Duration::from_secs(start_secs))
            .map_err(|e| e.to_string())?;
    }
    let seek_ms = sought.elapsed().as_secs_f64() * 1000.0;
    let bytes_before = demux.bytes_read().unwrap_or(0);
    let started = Instant::now();
    let (mut payload, mut packets) = (0u64, 0u64);
    let (mut first_pts, mut last_pts) = (None::<Duration>, None::<Duration>);
    let mut per_second = Vec::new();
    let (mut mark, mut marked) = (Instant::now(), 0u64);
    let mut ended = false;
    while started.elapsed().as_secs_f64() < seconds {
        match demux.read().map_err(|e| e.to_string())? {
            Some(p) => {
                payload += p.bytes().len() as u64;
                packets += 1;
                let base = demux.info().streams.get(p.stream).map(|s| s.time_base);
                if let Some(at) = p
                    .pts
                    .zip(base)
                    .and_then(|(t, tb)| crate::media_backend::ticks_to_duration(t, tb))
                {
                    first_pts.get_or_insert(at);
                    last_pts = Some(last_pts.map_or(at, |l| l.max(at)));
                }
            }
            None => {
                ended = true;
                break;
            }
        }
        if mark.elapsed() >= Duration::from_secs(1) {
            per_second.push(json!(((payload - marked) as f64
                / 1000.0
                / mark.elapsed().as_secs_f64())
            .round()));
            mark = Instant::now();
            marked = payload;
        }
    }
    let secs = started.elapsed().as_secs_f64().max(1e-6);
    let media_secs = first_pts
        .zip(last_pts)
        .map(|(a, b)| b.saturating_sub(a).as_secs_f64());
    let wire = demux.bytes_read().map(|b| b.saturating_sub(bytes_before));
    Ok(Report {
        json: json!({
            "source": redact_credentials(source),
            "open_ms": open_ms.round(),
            "seek_ms": seek_ms.round(),
            "read_seconds": (secs * 10.0).round() / 10.0,
            "packets": packets,
            "payload_kb_per_second": (payload as f64 / 1000.0 / secs).round(),
            "wire_kb_per_second": wire.map(|b| (b as f64 / 1000.0 / secs).round()),
            "media_seconds_read": media_secs.map(|m| (m * 10.0).round() / 10.0),
            "times_real_time": media_secs.map(|m| (m / secs * 100.0).round() / 100.0),
            "reached_the_end": ended,
            "kb_each_second": per_second,
        }),
    })
}

pub fn plan(source: &str, options: &ProbeOptions) -> Result<Report, String> {
    let probed = probe_source(source, options)?;
    let result = negotiate(&probed.inputs, &[]);
    Ok(Report {
        json: json!({
            "source": redact_credentials(source),
            "gpu": probed.inputs.gpu.name,
            "drm_format_modifier": probed.inputs.gpu.drm_format_modifier,
            "dmabuf_import": match &probed.inputs.gpu.dmabuf_import {
                Ok(()) => json!({
                    "ok": true,
                    "detile_ms_per_megapixel": probed.inputs.gpu.detile_ms_per_megapixel,
                    "detile_spread_ms_per_megapixel": probed.inputs.gpu.detile_spread_ms_per_megapixel,
                }),
                Err(why) => json!({ "ok": false, "refusal": why }),
            },
            "upload_8bit_ms_per_megapixel": probed.inputs.gpu.upload_8bit_ms_per_megapixel,
            "upload_8bit_spread_ms_per_megapixel": probed.inputs.gpu.upload_8bit_spread_ms_per_megapixel,
            "upload_10bit_ms_per_megapixel": probed.inputs.gpu.upload_10bit_ms_per_megapixel,
            "upload_10bit_spread_ms_per_megapixel": probed.inputs.gpu.upload_10bit_spread_ms_per_megapixel,
            "draw_ms_per_megapixel": probed.inputs.gpu.draw_ms_per_megapixel,
            "draw_spread_ms_per_megapixel": probed.inputs.gpu.draw_spread_ms_per_megapixel,
            "plan": plan_json(&result),
            "notes": probed.notes,
        }),
    })
}

pub fn next_audio_track(ids: &[i64], playing: Option<usize>) -> Option<i64> {
    let next = playing.map_or(0, |at| (at + 1) % ids.len().max(1));
    ids.get(next).copied().filter(|_| Some(next) != playing)
}

struct SwitchWalk {
    asked: Option<AudioSwitch>,
    before: Value,
    to: Option<i64>,
}

impl SwitchWalk {
    fn new(asked: Option<AudioSwitch>) -> Self {
        Self {
            asked,
            before: Value::Null,
            to: None,
        }
    }

    fn reading(player: &crate::player::CorePlayer) -> Value {
        let handle = player.audio_handle();
        json!({
            "track": player.media_info().selected_audio,
            "route": if handle.volume_applies() { "DevicePcm" } else { "DeviceBitstream" },
            "codec": handle.status().codec,
            "position_s": handle.position().as_secs_f64(),
            "underruns": player.sync_metrics_snapshot().underrun_count,
        })
    }

    fn step(&mut self, player: &mut crate::player::CorePlayer, played: Duration) {
        let Some(asked) = self.asked.take_if(|a| played.as_secs_f64() >= a.after_secs) else {
            return;
        };
        self.before = Self::reading(player);
        let info = player.media_info();
        let ids: Vec<i64> = info
            .audio_tracks
            .iter()
            .map(|t| i64::from(t.index))
            .collect();
        let playing = info
            .audio_tracks
            .iter()
            .position(|t| Some(t.index) == info.selected_audio);
        self.to = asked
            .track
            .or_else(|| next_audio_track(&ids, playing))
            .filter(|t| ids.contains(t));
        if let Some(to) = self.to.and_then(|t| u32::try_from(t).ok()) {
            player.select_audio_track(to);
        }
    }

    fn json(&self, player: &crate::player::CorePlayer) -> Value {
        if self.before.is_null() {
            return Value::Null;
        }
        json!({
            "asked_for_track": self.to,
            "before": self.before,
            "after": Self::reading(player),
        })
    }
}

struct RewindWalk {
    after: Option<Duration>,
    to: Duration,
    from: Option<Duration>,
    frames_after: u64,
}

impl RewindWalk {
    fn new(after: Option<f64>, to: Option<f64>) -> Self {
        Self {
            after: after.map(Duration::from_secs_f64),
            to: to.map_or(Duration::ZERO, Duration::from_secs_f64),
            from: None,
            frames_after: 0,
        }
    }

    fn step(&mut self, player: &mut crate::player::CorePlayer, played: Duration, at: Duration) {
        let due = self
            .after
            .is_some_and(|after| played >= after || player.is_eos());
        if due && self.from.is_none() {
            self.from = Some(at);
            player.seek(self.to);
        }
    }

    fn frame(&mut self, pts: Duration) {
        if self.from.is_some_and(|from| pts < from) {
            self.frames_after += 1;
        }
    }

    fn waiting(&self) -> bool {
        self.after.is_some() && self.frames_after == 0
    }

    fn failure(&self) -> Option<String> {
        let from = self.from?;
        (self.frames_after == 0).then(|| {
            format!(
                "no picture after the rewind from {:.2} s",
                from.as_secs_f64()
            )
        })
    }

    fn json(&self) -> Value {
        self.from.map_or(Value::Null, |from| {
            json!({
                "from_s": from.as_secs_f64(),
                "to_s": self.to.as_secs_f64(),
                "frames_after": self.frames_after,
            })
        })
    }
}

enum PausePhase {
    Playing,
    Paused(Instant),
    Resumed(Instant),
    Done,
}

struct PauseWalk {
    pause_for: Option<Duration>,
    phase: PausePhase,
    started_at: Option<Instant>,
    last_pts: Option<Duration>,
    first_after_resume: bool,
    gap_after_resume: Option<Duration>,
    backwards: u32,
    frames_after_resume: u64,
}

const PAUSE_AFTER: Duration = Duration::from_secs(1);

impl PauseWalk {
    fn new(pause_for: Option<f64>) -> Self {
        Self {
            pause_for: pause_for.map(Duration::from_secs_f64),
            phase: PausePhase::Playing,
            started_at: None,
            last_pts: None,
            first_after_resume: false,
            gap_after_resume: None,
            backwards: 0,
            frames_after_resume: 0,
        }
    }

    fn total(&self) -> Duration {
        self.pause_for.unwrap_or(Duration::ZERO)
    }

    fn holding(&self) -> bool {
        matches!(self.phase, PausePhase::Paused(_))
    }

    fn step(&mut self, player: &mut crate::player::CorePlayer, played: Duration) {
        let Some(pause_for) = self.pause_for else {
            return;
        };
        match self.phase {
            PausePhase::Playing if played >= PAUSE_AFTER => {
                player.pause();
                self.phase = PausePhase::Paused(Instant::now());
            }
            PausePhase::Paused(at) if at.elapsed() >= pause_for => {
                player.play_with_muted(false);
                let now = Instant::now();
                self.started_at = Some(now);
                self.first_after_resume = true;
                self.phase = PausePhase::Resumed(now);
            }
            _ => {}
        }
    }

    fn frame(&mut self, pts: Duration) {
        if self.pause_for.is_none() {
            return;
        }
        if self.last_pts.is_some_and(|last| pts < last) {
            self.backwards += 1;
        }
        self.last_pts = Some(pts);
        if let (PausePhase::Resumed(at), true) = (&self.phase, self.first_after_resume) {
            self.gap_after_resume = Some(at.elapsed());
            self.first_after_resume = false;
            self.phase = PausePhase::Done;
        }
        if matches!(self.phase, PausePhase::Done) {
            self.frames_after_resume += 1;
        }
    }

    fn json(&self) -> Value {
        match self.pause_for {
            None => Value::Null,
            Some(d) => json!({
                "pause_for_s": d.as_secs_f64(),
                "resumed": self.started_at.is_some(),
                "gap_after_resume_ms": self.gap_after_resume.map(|g| g.as_secs_f64() * 1000.0),
                "monotonic": self.backwards == 0,
                "backwards_steps": self.backwards,
                "frames_after_resume": self.frames_after_resume,
            }),
        }
    }
}

fn display_kind_label(k: DisplayKind) -> String {
    format!("{k:?}")
}

pub struct FirstSound {
    pub time_to_first_sound_ms: f64,
    pub open_ms: f64,
    pub first_block_ms: f64,
    pub bytes_read_before_first_sound: Option<u64>,
}

#[cfg(device_audio_backend)]
const PREPARED_SETTLE_CALLBACKS: u64 = 8;

#[cfg(device_audio_backend)]
pub fn prepared_open(
    source: &str,
    null_audio: bool,
    variant_height: Option<u32>,
) -> Result<Value, String> {
    use crate::frame_queue::{AudioThread, VideoTimeline};
    use std::sync::atomic::{AtomicBool, Ordering};
    crate::audio_output::set_null_output(null_audio);
    let began = Instant::now();
    let thread = AudioThread::prepare(
        &url_of(source),
        VideoTimeline::default(),
        None,
        crate::audio_passthrough::AudioOutputCaps::default(),
        crate::audio_buffer::AudioBufferPolicy::from_environment(),
        variant_height,
    )
    .ok_or("prepare: the audio thread did not start")?;
    let first_callback: Arc<Mutex<Option<Instant>>> = Arc::default();
    let callbacks_before_start = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let started = Arc::new(AtomicBool::new(false));
    {
        let (first, before, started) = (
            Arc::clone(&first_callback),
            Arc::clone(&callbacks_before_start),
            Arc::clone(&started),
        );
        thread
            .handle()
            .set_played_tap(Some(Arc::new(move |_buffer: &[f32], _| {
                if !started.load(Ordering::Acquire) {
                    before.fetch_add(1, Ordering::Relaxed);
                } else {
                    first
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .get_or_insert_with(Instant::now);
                }
            })));
    }
    thread.wait_prepared(Duration::from_secs(60))?;
    let prepare_ms = began.elapsed().as_secs_f64() * 1000.0;
    let output = thread.handle().output_report().map(|o| o.device);
    let settle_until = Instant::now() + Duration::from_secs(2);
    while callbacks_before_start.load(Ordering::Relaxed) < PREPARED_SETTLE_CALLBACKS
        && Instant::now() < settle_until
    {
        std::thread::sleep(Duration::from_millis(1));
    }
    let start_at = Instant::now();
    started.store(true, Ordering::Release);
    thread.start();
    let start_call_ms = start_at.elapsed().as_secs_f64() * 1000.0;
    let deadline = Instant::now() + Duration::from_secs(10);
    let heard = loop {
        if let Some(at) = *first_callback.lock().unwrap_or_else(|p| p.into_inner()) {
            break Some(at);
        }
        if Instant::now() > deadline {
            break None;
        }
        std::thread::sleep(Duration::from_micros(100));
    };
    Ok(json!({
        "prepare_ms": prepare_ms,
        "start_call_ms": start_call_ms,
        "start_to_first_device_callback_ms": heard.map(|at| at.duration_since(start_at).as_secs_f64() * 1000.0),
        "device_callbacks_while_prepared": callbacks_before_start.load(Ordering::Relaxed),
        "output": output,
    }))
}

#[cfg(not(device_audio_backend))]
pub fn prepared_open(
    _source: &str,
    _null_audio: bool,
    _variant_height: Option<u32>,
) -> Result<Value, String> {
    Err("prepared open needs the device-audio feature".into())
}

pub fn first_sound(
    source: &str,
    variant_height: Option<u32>,
) -> Result<Option<FirstSound>, String> {
    let Some(providers) = crate::media_backend::default_providers() else {
        return Ok(None);
    };
    let started = Instant::now();
    let url = crate::hls_open::with_wanted_height(&url_of(source), variant_height);
    let mut audio = match crate::media_decoder::MediaAudioDecoder::open(
        &url,
        Arc::new(providers),
        crate::media_backend::AudioOutput {
            sample_rate: 48_000,
            channels: 2,
        },
        true,
    ) {
        Ok(a) => a,
        Err(crate::media_backend::MediaError::Open(e)) => return Err(e),
        Err(_) => return Ok(None),
    };
    let open_ms = started.elapsed().as_secs_f64() * 1000.0;
    let block_started = Instant::now();
    match audio.decode_next() {
        Ok(Some(_)) => Ok(Some(FirstSound {
            time_to_first_sound_ms: started.elapsed().as_secs_f64() * 1000.0,
            open_ms,
            first_block_ms: block_started.elapsed().as_secs_f64() * 1000.0,
            bytes_read_before_first_sound: audio.bytes_read(),
        })),
        Ok(None) => Ok(None),
        Err(e) => Err(format!("first sound: {e}")),
    }
}

#[cfg(all(
    ffmpeg_backend,
    any(
        all(target_os = "linux", feature = "device-audio"),
        target_os = "macos",
        target_os = "windows"
    )
))]
fn play_audio_only(source: &str, options: &CheckOptions) -> Value {
    crate::audio_output::set_null_output(options.null_audio);
    let media = crate::media_info::MediaInfoHandle::new();
    let Some(thread) = crate::frame_queue::AudioThread::on_timeline(
        &url_of(source),
        crate::frame_queue::VideoTimeline {
            start_time: None,
            origin: None,
        },
        Some(media.clone()),
        Default::default(),
        None,
        crate::audio_buffer::AudioBufferPolicy::from_environment(),
    ) else {
        return json!({ "error": "the audio thread did not start" });
    };
    let handle = thread.handle();
    handle.enable_playback_epoch();
    if let Some(speed) = options.speed {
        thread.set_speed(speed);
    }
    thread.play();
    let limit = Duration::from_secs_f64(options.seconds);
    let mut tap = handle.audio_tap(TAP_CAPACITY_FRAMES);
    let mut window = Vec::new();
    let mut meter = SpeedMeter::default();
    let started = Instant::now();
    while started.elapsed() < limit && !thread.exited() {
        std::thread::sleep(Duration::from_millis(5));
        let info = tap.read_latest(TAP_WINDOW_FRAMES, &mut window);
        meter.observe(handle.position(), &window, info);
    }
    let status = handle.status();
    json!({
        "speed": meter.report(options.speed),
        "error": status.error,
        "stream_end": status.stream_end.map(|e| format!("{e:?}")),
        "ended": status.ended,
        "thread_exited": thread.exited(),
        "codec": status.codec,
        "source_rate": status.source_rate,
        "source_channels": status.source_channels,
        "hls": hls_json(media.snapshot().hls),
    })
}

#[cfg(not(all(
    ffmpeg_backend,
    any(
        all(target_os = "linux", feature = "device-audio"),
        target_os = "macos",
        target_os = "windows"
    )
)))]
fn play_audio_only(_source: &str, _options: &CheckOptions) -> Value {
    json!({ "error": "audio playback needs the ffmpeg and device-audio features" })
}

const TAP_WINDOW_FRAMES: usize = 2048;
const TAP_CAPACITY_FRAMES: usize = TAP_WINDOW_FRAMES * 4;

const SPEED_SETTLE: Duration = Duration::from_millis(500);

#[derive(Default)]
struct SpeedMeter {
    first: Option<(Instant, Duration)>,
    from: Option<(Instant, Duration)>,
    to: Option<(Instant, Duration)>,
    pitch_hz: Option<f64>,
}

impl SpeedMeter {
    fn observe(&mut self, position: Duration, window: &[f32], info: crate::audio_tap::TapInfo) {
        let now = Instant::now();
        if position.is_zero() {
            return;
        }
        if self.to.is_some_and(|(_, last)| last == position) {
            return;
        }
        let first = *self.first.get_or_insert((now, position));
        if now.duration_since(first.0) >= SPEED_SETTLE {
            self.from.get_or_insert((now, position));
        }
        self.to = Some((now, position));
        if let Some(hz) = tone_hz(window, info.channels, info.sample_rate) {
            self.pitch_hz = Some(hz);
        }
    }

    fn report(&self, requested: Option<f32>) -> Value {
        let measured = self.from.zip(self.to).and_then(|(from, to)| {
            let wall = to.0.duration_since(from.0).as_secs_f64();
            (wall > 0.0).then(|| to.1.saturating_sub(from.1).as_secs_f64() / wall)
        });
        json!({
            "requested": requested.unwrap_or(1.0),
            "measured": measured,
            "pitch_hz": self.pitch_hz,
        })
    }
}

fn tone_hz(window: &[f32], channels: u16, rate: u32) -> Option<f64> {
    let left: Vec<f32> = window
        .iter()
        .step_by(usize::from(channels.max(1)))
        .copied()
        .collect();
    let crossings: Vec<f64> = left
        .windows(2)
        .enumerate()
        .filter_map(|(i, pair)| match *pair {
            [a, b] if a <= 0.0 && b > 0.0 => Some(i as f64 + f64::from(a / (a - b))),
            _ => None,
        })
        .collect();
    let span = crossings.last()? - crossings.first()?;
    (span > 0.0).then(|| (crossings.len() - 1) as f64 * f64::from(rate) / span)
}

fn hls_json(report: Option<crate::media_info::HlsReport>) -> Value {
    report.map_or(Value::Null, |r| {
        json!({
            "fetched_by": if r.fetched_by_lumina { "lumina" } else { "ffmpeg" },
            "playlists_fetched": r.playlists,
            "segments_fetched": r.segments,
            "bytes": r.bytes,
            "retries": r.retries,
            "stalls": r.stalls,
            "segments_skipped": r.skipped,
            "new_timelines": r.discontinuities,
        })
    })
}

fn check_probe_options(options: &CheckOptions) -> ProbeOptions {
    let mut probe = options.probe.clone();
    if options.software {
        probe.decoder_override = Some(crate::playback_plan::DecoderOverride::Software);
    } else if options.hardware {
        probe.decoder_override = Some(crate::playback_plan::DecoderOverride::Hardware);
    }
    probe
}

struct Rebuffers {
    shortest: Duration,
    since: Option<Instant>,
    counted: bool,
    count: u32,
    ended: Duration,
}

impl Rebuffers {
    fn new(frame_rate: Option<f32>) -> Rebuffers {
        Rebuffers {
            shortest: frame_rate
                .filter(|f| f.is_finite() && *f > 0.0)
                .map_or(Duration::ZERO, |f| Duration::from_secs_f32(1.0 / f)),
            since: None,
            counted: false,
            count: 0,
            ended: Duration::ZERO,
        }
    }

    fn observe(&mut self, dry: bool, now: Instant) {
        if !dry {
            self.ended = self.total(now);
            self.since = None;
            self.counted = false;
            return;
        }
        let since = *self.since.get_or_insert(now);
        if !self.counted && now.saturating_duration_since(since) > self.shortest {
            self.counted = true;
            self.count += 1;
        }
    }

    fn total(&self, now: Instant) -> Duration {
        let open = self.since.filter(|_| self.counted);
        self.ended + open.map_or(Duration::ZERO, |s| now.saturating_duration_since(s))
    }
}

pub fn check(source: &str, options: &CheckOptions) -> Result<Report, String> {
    let first = first_sound(source, options.probe.variant_height).unwrap_or(None);
    let prepared = options
        .prepared
        .then(|| prepared_open(source, options.null_audio, options.probe.variant_height))
        .transpose()?;
    use crate::gpu_video::{ColorParams, VideoRenderer};
    use crate::present_meter::VideoPresentMeter;
    let probe_options = check_probe_options(options);
    let probed = probe_source(source, &probe_options)?;
    let planned = negotiate(&probed.inputs, &[]);
    if probed.inputs.video.is_none() {
        let audio = play_audio_only(source, options);
        return Ok(Report {
            json: json!({
                "source": redact_credentials(source),
                "plan": plan_json(&planned),
                "time_to_first_sound_ms": first.as_ref().map(|f| f.time_to_first_sound_ms),
                "bytes_read_before_first_sound": first.as_ref().and_then(|f| f.bytes_read_before_first_sound),
                "audio": audio,
                "open_ms": first.as_ref().map(|f| f.open_ms),
                "first_block_ms": first.as_ref().map(|f| f.first_block_ms),
                "prepared": prepared,
                "notes": probed.notes,
            }),
        });
    }
    let instance = wgpu::Instance::default();
    let (adapter, device, queue) =
        open_gpu(&instance, None, &options.probe.selection).map_err(|e| format!("gpu: {e}"))?;
    let errors: Arc<Mutex<Vec<String>>> = Arc::default();
    let sink = errors.clone();
    device.on_uncaptured_error(Arc::new(move |e: wgpu::Error| {
        sink.lock()
            .unwrap_or_else(|p| p.into_inner())
            .push(e.to_string());
    }));
    let hardware_disabled = match options.hardware {
        true => false,
        false => options.software || !matches!(&planned.video, Some(Ok(v)) if v.decoder.hardware),
    };
    if options.hardware {
        crate::decode_open::force_hardware();
    }
    #[cfg(device_audio_backend)]
    crate::audio_output::set_null_output(options.null_audio);
    let started = Instant::now();
    let mut player = crate::player::CorePlayer::new(url_of(source));
    if options.software {
        player.pin_decoder(crate::decode_open::Pin::Software);
    }
    player.set_audio_preference(options.probe.preference);
    if let Some(output) = &options.probe.bitstream {
        player.set_bitstream_output(output.clone());
    }
    if let Some(frames) = options.probe.null_audio_frames {
        player.set_audio_buffer_policy(crate::audio_buffer::AudioBufferPolicy::forcing(
            crate::audio_buffer::BufferChoice::Fixed(frames),
        ));
    }
    player.set_variant_height(options.probe.variant_height);
    player.init_decoder();
    let init_deadline = Instant::now() + Duration::from_secs(60);
    while !player.check_init_complete() {
        if Instant::now() > init_deadline {
            return Err("open: the decoder did not finish opening in 60 s".into());
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    if let crate::video::VideoState::Error(e) = player.state() {
        return Err(format!("open: {e:?}"));
    }
    let path = player.decode_path();
    let decoder_pair = json!({
        "planned": planned
            .video
            .as_ref()
            .and_then(|v| v.as_ref().ok())
            .map(|v| v.decoder.name.clone()),
        "opened": path.as_ref().and_then(|p| p.decoder.clone()),
    });
    let opened_ms = started.elapsed().as_secs_f64() * 1000.0;
    let renderer =
        VideoRenderer::new(&device, wgpu::TextureFormat::Rgba8Unorm).map_err(|e| e.to_string())?;
    let display = probed.inputs.display.caps;
    let params = probed
        .colour
        .as_ref()
        .and_then(|c| ColorParams::from_colour(c, &display).ok());
    if let Some(p) = params {
        renderer.set_color_params(&queue, p);
    }
    let target = ProbeTarget::new(
        &device,
        options.probe.output_size.unwrap_or(PROBE_TARGET_SIZE),
    );
    let deinterlace = match &planned.video {
        Some(Ok(v)) => v.deinterlace,
        _ => crate::playback_plan::Deinterlace::None,
    };
    let field_route = options.probe.field_route.unwrap_or_else(|| {
        let source = probed
            .inputs
            .video
            .as_ref()
            .map_or((0, 0), |v| (v.width, v.height));
        let [w, h] = target.size();
        crate::gpu_video::field_route(source, (w, h))
    });
    let mut fields = FieldPresenter {
        renderer: &renderer,
        device: &device,
        queue: &queue,
        target: &target,
        route: field_route,
        picture: None,
    };
    let mut meter = VideoPresentMeter::default();
    meter.set_source_fps(player.frame_rate());
    if let Some(mhz) = planned
        .video
        .as_ref()
        .and_then(|v| v.as_ref().ok())
        .and_then(|v| v.refresh_mhz)
    {
        meter.set_refresh_hz(mhz as f32 / 1000.0);
    }
    let mut cues = options
        .probe
        .subtitles
        .as_ref()
        .map(crate::cue_watch::CueWatch::open)
        .transpose()?;
    if let Some(track) = cues.as_ref().and_then(|c| c.embedded_track()) {
        player.select_subtitle_track(Some(track));
    }
    let limit = Duration::from_secs_f64(options.seconds);
    if options.probe.start_secs > 0.0 {
        player.seek(Duration::from_secs_f64(options.probe.start_secs));
    }
    player.play_with_muted(false);
    let play_start = Instant::now();
    let deadline = play_start + limit + Duration::from_secs(30);
    let mut first_frame_ms: Option<f64> = None;
    let mut failure: Option<String> = None;
    let mut centre: Option<[u8; 4]> = None;
    let mut reuse = None;
    let mut previous: Option<crate::gpu_video::VideoTexture> = None;
    let mut pending_second: Option<(crate::gpu_video::FieldPair, u64, Instant)> = None;
    let field_interval = player.frame_rate().filter(|f| *f > 0.0).map(|f| {
        Duration::from_secs_f64(
            1.0 / (f64::from(f) * f64::from(crate::playback_plan::FIELDS_PER_FRAME)),
        )
    });
    let mut zero_copy_frames = 0u64;
    let mut pull_ms: Vec<f64> = Vec::new();
    let mut import_ms: Vec<f64> = Vec::new();
    let mut detile_ms: Vec<f64> = Vec::new();
    let mut render_ms: Vec<f64> = Vec::new();
    let mut first_field_ms: Vec<f64> = Vec::new();
    let mut second_field_ms: Vec<f64> = Vec::new();
    let mut present_ms: Vec<f64> = Vec::new();
    let mut field_failure: Option<String> = None;
    let mut copied_frames = 0u64;
    let mut last_pts = Duration::ZERO;
    let mut tap = player.audio_tap(TAP_CAPACITY_FRAMES);
    let mut tap_window = Vec::new();
    let mut tap_info = crate::audio_tap::TapInfo::default();
    let mut speed_meter = SpeedMeter::default();
    if let Some(speed) = options.speed {
        player.set_speed(speed);
    }
    let mut pause_state = PauseWalk::new(options.pause_for);
    let mut switch_state = SwitchWalk::new(options.switch_audio.clone());
    let mut rebuffers = Rebuffers::new(player.frame_rate());
    let mut rewind = RewindWalk::new(options.rewind_after, options.rewind_to);
    while play_start.elapsed() < limit + pause_state.total()
        && (!player.is_eos() || rewind.waiting())
    {
        let jumped = rewind.from.is_none();
        rewind.step(&mut player, play_start.elapsed(), last_pts);
        if let Some(cues) = cues.as_mut() {
            if jumped && rewind.from.is_some() {
                cues.jumped();
                last_pts = rewind.to;
            }
            let picture = first_frame_ms.map(|_| last_pts);
            cues.observe(player.position(), picture, |at| player.embedded_cues_at(at));
        }
        pause_state.step(&mut player, play_start.elapsed());
        switch_state.step(&mut player, play_start.elapsed());
        if pause_state.holding() {
            std::thread::sleep(Duration::from_millis(2));
            continue;
        }
        let latest = tap.read_latest(TAP_WINDOW_FRAMES, &mut tap_window);
        if latest.sample_rate != 0 {
            tap_info = latest;
        }
        speed_meter.observe(player.position(), &tap_window, tap_info);
        if Instant::now() > deadline {
            failure = Some("deadline passed before the clip ended".into());
            break;
        }
        if let crate::video::VideoState::Error(e) = player.state() {
            failure = Some(format!("playback: {e:?}"));
            break;
        }
        meter.clock_held(
            player.scheduler().awaited_audio_position().is_some(),
            play_start.elapsed().as_secs_f64(),
        );
        if let Some((pair, serial, due)) = pending_second.take() {
            if Instant::now() >= due {
                let field = fields.show(&pair, true);
                second_field_ms.push(field.field_ms);
                present_ms.push(field.present_ms);
                centre = field.centre.or(centre);
                meter.drawn_field(serial, true, play_start.elapsed().as_secs_f64(), None);
            } else {
                pending_second = Some((pair, serial, due));
            }
        }
        let pull_started = Instant::now();
        let polled = player.poll_new_frame();
        let dry = player.scheduler().is_stalled() || player.is_audio_stall();
        rebuffers.observe(dry && first_frame_ms.is_some(), Instant::now());
        let Some(frame) = polled else {
            std::thread::sleep(Duration::from_millis(2));
            continue;
        };
        pull_ms.push(pull_started.elapsed().as_secs_f64() * 1000.0);
        if first_frame_ms.is_none() {
            first_frame_ms = Some(started.elapsed().as_secs_f64() * 1000.0);
        }
        pause_state.frame(frame.pts);
        rewind.frame(frame.pts);
        last_pts = frame.pts;
        let import_started = Instant::now();
        match renderer.import_frame(&device, &queue, &frame.frame, reuse.take()) {
            Ok(tex) => {
                let imported = import_started.elapsed().as_secs_f64() * 1000.0;
                let _ = device.poll(wgpu::PollType::wait_indefinitely());
                let detiled = import_started.elapsed().as_secs_f64() * 1000.0;
                import_ms.push(imported);
                detile_ms.push(detiled - imported);
                let render_started = Instant::now();
                if tex.is_zero_copy() {
                    zero_copy_frames += 1;
                } else {
                    copied_frames += 1;
                }
                let serial = player.scheduler().frame_serial();
                meter.clock_held(
                    player.scheduler().awaited_audio_position().is_some(),
                    play_start.elapsed().as_secs_f64(),
                );
                let due = Some((frame.pts.as_secs_f64(), player.position().as_secs_f64()));
                let pair = match deinterlace {
                    crate::playback_plan::Deinterlace::Fields {
                        method,
                        bottom_first,
                    } => match renderer.field_pair(
                        &device,
                        &queue,
                        &tex,
                        previous.as_ref(),
                        method,
                        bottom_first,
                    ) {
                        Ok(pair) => Some(pair),
                        Err(e) => {
                            field_failure.get_or_insert_with(|| e.to_string());
                            None
                        }
                    },
                    crate::playback_plan::Deinterlace::None => None,
                };
                match pair {
                    Some(pair) => {
                        let field = fields.show(&pair, false);
                        first_field_ms.push(field.field_ms);
                        present_ms.push(field.present_ms);
                        centre = field.centre.or(centre);
                        meter.drawn_field(serial, false, play_start.elapsed().as_secs_f64(), due);
                        pending_second = field_interval.map(|i| (pair, serial, Instant::now() + i));
                    }
                    None => {
                        let present_started = Instant::now();
                        centre = target
                            .present(&device, &queue, |pass| renderer.draw(pass, &tex))
                            .or(centre);
                        present_ms.push(present_started.elapsed().as_secs_f64() * 1000.0);
                        meter.drawn_frame(serial, play_start.elapsed().as_secs_f64(), due);
                    }
                }
                render_ms.push(render_started.elapsed().as_secs_f64() * 1000.0);
                reuse = match deinterlace {
                    crate::playback_plan::Deinterlace::None => Some(tex),
                    crate::playback_plan::Deinterlace::Fields { .. } => previous.replace(tex),
                };
            }
            Err(e) => {
                failure = Some(format!("render: {e}"));
                break;
            }
        }
    }
    let decoded = player.scheduler().frame_serial();
    let sync = player.sync_metrics_snapshot();
    let handle = player.audio_handle().clone();
    let output = handle.output_report();
    let status = handle.status();
    let validation = errors.lock().unwrap_or_else(|p| p.into_inner()).clone();
    let shown = meter.reading(decoded);
    let mut report = Report {
        json: json!({
            "source": redact_credentials(source),
            "plan": plan_json(&planned),
            "adapter": {
                "name": adapter.get_info().name,
                "pci_bus": adapter.get_info().device_pci_bus_id,
                "backend": format!("{:?}", adapter.get_info().backend),
            },
            "opened_ms": opened_ms,
            "open_phases_ms": {
                "opened": opened_ms,
                "first_frame": first_frame_ms,
                "first_frame_after_open": first_frame_ms.map(|f| f - opened_ms),
                "first_sound": first.as_ref().map(|f| f.time_to_first_sound_ms),
            },
            "variant_height_requested": options.probe.variant_height,
            "variant_switches": variant_switches_json(&player),
            "decoder_attempts": player.decoder_pick().map(|p| {
                p.attempts
                    .iter()
                    .map(|a| json!({ "decoder": a.decoder, "device": a.device, "ok": a.ok, "result": a.result }))
                    .collect::<Vec<_>>()
            }),
            "time_to_first_sound_ms": first.as_ref().map(|f| f.time_to_first_sound_ms),
            "bytes_read_before_first_sound": first.as_ref().and_then(|f| f.bytes_read_before_first_sound),
            "open_ms": first.as_ref().map(|f| f.open_ms),
            "first_block_ms": first.as_ref().map(|f| f.first_block_ms),
            "prepared": prepared,
            "hardware_disabled": hardware_disabled,
            "decode_path": format!("{:?}", path.as_ref().map(|p| &p.path)),
            "decode_path_reason": format!("{:?}", path.as_ref().map(|p| &p.reason)),
            "pause": pause_state.json(),
            "rewind": rewind.json(),
            "first_frame_ms": first_frame_ms,
            "last_pts_s": last_pts.as_secs_f64(),
            "stage_timings_ms": {
                "pull_ms": percentiles(&pull_ms),
                "import_ms": percentiles(&import_ms),
                "detile_ms": percentiles(&detile_ms),
                "first_field_ms": percentiles(&first_field_ms),
                "second_field_ms": percentiles(&second_field_ms),
                "present_ms": percentiles(&present_ms),
                "render_ms": percentiles(&render_ms),
            },
            "deinterlace": {
                "plan": deinterlace_json(deinterlace),
                "route": matches!(deinterlace, crate::playback_plan::Deinterlace::Fields { .. })
                    .then(|| format!("{field_route:?}")),
                "output_size": target.size(),
                "fields": meter.field_reading().map(|f| json!({
                    "fields_shown": f.fields_shown,
                    "second_fields_missed": f.fields_missed,
                    "interval_p50_ms": f.interval_p50_ms,
                    "interval_p95_ms": f.interval_p95_ms,
                    "interval_max_ms": f.interval_max_ms,
                })),
                "failure": field_failure,
            },
            "video": shown.map(|s| json!({
                "frames_decoded": s.decoded,
                "frames_shown": s.shown,
                "frames_never_shown": s.unseen,
                "frames_held": s.held,
                "expected_held": s.expected_held,
                "unexpected_held": s.unexpected_held,
                "refresh_hz": s.refresh_hz,
                "held": meter.held_frames.iter().map(|h| json!({
                    "pts_s": h.pts_s,
                    "shown_at_s": h.shown_at_s,
                    "interval_ms": h.interval_ms,
                    "late_ms": h.late_ms,
                })).collect::<Vec<_>>(),
                "shown_fps": s.shown_fps,
                "interval_p50_ms": s.interval_p50_ms,
                "interval_p95_ms": s.interval_p95_ms,
                "interval_max_ms": s.interval_max_ms,
                "startup_hold_ms": s.startup_hold_ms,
                "clock_wait_ms": s.clock_wait_ms,
                "source_fps": s.source_fps,
            })),
            "av_sync": {
                "using_audio_clock": sync.using_audio_clock,
                "offset_now_ms": sync.current_drift_us as f64 / 1000.0,
                "offset_avg_abs_ms": sync.avg_drift_us as f64 / 1000.0,
                "offset_max_ahead_ms": sync.max_drift_ahead_us as f64 / 1000.0,
                "offset_max_behind_ms": sync.max_drift_behind_us as f64 / 1000.0,
                "out_of_sync_frames": sync.out_of_sync_count,
                "samples": sync.sample_count,
            },
            "speed": speed_meter.report(options.speed),
            "audio": {
                "null_output": options.null_audio,
                "largest_callback_ms": handle.largest_callback().as_secs_f64() * 1000.0,
                "monotonic": {
                    "backward_jumps": handle.played_order_violations(),
                    "worst_jump_us": handle.played_order_worst_us(),
                    "repeat_trimmed_samples": handle.repeat_trimmed_samples(),
                },
                "available": handle.is_available(),
                "device": output.as_ref().map(|o| o.device.clone()),
                "underruns": output.as_ref().map(|o| o.underruns).unwrap_or(sync.underrun_count),
                "queued_ms": output.as_ref().map(|o| o.queued_ms),
                "error": status.error,
                "codec": status.codec,
                "source_rate": status.source_rate,
                "source_channels": status.source_channels,
                "tap": {
                    "sample_rate": tap_info.sample_rate,
                    "channels": tap_info.channels,
                    "dropped": tap_info.dropped,
                },
            },
            "audio_switch": switch_state.json(&player),
            "ten_bit_in_half_float_planes": renderer.ten_bit_in_half_float_planes(),
            "frames_imported_zero_copy": zero_copy_frames,
            "frames_copied_through_cpu": copied_frames,
            "cuda_bridge": cuda_bridge_json(&renderer),
            "tone_mapped": params.and_then(|p| p.tone).map(|t| t.tone_map),
            "display": display_kind_label(display.kind),
            "centre_pixel_rgba": centre,
            "gpu_validation_errors": validation,
            "failure": failure.or_else(|| rewind.failure()),
            "notes": probed.notes,
        }),
    };
    report.json["audio"]["played"] = played_json(&player);
    report.json["subtitles"] = cues.as_ref().map_or(Value::Null, |c| c.json());
    report.json["audio"]["host"] = json!(audio_host_name());
    report.json["decoder"] = decoder_pair;
    report.json["hls"] = hls_json(player.media_info().hls);
    report.json["rebuffers"] = json!(rebuffers.count);
    report.json["rebuffer_seconds"] = json!(rebuffers.total(Instant::now()).as_secs_f64());
    Ok(report)
}

#[cfg(all(device_audio_backend, target_os = "linux"))]
pub fn measure_audio(
    seconds_per_size: u64,
    history_file: Option<&std::path::Path>,
) -> Result<Report, String> {
    use cpal::traits::HostTrait;
    let host = crate::audio_output::system_host();
    let device = crate::audio_output::open_output_device(&host)?;
    let name = crate::audio_output::device_name_of(&device);
    let trials = crate::audio_buffer::measure_device(device, seconds_per_size, |_| {})?;
    let mut history = crate::audio_buffer::load_history(history_file);
    history.devices.insert(name.clone(), trials.clone());
    if let Some(path) = history_file {
        crate::audio_buffer::save_history(path, &history)?;
    }
    let range = host
        .default_output_device()
        .and_then(|d| crate::capabilities::sink_range(&d).ok())
        .and_then(|r| r.buffer_frames);
    let decision = crate::audio_buffer::decide(&name, range, &history);
    Ok(Report {
        json: json!({
            "device": name,
            "seconds_per_size": seconds_per_size,
            "trials": trials.iter().map(|t| json!({"frames": t.frames, "underruns": t.underruns})).collect::<Vec<_>>(),
            "decision": format!("{:?}", decision.choice),
            "reason": decision.reason,
            "saved": history_file.is_some(),
        }),
    })
}

#[cfg(not(all(device_audio_backend, target_os = "linux")))]
pub fn measure_audio(
    _seconds_per_size: u64,
    _history_file: Option<&std::path::Path>,
) -> Result<Report, String> {
    Err("measure-audio needs the device-audio feature".into())
}

#[cfg(all(target_os = "linux", target_pointer_width = "64", feature = "hwmedia"))]
fn cuda_bridge_json(renderer: &crate::gpu_video::VideoRenderer) -> Value {
    match renderer.cuda_bridge_stats() {
        Some(s) => json!({
            "opaque_fd_frames": s.opaque_frames,
            "pinned_cpu_frames": s.pinned_cpu_frames,
            "refusals": s.refusals,
            "last_refusal": s.last_refusal,
        }),
        None => Value::Null,
    }
}

#[cfg(not(all(target_os = "linux", target_pointer_width = "64", feature = "hwmedia")))]
fn cuda_bridge_json(_renderer: &crate::gpu_video::VideoRenderer) -> Value {
    Value::Null
}

fn played_json(player: &crate::player::CorePlayer) -> Value {
    let handle = player.audio_handle();
    json!({
        "output": player.audio_out().map(|o| o.display()),
        "bitstream_refusal": handle.status().bitstream_refusal,
        "position_s": handle.position().as_secs_f64(),
    })
}

fn variant_switches_json(player: &crate::player::CorePlayer) -> Value {
    let info = player.media_info();
    let switches = player.variant_switches();
    let recent: Vec<Value> = switches
        .recent
        .iter()
        .map(|s| {
            json!({
                "from": s.from,
                "to": s.to,
                "why": s.why,
                "took_ms": s.took.as_secs_f64() * 1000.0,
                "at_s": s.at.map(|at| at.as_secs_f64()),
                "refused": s.refused,
            })
        })
        .collect();
    json!({
        "live": info.live,
        "active": info.active_variant,
        "variants": info
            .variants
            .iter()
            .map(|v| json!({ "index": v.index, "height": v.height, "bitrate": v.bitrate }))
            .collect::<Vec<_>>(),
        "switched": switches.switched,
        "refused": switches.refused,
        "recent": recent,
    })
}

fn percentiles(samples: &[f64]) -> Value {
    if samples.is_empty() {
        return Value::Null;
    }
    let mut sorted = samples.to_vec();
    sorted.sort_by(|a, b| a.total_cmp(b));
    let at = |q: f64| {
        sorted
            .get(((sorted.len() - 1) as f64 * q).round() as usize)
            .copied()
            .unwrap_or(0.0)
    };
    json!({ "p50": at(0.5), "p95": at(0.95), "frames": sorted.len() })
}

fn read_centre(device: &wgpu::Device, readback: &wgpu::Buffer) -> Option<[u8; 4]> {
    let slice = readback.slice(..);
    let (tx, rx) = std::sync::mpsc::channel();
    slice.map_async(wgpu::MapMode::Read, move |r| {
        let _ = tx.send(r);
    });
    device.poll(wgpu::PollType::wait_indefinitely()).ok()?;
    rx.recv().ok()?.ok()?;
    let data = slice.get_mapped_range().ok()?;
    let px = [*data.first()?, *data.get(1)?, *data.get(2)?, *data.get(3)?];
    drop(data);
    readback.unmap();
    Some(px)
}

const PROBE_TARGET_SIZE: (u32, u32) = (64, 64);

struct ProbeTarget {
    texture: wgpu::Texture,
    view: wgpu::TextureView,
    readback: wgpu::Buffer,
}

impl ProbeTarget {
    fn new(device: &wgpu::Device, (width, height): (u32, u32)) -> ProbeTarget {
        let texture = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("probe target"),
            size: wgpu::Extent3d {
                width: width.max(1),
                height: height.max(1),
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba8Unorm,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
            view_formats: &[],
        });
        let view = texture.create_view(&Default::default());
        let readback = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("probe centre pixel"),
            size: u64::from(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT),
            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
            mapped_at_creation: false,
        });
        ProbeTarget {
            texture,
            view,
            readback,
        }
    }

    fn size(&self) -> [u32; 2] {
        [self.texture.width(), self.texture.height()]
    }

    fn present(
        &self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        draw: impl FnOnce(&mut wgpu::RenderPass<'_>),
    ) -> Option<[u8; 4]> {
        let mut enc = device.create_command_encoder(&Default::default());
        {
            let mut pass = enc.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("probe present"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &self.view,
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
            draw(&mut pass);
        }
        enc.copy_texture_to_buffer(
            wgpu::TexelCopyTextureInfo {
                texture: &self.texture,
                mip_level: 0,
                origin: wgpu::Origin3d {
                    x: self.texture.width() / 2,
                    y: self.texture.height() / 2,
                    z: 0,
                },
                aspect: wgpu::TextureAspect::All,
            },
            wgpu::TexelCopyBufferInfo {
                buffer: &self.readback,
                layout: wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT),
                    rows_per_image: Some(1),
                },
            },
            wgpu::Extent3d {
                width: 1,
                height: 1,
                depth_or_array_layers: 1,
            },
        );
        queue.submit([enc.finish()]);
        read_centre(device, &self.readback)
    }
}

struct FieldShown {
    field_ms: f64,
    present_ms: f64,
    centre: Option<[u8; 4]>,
}

struct FieldPresenter<'a> {
    renderer: &'a crate::gpu_video::VideoRenderer,
    device: &'a wgpu::Device,
    queue: &'a wgpu::Queue,
    target: &'a ProbeTarget,
    route: crate::gpu_video::FieldRoute,
    picture: Option<crate::gpu_video::VideoTexture>,
}

impl FieldPresenter<'_> {
    fn show(&mut self, pair: &crate::gpu_video::FieldPair, second: bool) -> FieldShown {
        let (renderer, device, queue, target) =
            (self.renderer, self.device, self.queue, self.target);
        let started = Instant::now();
        match self.route {
            crate::gpu_video::FieldRoute::Direct => {
                let centre = target.present(device, queue, |pass| {
                    renderer.draw_field(pass, pair, second)
                });
                FieldShown {
                    field_ms: started.elapsed().as_secs_f64() * 1000.0,
                    present_ms: 0.0,
                    centre,
                }
            }
            crate::gpu_video::FieldRoute::Picture => {
                let stale = self
                    .picture
                    .as_ref()
                    .is_none_or(|p| p.dimensions() != pair.dimensions());
                if stale {
                    self.picture = Some(renderer.field_picture(device, pair));
                }
                let Some(out) = self.picture.as_ref() else {
                    return FieldShown {
                        field_ms: 0.0,
                        present_ms: 0.0,
                        centre: None,
                    };
                };
                let mut enc = device.create_command_encoder(&Default::default());
                renderer.render_field_picture(&mut enc, pair, second, out);
                queue.submit([enc.finish()]);
                let _ = device.poll(wgpu::PollType::wait_indefinitely());
                let field_ms = started.elapsed().as_secs_f64() * 1000.0;
                let presented = Instant::now();
                let centre = target.present(device, queue, |pass| renderer.draw(pass, out));
                FieldShown {
                    field_ms,
                    present_ms: presented.elapsed().as_secs_f64() * 1000.0,
                    centre,
                }
            }
        }
    }
}
