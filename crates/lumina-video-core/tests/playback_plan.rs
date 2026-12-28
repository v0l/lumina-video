use lumina_video_core::audio_buffer::{BufferChoice, BufferHistory, Trial};
use lumina_video_core::audio_passthrough::{
    hdmi_route, platform_route, platform_route_to, spdif_route, DescriptorDetail, Eld,
    PassthroughRoute, Support,
};
#[path = "sink_support/mod.rs"]
mod sink_support;
use lumina_video_core::audio_policy::{AudioCodec, OutputPreference, Route, SinkCaps, TrackDesc};
use lumina_video_core::colour::{
    ColourInfo, DisplayCaps, DisplayKind, OutputEncoding, Primaries, ToneMap, Transfer,
};
use lumina_video_core::display_probe::SurfaceHdr;
use lumina_video_core::playback_plan::SurfaceOffer;
use lumina_video_core::playback_plan::AUDIO_PASSTHROUGH_STAGE;
use lumina_video_core::playback_plan::{
    candidate_cost, options, plan, AudioSource, ColourPath, DecoderCaps, Deinterlace,
    DeinterlaceCaps, DeinterlaceMethod, DisplayModes, FieldOrder, FrameRoute, GpuCaps, OptionState,
    PlaneFormat, PlaybackInputs, RouteCost, SinkRange, StageName, VideoPlan, VideoSource,
    FIELD_TEXTURES, PIXELS_PER_MEGAPIXEL,
};
use sink_support::platform_audio;

const CODECS: [&str; 3] = ["h264", "hevc", "av1"];
const DEPTHS: [u8; 3] = [8, 10, 12];
const SIZES: [(u32, u32); 3] = [(1920, 1080), (3840, 2160), (7680, 4320)];
const RATES: [f32; 3] = [24.0, 25.0, 59.94];
const FIELD_ORDERS: [FieldOrder; 4] = [
    FieldOrder::Unknown,
    FieldOrder::Progressive,
    FieldOrder::TopFirst,
    FieldOrder::BottomFirst,
];

fn colours(depth: u8) -> Vec<ColourInfo> {
    let sdr = ColourInfo {
        primaries: Primaries::Bt709,
        transfer: Transfer::Bt709,
        bit_depth: depth,
        ..Default::default()
    };
    let pq = ColourInfo {
        primaries: Primaries::Bt2020,
        transfer: Transfer::Pq,
        bit_depth: depth,
        width: 3840,
        ..Default::default()
    };
    let hlg = ColourInfo {
        transfer: Transfer::Hlg,
        ..pq.clone()
    };
    vec![sdr, pq, hlg]
}

fn sources() -> Vec<VideoSource> {
    let mut out = Vec::new();
    for codec in CODECS {
        for depth in DEPTHS {
            for (width, height) in SIZES {
                for field_order in FIELD_ORDERS {
                    for colour in colours(depth) {
                        for frame_rate in RATES {
                            out.push(VideoSource {
                                codec: codec.into(),
                                width,
                                height,
                                frame_rate,
                                field_order,
                                colour: colour.clone(),
                            });
                        }
                    }
                }
            }
        }
    }
    out
}

fn decoder(name: &str, hardware: bool, codec: &str, depths: &[u8], side: u32) -> DecoderCaps {
    DecoderCaps {
        name: name.into(),
        hardware,
        codec: codec.into(),
        max_width: side,
        max_height: side,
        bit_depths: depths.to_vec(),
        native: vec![],
        pci_bus_id: None,
        decode_ms_per_frame: None,
        decode_spread_ms: None,
        decode_source: None,
        cpu_share: if hardware { Some(0.0) } else { None },
    }
}

fn software_all() -> Vec<DecoderCaps> {
    CODECS
        .iter()
        .map(|c| decoder(&format!("software {c}"), false, c, &[8, 10, 12], 8192))
        .collect()
}

fn decoder_sets() -> Vec<(&'static str, Vec<DecoderCaps>, bool)> {
    let mut hw_hevc10 = vec![decoder("hw hevc", true, "hevc", &[8, 10], 4096)];
    hw_hevc10.extend(software_all());
    let mut hw_h264 = vec![decoder("hw h264", true, "h264", &[8], 4096)];
    hw_h264.extend(software_all());
    vec![
        ("software only", software_all(), true),
        ("hw hevc and software", hw_hevc10, true),
        ("hw h264 8 bit and software", hw_h264, true),
        (
            "hw hevc only",
            vec![decoder("hw hevc", true, "hevc", &[8, 10], 4096)],
            false,
        ),
        ("none", vec![], false),
    ]
}

fn gpus() -> Vec<GpuCaps> {
    let mut out = Vec::new();
    for norm16 in [false, true] {
        for rgb10 in [false, true] {
            for side in [2048, 16384] {
                out.push(GpuCaps {
                    name: format!("gpu norm16={norm16} rgb10={rgb10} side={side}"),
                    texture_format_16bit_norm: norm16,
                    external_memory_fd: true,
                    drm_format_modifier: true,
                    rgb10a2_surface: rgb10,
                    max_texture_dimension: side,
                    dmabuf_import: Err("no import".into()),
                    detile_ms_per_megapixel: None,
                    detile_spread_ms_per_megapixel: None,
                    upload_8bit_ms_per_megapixel: None,
                    upload_8bit_spread_ms_per_megapixel: None,
                    upload_10bit_ms_per_megapixel: None,
                    upload_10bit_spread_ms_per_megapixel: None,
                    draw_ms_per_megapixel: None,
                    draw_spread_ms_per_megapixel: None,
                    sand_detile: true,
                    cuda_bridge: true,
                    pci_bus_id: None,
                });
            }
        }
    }
    out
}

fn displays() -> Vec<DisplayModes> {
    let mut out = Vec::new();
    for caps in [
        DisplayCaps::sdr(),
        DisplayCaps::hdr10(600.0),
        DisplayCaps::hlg(600.0),
    ] {
        for refresh in [vec![], vec![60000, 50000, 120000, 24000]] {
            for deep in [vec![8], vec![8, 10, 12]] {
                for surface in [
                    None,
                    Some(SurfaceOffer::default()),
                    Some(SurfaceOffer {
                        hdr: SurfaceHdr {
                            pq: true,
                            hlg: true,
                            scrgb: false,
                        },
                        formats: vec!["Rgb10a2Unorm".into()],
                        output_now: None,
                        fullscreen: false,
                    }),
                ] {
                    out.push(DisplayModes {
                        caps,
                        surface,
                        refresh_mhz: refresh.clone(),
                        link_bit_depths: deep.clone(),
                    });
                }
            }
        }
    }
    out
}

fn sink_for_audio() -> SinkRange {
    SinkRange {
        name: "matrix sink".into(),
        caps: SinkCaps::pcm(2),
        rates: None,
        buffer_frames: None,
    }
}

fn base(video: Option<VideoSource>) -> PlaybackInputs {
    PlaybackInputs {
        video,
        audio: None,
        video_decoders: vec![],
        audio_decoders: vec![],
        gpu: gpus().remove(0),
        display: displays().remove(0),
        sink: sink_for_audio(),
        sink_unread: None,
        preference: OutputPreference::Auto,
        preferred_language: None,
        buffer_history: Default::default(),
        decoders_not_offered: vec![],
        deinterlacer: DeinterlaceCaps {
            sampled_textures_per_stage: FIELD_TEXTURES,
            adaptive_ms_per_megapixel: None,
        },
        passthrough_routes: vec![],
        player_output: None,
        decoder_override: None,
    }
}

fn output_in(
    mode: lumina_video_core::display_probe::OutputMode,
) -> lumina_video_core::display_probe::OutputNow {
    use lumina_video_core::display_probe::OutputMode;
    lumina_video_core::display_probe::OutputNow {
        name: Some("DP-5".into()),
        mode,
        transfer: match mode {
            OutputMode::Sdr => "sRGB",
            OutputMode::Pq => "PQ",
            OutputMode::Hlg => "HLG",
        }
        .into(),
        max_nits: Some(400),
        reference_nits: Some(203),
    }
}

#[test]
fn hdr_is_held_back_only_in_a_window_on_an_output_that_is_not_in_that_hdr_mode() {
    use lumina_video_core::display_probe::OutputMode;
    let hdr_sources: Vec<VideoSource> = sources()
        .into_iter()
        .filter(|v| v.colour.bit_depth >= 10)
        .collect();
    assert!(!hdr_sources.is_empty());
    let gpu = gpus().into_iter().find(|g| g.rgb10a2_surface).unwrap();
    let decoders = decoder_sets().into_iter().find(|d| d.2).unwrap().1;
    let mut sent_hdr = 0usize;
    let mut held_back = 0usize;
    let mut switched_by_fullscreen = 0usize;
    for fullscreen in [false, true] {
        for caps in [DisplayCaps::hdr10(600.0), DisplayCaps::hlg(600.0)] {
            for now in [
                None,
                Some(OutputMode::Sdr),
                Some(OutputMode::Pq),
                Some(OutputMode::Hlg),
            ] {
                for v in &hdr_sources {
                    let mut inputs = base(Some(v.clone()));
                    inputs.video_decoders = decoders.clone();
                    inputs.gpu = gpu.clone();
                    inputs.display = DisplayModes {
                        caps,
                        surface: Some(SurfaceOffer {
                            hdr: SurfaceHdr {
                                pq: true,
                                hlg: true,
                                scrgb: false,
                            },
                            formats: vec!["Rgb10a2Unorm".into()],
                            output_now: now.map(output_in),
                            fullscreen,
                        }),
                        refresh_mhz: vec![],
                        link_bit_depths: vec![8, 10],
                    };
                    let planned = plan(&inputs, &[]);
                    let Some(Ok(video)) = planned.video else {
                        continue;
                    };
                    let out = video.render.output;
                    let hdr_out = matches!(out, OutputEncoding::Pq | OutputEncoding::Hlg);
                    let matches_mode = match now {
                        None => true,
                        Some(OutputMode::Sdr) => false,
                        Some(OutputMode::Pq) => out == OutputEncoding::Pq,
                        Some(OutputMode::Hlg) => out == OutputEncoding::Hlg,
                    };
                    assert!(
                        !hdr_out || matches_mode || fullscreen,
                        "{out:?} sent from a window to an output in {now:?} mode"
                    );
                    if fullscreen && caps.target != OutputEncoding::Srgb {
                        assert!(
                            hdr_out,
                            "fullscreen on an HDR display in {now:?} mode did not send HDR: {:?}",
                            planned.rejected
                        );
                        switched_by_fullscreen += usize::from(now == Some(OutputMode::Sdr));
                    }
                    if hdr_out {
                        sent_hdr += 1;
                    } else if now.is_some() && caps.target != OutputEncoding::Srgb {
                        held_back += usize::from(planned.rejected.iter().any(|r| {
                            r.stage == "output"
                                && r.reason.contains("DP-5")
                                && r.reason.contains("window")
                        }));
                    }
                }
            }
        }
    }
    assert!(sent_hdr > 0, "no cell sent HDR at all");
    assert!(
        held_back > 0,
        "no cell named the window and the output mode as the reason"
    );
    assert!(
        switched_by_fullscreen > 0,
        "no cell sent HDR in fullscreen to an output still in SDR mode"
    );
}

#[test]
fn the_window_output_is_found_by_name_and_never_guessed_between_differing_outputs() {
    use lumina_video_core::display_probe::{output_of_window, OutputMode};
    let mut hdr = output_in(OutputMode::Pq);
    hdr.name = Some("HDMI-A-1".into());
    let both = [output_in(OutputMode::Sdr), hdr.clone()];
    assert_eq!(output_of_window(&both, Some("HDMI-A-1")), Some(&hdr));
    assert_eq!(output_of_window(&both, Some("DP-9")), None);
    assert_eq!(output_of_window(&both, None), None);
    assert_eq!(output_of_window(&both[..1], None), Some(&both[0]));
    let same = [output_in(OutputMode::Sdr), output_in(OutputMode::Sdr)];
    assert_eq!(output_of_window(&same, Some("DP-9")), Some(&same[0]));
    assert_eq!(output_of_window(&[], Some("DP-5")), None);
}

#[test]
fn no_option_of_any_video_cell_shows_a_code_name() {
    use lumina_video_core::playback_plan::{options, OptionState};
    let mut chosen_frames = 0usize;
    let decoders = decoder_sets();
    let gpus = gpus();
    let displays = displays();
    let first_display = &displays[0];
    let frame_cells = decoders
        .iter()
        .flat_map(|d| gpus.iter().map(move |g| (d, g, first_display)));
    let picture_cells = displays.iter().map(|d| (&decoders[0], &gpus[0], d));
    for (dec, gpu, display) in frame_cells.chain(picture_cells) {
        for v in sources() {
            let mut inputs = base(Some(v));
            inputs.video_decoders = dec.1.clone();
            inputs.gpu = gpu.clone();
            inputs.display = display.clone();
            for o in options(&plan(&inputs, &[])) {
                if o.state != OptionState::Chosen {
                    continue;
                }
                chosen_frames += usize::from(o.stage == "frames");
                for text in [&o.name, &o.reason] {
                    let code = text.contains(['{', '}', '_'])
                        || text.split_whitespace().any(|w| {
                            w.chars().skip(1).any(char::is_uppercase)
                                && w.chars().any(char::is_lowercase)
                        });
                    assert!(!code, "a code name is shown to the user: {o:?}");
                }
            }
        }
    }
    assert!(chosen_frames > 0);
}

#[test]
fn every_video_cell_has_a_route_or_a_reasoned_refusal_and_never_a_value_not_offered() {
    let sources = sources();
    let mut cells = 0usize;
    let mut refused = 0usize;
    for dec in decoder_sets() {
        for gpu in gpus() {
            for display in displays() {
                for v in &sources {
                    cells += 1;
                    let mut inputs = base(Some(v.clone()));
                    inputs.video_decoders = dec.1.clone();
                    inputs.gpu = gpu.clone();
                    inputs.display = display.clone();
                    let full = plan(&inputs, &[]);
                    let depth = v.colour.bit_depth;
                    match full.video.unwrap() {
                        Err(r) => {
                            refused += 1;
                            assert!(!r.reason.is_empty());
                            if r.stage == "texture" {
                                assert!(v.width > gpu.max_texture_dimension);
                                continue;
                            }
                            assert!(!dec.2 || false, "{} refused {:?}: {}", dec.0, v, r.reason);
                            assert!(!inputs.video_decoders.iter().any(|d| {
                                d.codec == v.codec
                                    && d.bit_depths.contains(&depth)
                                    && d.max_width >= v.width
                                    && d.max_height >= v.height
                            }));
                        }
                        Ok(p) => {
                            assert!(inputs.video_decoders.contains(&p.decoder));
                            assert!(p.decoder.bit_depths.contains(&depth));
                            assert!(p.decoder.max_width >= v.width);
                            if !p.decoder.hardware {
                                assert!(!inputs.video_decoders.iter().any(|d| {
                                    d.hardware
                                        && d.codec == v.codec
                                        && d.bit_depths.contains(&depth)
                                        && d.max_width >= v.width
                                        && d.max_height >= v.height
                                }));
                            }
                            if depth == 8 {
                                assert_eq!(p.planes, [PlaneFormat::R8, PlaneFormat::Rg8]);
                            } else if gpu.texture_format_16bit_norm {
                                assert_eq!(p.colour_path, ColourPath::PassThrough);
                                assert_eq!(
                                    p.planes,
                                    [PlaneFormat::R16Unorm, PlaneFormat::Rg16Unorm]
                                );
                            } else {
                                assert_eq!(p.colour_path, ColourPath::TenBitInHalfFloat);
                                assert_eq!(
                                    p.planes,
                                    [PlaneFormat::R16Float, PlaneFormat::Rg16Float]
                                );
                                assert!(full.rejected.iter().any(|r| r.stage == "texture"));
                            }
                            if matches!(p.render.output, OutputEncoding::Pq | OutputEncoding::Hlg) {
                                assert!(gpu.rgb10a2_surface);
                                assert!(display
                                    .surface
                                    .as_ref()
                                    .is_some_and(|s| s.hdr.pq || s.hdr.hlg));
                                assert!(display.link_bit_depths.iter().any(|d| *d >= 10));
                                assert_ne!(display.caps.kind, DisplayKind::Sdr);
                            }
                            let hdr = matches!(
                                v.colour.resolved().transfer,
                                Transfer::Pq | Transfer::Hlg
                            );
                            if hdr && p.render.output == OutputEncoding::Srgb {
                                assert!(matches!(
                                    p.render.tone_map,
                                    ToneMap::Bt2390 { .. } | ToneMap::HlgOotf { .. }
                                ));
                            }
                            if let Some(m) = p.refresh_mhz {
                                assert!(display.refresh_mhz.contains(&m));
                            }
                            let want = expected_deinterlace(v.field_order, FIELD_TEXTURES, false).0;
                            assert_eq!(p.deinterlace, want);
                            assert!(v.width <= gpu.max_texture_dimension);
                            assert_cheapest_chosen(
                                &inputs,
                                v,
                                depth,
                                &p,
                                &format!("{} {v:?} {}", dec.0, gpu.name),
                            );
                        }
                    }
                    for r in &full.rejected {
                        assert!(!r.reason.is_empty() && !r.option.is_empty());
                    }
                }
            }
        }
    }
    assert_eq!(cells, 5 * 8 * 36 * 972);
    assert!(refused > 0);
}

fn assert_cheapest_chosen(
    inputs: &PlaybackInputs,
    v: &VideoSource,
    depth: u8,
    video: &VideoPlan,
    label: &str,
) {
    let gpu = &inputs.gpu;
    let any_estimate = gpu.detile_ms_per_megapixel.is_some()
        || gpu.upload_8bit_ms_per_megapixel.is_some()
        || gpu.upload_10bit_ms_per_megapixel.is_some()
        || gpu.draw_ms_per_megapixel.is_some()
        || inputs
            .video_decoders
            .iter()
            .any(|d| d.decode_ms_per_frame.is_some());
    if !any_estimate {
        assert!(video.decoder_cost.is_none(), "{label}");
        return;
    }
    let playable = |d: &&DecoderCaps| {
        d.refusal_for(&v.codec, Some(depth), v.width, v.height)
            .is_none()
    };
    let is_chosen = |d: &DecoderCaps| d.name == video.decoder.name;
    let elsewhere: Vec<(&DecoderCaps, Option<RouteCost>)> = inputs
        .video_decoders
        .iter()
        .filter(playable)
        .filter(|d| !is_chosen(d))
        .map(|d| (d, candidate_cost(d, v.width, v.height, depth, &inputs.gpu)))
        .collect();
    assert!(
        inputs.video_decoders.iter().filter(playable).any(is_chosen),
        "{label}: the chosen decoder is not playable"
    );
    match &video.decoder_cost {
        Some(cost) => {
            for (other, other_cost) in &elsewhere {
                let Some(other_cost) = other_cost else {
                    continue;
                };
                let (a, b) = (cost.ms_per_frame(), other_cost.ms_per_frame());
                let within = (a - b).abs() <= cost.spread_ms() + other_cost.spread_ms();
                if !within {
                    assert!(
                        a < b,
                        "{label}: chose {} at {a:.1} ms per frame over {} at {b:.1} ms per frame",
                        video.decoder.name,
                        other.name
                    );
                } else {
                    let lower_cpu = match (cost.cpu_share, other_cost.cpu_share) {
                        (Some(ca), Some(cb)) => ca <= cb,
                        _ => video.decoder.hardware,
                    };
                    assert!(
                        lower_cpu,
                        "{label}: chose {} at {a:.1} ms (cpu {cost:?}) over {} at {b:.1} ms within spread",
                        video.decoder.name,
                        other.name
                    );
                }
            }
        }
        None => assert!(
            video.decoder.hardware || elsewhere.iter().all(|(_, cost)| cost.is_none()),
            "{label}: {} has no estimate while another playable route has one",
            video.decoder.name
        ),
    }
}

#[derive(Clone, Copy)]
struct CostShape {
    name: &'static str,
    detile: Option<f64>,
    detile_spread: f64,
    upload: Option<f64>,
    upload_spread: f64,
    draw: Option<f64>,
    draw_spread: f64,
    decode_ms: Option<f64>,
    decode_spread: f64,
    software_cpu: Option<f64>,
}

const COST_SHAPES: [CostShape; 8] = [
    CostShape {
        name: "pi upload",
        detile: Some(11.464),
        detile_spread: 0.5,
        upload: Some(9.25),
        upload_spread: 0.4,
        draw: Some(2.0),
        draw_spread: 0.2,
        decode_ms: Some(84.5),
        decode_spread: 3.0,
        software_cpu: Some(1.0),
    },
    CostShape {
        name: "software cheaper by decode alone",
        detile: Some(11.464),
        detile_spread: 0.2,
        upload: Some(1.0),
        upload_spread: 0.1,
        draw: Some(1.0),
        draw_spread: 0.1,
        decode_ms: Some(20.0),
        decode_spread: 1.0,
        software_cpu: Some(1.0),
    },
    CostShape {
        name: "equal within spread, different cpu share",
        detile: Some(11.0),
        detile_spread: 1.0,
        upload: Some(1.0),
        upload_spread: 0.2,
        draw: Some(1.0),
        draw_spread: 0.1,
        decode_ms: Some(82.0),
        decode_spread: 2.0,
        software_cpu: Some(1.0),
    },
    CostShape {
        name: "upload unknown",
        detile: Some(11.464),
        detile_spread: 0.2,
        upload: None,
        upload_spread: 0.0,
        draw: Some(1.0),
        draw_spread: 0.1,
        decode_ms: Some(30.0),
        decode_spread: 1.0,
        software_cpu: Some(1.0),
    },
    CostShape {
        name: "draw unknown",
        detile: Some(5.0),
        detile_spread: 0.2,
        upload: Some(2.0),
        upload_spread: 0.1,
        draw: None,
        draw_spread: 0.0,
        decode_ms: Some(30.0),
        decode_spread: 1.0,
        software_cpu: Some(0.5),
    },
    CostShape {
        name: "decode unknown",
        detile: Some(5.0),
        detile_spread: 0.2,
        upload: Some(2.0),
        upload_spread: 0.1,
        draw: Some(1.0),
        draw_spread: 0.1,
        decode_ms: None,
        decode_spread: 0.0,
        software_cpu: Some(1.0),
    },
    CostShape {
        name: "detile unknown",
        detile: None,
        detile_spread: 0.0,
        upload: Some(2.0),
        upload_spread: 0.1,
        draw: Some(1.0),
        draw_spread: 0.1,
        decode_ms: Some(30.0),
        decode_spread: 1.0,
        software_cpu: Some(1.0),
    },
    CostShape {
        name: "nothing measured",
        detile: None,
        detile_spread: 0.0,
        upload: None,
        upload_spread: 0.0,
        draw: None,
        draw_spread: 0.0,
        decode_ms: None,
        decode_spread: 0.0,
        software_cpu: None,
    },
];

fn cost_cell(
    v: &VideoSource,
    shape: CostShape,
    hardware: bool,
    import: Result<(), String>,
) -> PlaybackInputs {
    let mut inputs = base(Some(v.clone()));
    inputs.gpu.detile_ms_per_megapixel = shape.detile;
    inputs.gpu.detile_spread_ms_per_megapixel = Some(shape.detile_spread);
    inputs.gpu.upload_8bit_ms_per_megapixel = shape.upload;
    inputs.gpu.upload_8bit_spread_ms_per_megapixel = Some(shape.upload_spread);
    inputs.gpu.upload_10bit_ms_per_megapixel = shape.upload;
    inputs.gpu.upload_10bit_spread_ms_per_megapixel = Some(shape.upload_spread);
    inputs.gpu.draw_ms_per_megapixel = shape.draw;
    inputs.gpu.draw_spread_ms_per_megapixel = Some(shape.draw_spread);
    inputs.gpu.dmabuf_import = import;
    inputs.gpu.max_texture_dimension = 16384;
    inputs.video_decoders.clear();
    if hardware {
        let mut hw = decoder(&format!("hw {}", v.codec), true, &v.codec, &[8, 10], 8192);
        hw.native = vec!["DmaBuf".into()];
        inputs.video_decoders.push(hw);
    }
    let mut sw = decoder("software dec", false, &v.codec, &[8, 10], 16384);
    sw.decode_ms_per_frame = shape.decode_ms;
    sw.decode_spread_ms = Some(shape.decode_spread);
    sw.decode_source = shape
        .decode_ms
        .map(|_| "measured on this machine".to_string());
    sw.cpu_share = shape.software_cpu;
    inputs.video_decoders.push(sw);
    inputs
}

fn assert_cost_cell(inputs: &PlaybackInputs, v: &VideoSource, depth: u8, label: &str) {
    let planned = plan(inputs, &[]);
    match planned.video.as_ref().expect(label) {
        Ok(video) => {
            assert_cheapest_chosen(inputs, v, depth, video, label);
            let listed = options(&planned);
            let decoders: Vec<_> = listed.iter().filter(|o| o.stage == "decoder").collect();
            for o in &decoders {
                if o.state == OptionState::Refused {
                    assert!(!o.reason.is_empty(), "{label}: {o:?}");
                }
            }
            let chosen = decoders
                .iter()
                .find(|o| o.state == OptionState::Chosen)
                .expect(label);
            assert_eq!(chosen.cost, video.decoder_cost, "{label}");
            if let Some(cost) = &video.decoder_cost {
                assert!(
                    chosen.reason.contains("ms per frame"),
                    "{label}: {}",
                    chosen.reason
                );
                for stage in &cost.stages {
                    assert!(
                        !stage.source.is_empty(),
                        "{label}: a stage has no source: {stage:?}"
                    );
                }
            }
        }
        Err(r) => {
            assert!(!r.reason.is_empty(), "{label}");
            assert!(
                inputs.video_decoders.iter().all(|d| d
                    .refusal_for(&v.codec, Some(depth), v.width, v.height)
                    .is_some()),
                "{label}: refused {}",
                r.reason
            );
        }
    }
}

#[test]
fn every_cost_cell_chooses_the_cheapest_playable_route_or_refuses_with_a_reason() {
    let mut cells = 0usize;
    for shape in COST_SHAPES {
        for hardware in [true, false] {
            for import in [Ok(()), Err("no import".to_string())] {
                for &(width, height) in &SIZES {
                    for &frame_rate in &RATES {
                        for depth in [8u8, 10] {
                            for codec in ["h264", "hevc"] {
                                cells += 1;
                                let colour = colours(depth)
                                    .into_iter()
                                    .find(|c| matches!(c.transfer, Transfer::Pq))
                                    .unwrap();
                                let v = VideoSource {
                                    codec: codec.into(),
                                    width,
                                    height,
                                    frame_rate,
                                    field_order: FieldOrder::Progressive,
                                    colour,
                                };
                                let label = format!(
                                    "{} hardware={hardware} import={import:?} {codec} {depth} bit {width}x{height} at {frame_rate}",
                                    shape.name
                                );
                                let inputs = cost_cell(&v, shape, hardware, import.clone());
                                assert_cost_cell(&inputs, &v, depth, &label);
                            }
                        }
                    }
                }
            }
        }
    }
    assert_eq!(cells, COST_SHAPES.len() * 2 * 2 * 3 * 3 * 2 * 2);
}

#[test]
fn a_decoder_that_failed_at_open_is_removed_and_the_next_is_chosen() {
    let v = sources()
        .into_iter()
        .find(|v| v.codec == "hevc" && v.colour.bit_depth == 10)
        .unwrap();
    let mut inputs = base(Some(VideoSource {
        width: 1920,
        height: 1080,
        ..v
    }));
    inputs.video_decoders = decoder_sets().remove(1).1;
    let first = plan(&inputs, &[]).video.unwrap().unwrap().decoder;
    assert_eq!(first.name, "hw hevc");
    let listed = lumina_video_core::playback_plan::options(&plan(&inputs, &[]));
    assert!(
        listed.iter().any(|o| o.name == "software hevc"
            && o.state == lumina_video_core::playback_plan::OptionState::Alternative),
        "a decoder that would work is an available option: {listed:?}"
    );
    let full = plan(&inputs, &["hw hevc".to_string()]);
    assert_eq!(full.video.unwrap().unwrap().decoder.name, "software hevc");
    assert!(full
        .rejected
        .iter()
        .any(|r| r.option == "hw hevc" && r.reason.contains("failed at open")));
}

#[test]
fn hdr10_on_an_sdr_display_without_16_bit_textures_is_tone_mapped_on_half_float_planes() {
    let v = sources()
        .into_iter()
        .find(|v| {
            v.codec == "hevc"
                && v.colour.bit_depth == 10
                && v.colour.transfer == Transfer::Pq
                && v.field_order == FieldOrder::Progressive
                && v.width == 3840
        })
        .unwrap();
    let mut inputs = base(Some(v));
    inputs.video_decoders = software_all();
    inputs.gpu = gpus()
        .into_iter()
        .find(|g| !g.texture_format_16bit_norm && g.max_texture_dimension >= 16384)
        .unwrap();
    let p = plan(&inputs, &[]).video.unwrap().unwrap();
    assert_eq!(p.colour_path, ColourPath::TenBitInHalfFloat);
    assert!(matches!(p.render.tone_map, ToneMap::Bt2390 { .. }));
    assert_eq!(p.planes, [PlaneFormat::R16Float, PlaneFormat::Rg16Float]);
}

#[test]
fn an_unread_sink_is_named_in_the_plan_and_keeps_the_source_format() {
    let mut inputs = base(None);
    inputs.sink_unread = Some("the device lists no output configs".into());
    inputs.audio_decoders = vec![AudioCodec::Aac];
    inputs.audio = Some(AudioSource {
        tracks: vec![track_of(AudioCodec::Aac, 6)],
        sample_rate: 44100,
    });
    let full = plan(&inputs, &[]);
    let a = full.audio.unwrap().unwrap();
    assert_eq!(
        (a.rate, a.channels, a.buffer),
        (44100, 6, BufferChoice::DeviceDefault)
    );
    assert!(full
        .rejected
        .iter()
        .any(|r| r.stage == "audio sink" && r.reason.contains("could not read the sink")));
}

#[test]
fn a_surface_offering_only_bgra8_srgb_plans_sdr_and_names_what_it_offers() {
    let v = sources()
        .into_iter()
        .find(|v| v.colour.transfer == Transfer::Pq && v.colour.bit_depth == 10)
        .unwrap();
    let mut inputs = base(Some(v));
    inputs.video_decoders = software_all();
    inputs.display = DisplayModes {
        caps: DisplayCaps::hdr10(600.0),
        surface: Some(SurfaceOffer {
            hdr: SurfaceHdr::default(),
            formats: vec!["Bgra8Unorm SRGB".into()],
            output_now: None,
            fullscreen: false,
        }),
        refresh_mhz: vec![],
        link_bit_depths: vec![10],
    };
    let full = plan(&inputs, &[]);
    assert_eq!(
        full.video.unwrap().unwrap().render.output,
        OutputEncoding::Srgb
    );
    let row = full
        .rejected
        .iter()
        .find(|r| r.stage == "output")
        .expect("the output stage names why");
    assert!(row.reason.contains("Bgra8Unorm SRGB"), "{}", row.reason);
}

#[test]
fn an_unread_surface_never_promises_hdr_output() {
    let v = sources()
        .into_iter()
        .find(|v| v.colour.transfer == Transfer::Pq && v.colour.bit_depth == 10)
        .unwrap();
    let mut inputs = base(Some(v));
    inputs.video_decoders = software_all();
    inputs.display = DisplayModes {
        caps: DisplayCaps::hdr10(600.0),
        surface: None,
        refresh_mhz: vec![],
        link_bit_depths: vec![10],
    };
    let full = plan(&inputs, &[]);
    assert_eq!(
        full.video.unwrap().unwrap().render.output,
        OutputEncoding::Srgb
    );
    assert!(full
        .rejected
        .iter()
        .any(|r| r.stage == "output" && r.reason.contains("not read")));
}

fn track_of(codec: AudioCodec, channels: u32) -> TrackDesc {
    TrackDesc {
        index: 0,
        codec,
        channels,
        language: None,
        default: true,
        object_audio: false,
        description: false,
    }
}

fn tracks() -> Vec<TrackDesc> {
    let mut out = Vec::new();
    for codec in [
        AudioCodec::Aac,
        AudioCodec::Ac3,
        AudioCodec::Eac3,
        AudioCodec::Dts,
        AudioCodec::DtsHd,
        AudioCodec::TrueHd,
        AudioCodec::Opus,
        AudioCodec::Flac,
        AudioCodec::Pcm,
    ] {
        for channels in [1, 2, 6, 8] {
            out.push(TrackDesc {
                index: 0,
                codec,
                channels,
                language: None,
                default: true,
                object_audio: false,
                description: false,
            });
        }
    }
    out
}

fn sinks() -> Vec<SinkRange> {
    let mut out = Vec::new();
    for max_channels in [2, 6, 8] {
        for rates in [None, Some((44100, 48000)), Some((32000, 192000))] {
            for buffer_frames in [None, Some((128, 256)), Some((1, 8192)), Some((2048, 4096))] {
                for passthrough in [
                    vec![],
                    vec![AudioCodec::Ac3, AudioCodec::Eac3],
                    vec![
                        AudioCodec::Ac3,
                        AudioCodec::Eac3,
                        AudioCodec::Dts,
                        AudioCodec::TrueHd,
                        AudioCodec::DtsHd,
                    ],
                ] {
                    out.push(SinkRange {
                        name: "matrix sink".into(),
                        caps: SinkCaps {
                            max_channels,
                            passthrough,
                            bitstream_channels: vec![],
                        },
                        rates,
                        buffer_frames,
                    });
                }
            }
        }
    }
    out
}

fn histories() -> Vec<BufferHistory> {
    let trials = |list: &[(u32, u64)]| {
        let mut h = BufferHistory::default();
        h.devices.insert(
            "matrix sink".into(),
            list.iter()
                .map(|(frames, underruns)| Trial {
                    frames: *frames,
                    underruns: *underruns,
                })
                .collect(),
        );
        h
    };
    vec![
        BufferHistory::default(),
        trials(&[(64, 9), (128, 0), (256, 0)]),
        trials(&[(128, 4), (512, 2)]),
        trials(&[(2048, 0), (4096, 0)]),
    ]
}

#[test]
fn every_audio_cell_has_a_route_and_stays_inside_the_sink_ranges() {
    let all_decoders = vec![
        AudioCodec::Aac,
        AudioCodec::Ac3,
        AudioCodec::Eac3,
        AudioCodec::Dts,
        AudioCodec::DtsHd,
        AudioCodec::TrueHd,
        AudioCodec::Opus,
        AudioCodec::Flac,
        AudioCodec::Pcm,
    ];
    let mut cells = 0usize;
    for sink in sinks() {
        for t in tracks() {
            for rate in [22050u32, 44100, 48000, 96000] {
                for history in histories() {
                    cells += 1;
                    let mut inputs = base(None);
                    inputs.sink = sink.clone();
                    inputs.audio_decoders = all_decoders.clone();
                    inputs.buffer_history = history.clone();
                    inputs.audio = Some(AudioSource {
                        tracks: vec![t.clone()],
                        sample_rate: rate,
                    });
                    let full = plan(&inputs, &[]);
                    let a = full
                        .audio
                        .unwrap()
                        .unwrap_or_else(|r| panic!("{:?} {:?}: {}", sink, t, r.reason));
                    if a.choice.route == Route::Passthrough {
                        assert!(sink.caps.passthrough.contains(&t.codec));
                        assert_eq!(a.rate, rate, "a bitstream is never resampled");
                    } else if let Some((lo, hi)) = sink.rates {
                        assert!(a.rate >= lo && a.rate <= hi);
                    }
                    if a.choice.route == Route::Passthrough {
                        assert_eq!(a.channels, t.channels, "a bitstream keeps its channels");
                        assert!(a.channels >= 1);
                    } else {
                        assert!(a.channels >= 1 && a.channels <= sink.caps.max_channels);
                    }
                    match (a.buffer, sink.buffer_frames) {
                        (BufferChoice::Fixed(b), Some((lo, hi))) => {
                            assert!(b >= lo && b <= hi);
                            let clean: Vec<u32> = history
                                .devices
                                .get("matrix sink")
                                .map(|m| {
                                    m.iter()
                                        .filter(|t| {
                                            t.underruns == 0 && t.frames >= lo && t.frames <= hi
                                        })
                                        .map(|t| t.frames)
                                        .collect()
                                })
                                .unwrap_or_default();
                            if clean.is_empty() {
                                assert_eq!(b, lo.max(1));
                            } else {
                                assert!(clean.contains(&b));
                                assert!(clean.iter().all(|f| *f >= b));
                            }
                        }
                        (BufferChoice::Fixed(_), None) => panic!("a size picked with no range"),
                        (BufferChoice::DeviceDefault, range) => assert_eq!(range, None),
                    }
                    assert!(full.rejected.iter().any(|r| r.stage == "audio buffer"));
                    for r in &full.rejected {
                        assert!(!r.reason.is_empty());
                    }
                }
            }
        }
    }
    assert_eq!(cells, 108 * 36 * 4 * 4);
}

#[test]
fn a_track_nothing_can_decode_or_pass_through_is_refused_with_a_reason() {
    let mut inputs = base(None);
    inputs.audio = Some(AudioSource {
        tracks: vec![TrackDesc {
            index: 0,
            codec: AudioCodec::TrueHd,
            channels: 8,
            language: None,
            default: true,
            object_audio: false,
            description: false,
        }],
        sample_rate: 48000,
    });
    let r = plan(&inputs, &[]).audio.unwrap().unwrap_err();
    assert_eq!(r.stage, "audio route");
}

#[test]
fn the_option_list_names_the_chosen_route_its_alternatives_and_every_refusal() {
    use lumina_video_core::playback_plan::{options, OptionState};
    let mut inputs = base(None);
    inputs.sink.caps = SinkCaps::pcm(2);
    inputs.audio_decoders = MATRIX_DECODERS.to_vec();
    inputs.passthrough_routes = vec![hdmi("hdmi", &DD_ONLY_SOUNDBAR_SADS, DescriptorDetail::Read)];
    let mut ddp = track_of(AudioCodec::Eac3, 6);
    ddp.index = 1;
    inputs.audio = Some(AudioSource {
        tracks: vec![track_of(AudioCodec::Ac3, 6), ddp],
        sample_rate: 48_000,
    });
    let list = options(&plan(&inputs, &[]));
    let of = |state| -> Vec<String> {
        list.iter()
            .filter(|o| {
                o.state == state && o.stage.starts_with("audio") && o.stage != "audio buffer"
            })
            .map(|o| format!("{}: {}", o.name, o.reason))
            .collect()
    };
    assert_eq!(
        of(OptionState::Chosen),
        vec!["Dolby Digital, 6 channels, passthrough: via hdmi, 48000 Hz"]
    );
    assert_eq!(
        of(OptionState::Alternative),
        vec![
            "Dolby Digital, 6 channels, decode and downmix: ranked below the chosen route",
            "Dolby Digital Plus, 6 channels, decode and downmix: ranked below the chosen route",
        ]
    );
    assert_eq!(
        of(OptionState::Refused),
        vec!["Dolby Digital Plus passthrough via hdmi: the sink does not list Dolby Digital Plus"]
    );
    for o in &list {
        assert!(!o.name.is_empty() && !o.stage.is_empty(), "{o:?}");
    }

    inputs.audio_decoders = vec![];
    inputs.passthrough_routes = vec![];
    let refused = options(&plan(&inputs, &[]));
    assert!(refused
        .iter()
        .any(|o| o.state == OptionState::Refused && o.name == "audio" && !o.reason.is_empty()));
}

const MARANTZ_AVR_SADS: [u8; 21] = [
    0x0f, 0x7f, 0x07, 0x3d, 0x1e, 0xc0, 0x15, 0x07, 0x50, 0x5f, 0x7e, 0x03, 0x57, 0x06, 0x03, 0x67,
    0x7e, 0x03, 0x5f, 0x7e, 0x01,
];
const LG_TV_SADS: [u8; 18] = [
    0x0d, 0x7f, 0x07, 0x57, 0x17, 0x03, 0x15, 0x07, 0x50, 0x3d, 0x1e, 0xc0, 0x5f, 0x7e, 0x07, 0x67,
    0x04, 0x07,
];
const STEREO_MONITOR_SADS: [u8; 3] = [0x09, 0x07, 0x07];
const DD_ONLY_SOUNDBAR_SADS: [u8; 6] = [0x09, 0x07, 0x07, 0x15, 0x07, 0x50];

fn eld_of(sads: &[u8], speakers: u8) -> Eld {
    Eld {
        monitor_name: "sink".into(),
        connected: true,
        sads: sads.to_vec(),
        speakers,
        audio_sync_delay_ms: 0,
        detail: DescriptorDetail::Read,
    }
}

fn hdmi(name: &str, sads: &[u8], detail: DescriptorDetail) -> PassthroughRoute {
    let mut eld = eld_of(sads, 0x4f);
    eld.detail = detail;
    hdmi_route(name, "test", &eld)
}

fn pcm_platform() -> PassthroughRoute {
    platform_route(
        "platform",
        &[platform_audio("pcm_s16le", 6, &[48_000], None, None)],
    )
}

fn platform_entry(codec: &str, max_channels: u16) -> hwmedia::CodecCaps {
    platform_audio(codec, max_channels, &[48_000], None, None)
}

fn bitstream_platform() -> PassthroughRoute {
    platform_route(
        "platform",
        &[
            platform_entry("pcm_s16le", 6),
            platform_entry("ac3", 6),
            platform_entry("eac3", 8),
        ],
    )
}

fn tv_pipeline(lists: &[&str], unverified: bool) -> Vec<hwmedia::CodecCaps> {
    let mut out = vec![platform_entry("pcm_s16le", 2)];
    for codec in lists {
        let mut e = platform_entry(codec, if *codec == "eac3" { 8 } else { 6 });
        if *codec == "eac3" {
            e.object_audio = Some(true);
        }
        if unverified {
            e.unverified = Some("the TV's codec list was not read".into());
            e.max_channels = 0;
        }
        out.push(e);
    }
    out
}

fn tv_outputs() -> Vec<(&'static str, hwmedia::sink::SinkReading)> {
    vec![
        (
            "unread",
            hwmedia::sink::Reading::Unread("no luna-send".into()),
        ),
        ("speakers", sink_support::speakers("tv_speaker")),
        ("bluetooth", sink_support::no_bitstream("bt_soundbar")),
        ("optical", sink_support::spdif("external_optical")),
        (
            "earc marantz",
            sink_support::hdmi("external_arc", &eld_of(&MARANTZ_AVR_SADS, 0x4f), Some(true)),
        ),
        (
            "arc dd soundbar",
            sink_support::hdmi(
                "external_arc",
                &eld_of(&DD_ONLY_SOUNDBAR_SADS, 0x01),
                Some(false),
            ),
        ),
    ]
}

fn tv_route_sets() -> Vec<(String, Vec<PassthroughRoute>)> {
    let mut out = Vec::new();
    for (lists_name, lists) in [
        ("lists nothing", &[][..]),
        ("lists dd", &["ac3"][..]),
        ("lists dd ddp dts", &["ac3", "eac3", "dts"][..]),
    ] {
        for unverified in [false, true] {
            for (output_name, output) in tv_outputs() {
                out.push((
                    format!("tv {lists_name} unverified {unverified} to {output_name}"),
                    vec![platform_route_to(
                        "tv",
                        &tv_pipeline(lists, unverified),
                        &output,
                    )],
                ));
            }
        }
    }
    out
}

fn route_sets() -> Vec<(&'static str, Vec<PassthroughRoute>)> {
    vec![
        ("none", vec![]),
        (
            "stereo monitor",
            vec![hdmi("hdmi", &STEREO_MONITOR_SADS, DescriptorDetail::Read)],
        ),
        (
            "dd soundbar",
            vec![hdmi("hdmi", &DD_ONLY_SOUNDBAR_SADS, DescriptorDetail::Read)],
        ),
        (
            "lg tv",
            vec![hdmi("hdmi", &LG_TV_SADS, DescriptorDetail::Read)],
        ),
        (
            "marantz",
            vec![hdmi("hdmi", &MARANTZ_AVR_SADS, DescriptorDetail::Read)],
        ),
        (
            "marantz by eld text",
            vec![hdmi("hdmi", &MARANTZ_AVR_SADS, DescriptorDetail::Dropped)],
        ),
        ("spdif", vec![spdif_route("spdif")]),
        (
            "monitor and spdif",
            vec![
                hdmi("hdmi", &STEREO_MONITOR_SADS, DescriptorDetail::Read),
                spdif_route("spdif"),
            ],
        ),
        ("pcm platform", vec![pcm_platform()]),
        ("bitstream platform", vec![bitstream_platform()]),
        (
            "soundbar then marantz",
            vec![
                hdmi("bar", &DD_ONLY_SOUNDBAR_SADS, DescriptorDetail::Read),
                hdmi("avr", &MARANTZ_AVR_SADS, DescriptorDetail::Read),
            ],
        ),
    ]
}

const MATRIX_DECODERS: [AudioCodec; 9] = [
    AudioCodec::Aac,
    AudioCodec::Ac3,
    AudioCodec::Eac3,
    AudioCodec::Dts,
    AudioCodec::DtsHd,
    AudioCodec::TrueHd,
    AudioCodec::Opus,
    AudioCodec::Flac,
    AudioCodec::Pcm,
];

fn route_takes(
    route: &PassthroughRoute,
    t: &TrackDesc,
    rate: u32,
    preference: OutputPreference,
) -> bool {
    let Some(v) = t.codec.bitstream().and_then(|b| route.core_verdict(b)) else {
        return false;
    };
    let allowed = match &v.support {
        Support::Yes => true,
        Support::Unknown(_) => preference == OutputPreference::PreferPassthrough,
        Support::No(_) => false,
    };
    allowed && (v.rates_hz.is_empty() || v.rates_hz.contains(&rate))
}

struct Cell<'a> {
    set: &'a str,
    routes: &'a [PassthroughRoute],
    t: &'a TrackDesc,
    rate: u32,
    preference: OutputPreference,
    pcm_channels: u32,
    decoders: &'a [AudioCodec],
}

fn check_cell(c: Cell<'_>) -> bool {
    let Cell {
        set,
        routes,
        t,
        rate,
        preference,
        pcm_channels,
        decoders,
    } = c;
    let mut inputs = base(None);
    inputs.sink.caps = SinkCaps::pcm(pcm_channels);
    inputs.sink.rates = Some((44_100, 48_000));
    inputs.audio_decoders = decoders.to_vec();
    inputs.preference = preference;
    inputs.passthrough_routes = routes.to_vec();
    inputs.audio = Some(AudioSource {
        tracks: vec![t.clone()],
        sample_rate: rate,
    });
    let cell = format!(
        "{set} {t:?} {rate} {preference:?} pcm {pcm_channels} decoders {}",
        decoders.len()
    );
    let full = plan(&inputs, &[]);
    let taker = routes.iter().find(|r| route_takes(r, t, rate, preference));
    for r in &full.rejected {
        assert!(!r.reason.is_empty(), "{cell}");
    }
    let audio = match full.audio.unwrap() {
        Ok(a) => a,
        Err(refusal) => {
            assert!(
                decoders.is_empty() && taker.is_none(),
                "{cell}: {}",
                refusal.reason
            );
            assert!(!refusal.reason.is_empty());
            return false;
        }
    };
    let passed = audio.choice.route == Route::Passthrough;
    if passed {
        let via = audio
            .via
            .clone()
            .unwrap_or_else(|| panic!("{cell}: no route named"));
        let route = routes.iter().find(|r| r.name == via).unwrap();
        assert!(route_takes(route, t, rate, preference), "{cell} via {via}");
        assert_eq!(Some(&route.name), taker.map(|r| &r.name), "{cell}");
        assert_eq!((audio.rate, audio.channels), (rate, t.channels), "{cell}");
    } else {
        assert_eq!(audio.via, None, "{cell}");
        assert!(audio.channels <= pcm_channels, "{cell}");
        assert!((44_100..=48_000).contains(&audio.rate), "{cell}");
        assert!(!decoders.is_empty(), "{cell}");
    }
    if taker.is_some() && preference != OutputPreference::PreferPcm {
        assert_eq!(audio.choice.route, Route::Passthrough, "{cell}");
    }
    if taker.is_none() {
        assert_ne!(audio.choice.route, Route::Passthrough, "{cell}");
        if t.codec.is_bitstream() {
            assert!(
                full.rejected
                    .iter()
                    .any(|r| r.stage == AUDIO_PASSTHROUGH_STAGE),
                "{cell}: no reason given for not passing through"
            );
        }
    }
    passed
}

#[test]
fn every_passthrough_cell_plays_and_a_bitstream_leaves_only_on_a_route_that_takes_it() {
    let mut cells = 0usize;
    let mut passed_through = 0usize;
    for (set, routes) in route_sets() {
        for t in tracks() {
            for rate in [44_100u32, 48_000, 96_000] {
                for preference in OutputPreference::ALL {
                    for pcm_channels in [2u32, 6, 8] {
                        for decoders in [&MATRIX_DECODERS[..], &[][..]] {
                            cells += 1;
                            passed_through += usize::from(check_cell(Cell {
                                set,
                                routes: &routes,
                                t: &t,
                                rate,
                                preference,
                                pcm_channels,
                                decoders,
                            }));
                        }
                    }
                }
            }
        }
    }
    assert_eq!(cells, 11 * 36 * 3 * 3 * 3 * 2);
    assert!(passed_through > 0);
}

#[test]
fn every_tv_pipeline_and_sound_output_cell_plays_and_passes_only_what_both_take() {
    let mut cells = 0usize;
    let mut passed_through = 0usize;
    for (set, routes) in tv_route_sets() {
        for t in tracks() {
            for preference in OutputPreference::ALL {
                for decoders in [&MATRIX_DECODERS[..], &[][..]] {
                    cells += 1;
                    let passed = check_cell(Cell {
                        set: &set,
                        routes: &routes,
                        t: &t,
                        rate: 48_000,
                        preference,
                        pcm_channels: 2,
                        decoders,
                    });
                    passed_through += usize::from(passed);
                    let blocked_output = ["speakers", "bluetooth"].iter().any(|o| set.ends_with(o));
                    if blocked_output || set.contains("lists nothing") {
                        assert!(!passed, "{set} {t:?}");
                    }
                    if set.contains("unverified true") || set.ends_with("unread") {
                        assert!(
                            !passed || preference == OutputPreference::PreferPassthrough,
                            "{set} {t:?} {preference:?}"
                        );
                    }
                    if set.ends_with("arc dd soundbar") && passed {
                        assert_eq!(t.codec, AudioCodec::Ac3, "{set}");
                    }
                }
            }
        }
    }
    assert_eq!(cells, 36 * 36 * 3 * 2);
    assert!(passed_through > 0);
}

#[test]
fn a_passthrough_route_that_failed_at_open_is_removed_and_the_next_route_or_the_decoder_is_chosen()
{
    let mut inputs = base(None);
    inputs.sink.caps = SinkCaps::pcm(2);
    inputs.audio_decoders = vec![AudioCodec::Ac3];
    inputs.passthrough_routes = vec![
        hdmi("bar", &DD_ONLY_SOUNDBAR_SADS, DescriptorDetail::Read),
        hdmi("avr", &MARANTZ_AVR_SADS, DescriptorDetail::Read),
    ];
    inputs.audio = Some(AudioSource {
        tracks: vec![track_of(AudioCodec::Ac3, 6)],
        sample_rate: 48_000,
    });
    let via = |removed: &[&str]| {
        let removed: Vec<String> = removed.iter().map(|s| s.to_string()).collect();
        let full = plan(&inputs, &removed);
        let a = full.audio.unwrap().unwrap();
        (a.choice.route, a.via, full.rejected)
    };
    assert_eq!(via(&[]).1.as_deref(), Some("bar"));
    let (route, name, rejected) = via(&["bar"]);
    assert_eq!((route, name.as_deref()), (Route::Passthrough, Some("avr")));
    assert!(rejected
        .iter()
        .any(|r| r.option.ends_with("via bar") && r.reason.contains("failed at open")));
    let (route, name, _) = via(&["bar", "avr"]);
    assert_eq!((route, name), (Route::DecodeDownmix, None));
}

#[test]
fn a_sink_takes_a_bitstream_wider_than_it_lists_and_the_plan_says_it_maps_it_down() {
    let mut inputs = base(None);
    inputs.sink.caps = SinkCaps::pcm(6);
    inputs.audio_decoders = MATRIX_DECODERS.to_vec();
    inputs.passthrough_routes = vec![hdmi("hdmi", &LG_TV_SADS, DescriptorDetail::Read)];
    inputs.audio = Some(AudioSource {
        tracks: vec![track_of(AudioCodec::Eac3, 8)],
        sample_rate: 48_000,
    });
    let a = plan(&inputs, &[]).audio.unwrap().unwrap();
    assert_eq!(
        (a.choice.route, a.channels, a.via.as_deref()),
        (Route::Passthrough, 8, Some("hdmi"))
    );
    inputs.audio = Some(AudioSource {
        tracks: vec![track_of(AudioCodec::Ac3, 8)],
        sample_rate: 48_000,
    });
    let full = plan(&inputs, &[]);
    let a = full.audio.clone().unwrap().unwrap();
    assert_eq!(
        (a.choice.route, a.channels, a.via.as_deref()),
        (Route::Passthrough, 8, Some("hdmi"))
    );
    assert!(
        full.rejected.iter().any(|r| r.stage == "audio channels"
            && r.reason
                == "the sink lists 6 channels for Dolby Digital, it maps the rest down itself"),
        "{:?}",
        full.rejected
    );
}

#[test]
fn spdif_is_tried_only_when_the_user_prefers_passthrough_and_the_plan_says_so() {
    let mut inputs = base(None);
    inputs.audio_decoders = vec![AudioCodec::Dts];
    inputs.passthrough_routes = vec![spdif_route("spdif")];
    inputs.audio = Some(AudioSource {
        tracks: vec![track_of(AudioCodec::Dts, 6)],
        sample_rate: 48_000,
    });
    let auto = plan(&inputs, &[]);
    assert_eq!(
        auto.audio.unwrap().unwrap().choice.route,
        Route::DecodeDownmix
    );
    assert!(auto
        .rejected
        .iter()
        .any(|r| r.stage == AUDIO_PASSTHROUGH_STAGE
            && r.reason.contains("cannot be read")
            && r.reason.contains("Prefer passthrough")));
    inputs.preference = OutputPreference::PreferPassthrough;
    let a = plan(&inputs, &[]).audio.unwrap().unwrap();
    assert_eq!(
        (a.choice.route, a.via.as_deref()),
        (Route::Passthrough, Some("spdif"))
    );
}

fn dmabuf_decoder() -> DecoderCaps {
    let mut d = decoder("hw hevc", true, "hevc", &[8, 10], 4096);
    d.native = vec!["DmaBuf".into()];
    d
}

fn hevc10_inputs(import: Result<(), String>) -> PlaybackInputs {
    let v = sources()
        .into_iter()
        .find(|v| v.codec == "hevc" && v.colour.bit_depth == 10)
        .unwrap();
    let mut inputs = base(Some(VideoSource {
        width: 1920,
        height: 1080,
        ..v
    }));
    inputs.video_decoders = vec![dmabuf_decoder()];
    inputs.gpu.texture_format_16bit_norm = true;
    inputs.gpu.dmabuf_import = import;
    inputs
}

#[test]
fn a_gpu_whose_probe_import_failed_plans_cpu_copy_with_the_vulkan_error() {
    let inputs = hevc10_inputs(Err(
        "vkAllocateMemory import: ERROR_INVALID_EXTERNAL_HANDLE".into(),
    ));
    let planned = plan(&inputs, &[]);
    let rejected = planned
        .rejected
        .iter()
        .find(|r| r.stage == "frames")
        .expect("frames rejection");
    assert_eq!(
        rejected.reason,
        "dmabuf import refused: vkAllocateMemory import: ERROR_INVALID_EXTERNAL_HANDLE"
    );
    assert_eq!(planned.video.unwrap().unwrap().frames, FrameRoute::CpuCopy);
}

#[test]
fn a_gpu_whose_probe_import_passed_plans_the_dmabuf_route() {
    let planned = plan(&hevc10_inputs(Ok(())), &[]);
    assert!(planned.rejected.iter().all(|r| r.stage != "frames"));
    assert_eq!(planned.video.unwrap().unwrap().frames, FrameRoute::DmaBuf);
}

const NVDEC_BUS: &str = "0000:21:00.0";

fn nvdec_decoder(native: &[&str], bus: Option<&str>) -> DecoderCaps {
    let mut d = decoder("nvidia hevc", true, "hevc", &[8, 10], 8192);
    d.native = native.iter().map(|k| k.to_string()).collect();
    d.pci_bus_id = bus.map(str::to_string);
    d
}

#[test]
fn of_two_equal_decoders_the_one_on_the_renderers_gpu_is_chosen() {
    let buses = [None, Some(NVDEC_BUS), Some("0000:01:00.0")];
    let video = sources()
        .into_iter()
        .find(|v| v.codec == "hevc" && v.colour.bit_depth == 8)
        .unwrap();
    for renderer in buses {
        for first in buses {
            for second in buses {
                let label = format!("renderer={renderer:?} first={first:?} second={second:?}");
                let mut inputs = base(Some(video.clone()));
                inputs.video_decoders = vec![
                    nvdec_decoder(&["CudaDevice"], first),
                    nvdec_decoder(&["CudaDevice"], second),
                ];
                inputs.gpu.pci_bus_id = renderer.map(str::to_string);
                let planned = plan(&inputs, &[]);
                let chosen = planned.video.clone().expect(&label).expect(&label).decoder;
                let here = renderer.filter(|r| [first, second].contains(&Some(*r)));
                if here.is_some() && first.is_some() && second.is_some() {
                    assert_eq!(chosen.pci_bus_id.as_deref(), here, "{label}");
                }
                let passed_over = planned
                    .rejected
                    .iter()
                    .find(|r| r.stage == "decoder")
                    .expect(&label);
                let other = if chosen.pci_bus_id.as_deref() == first {
                    second
                } else {
                    first
                };
                let elsewhere = other.zip(renderer).is_some_and(|(o, r)| o != r);
                assert_eq!(
                    passed_over.reason.contains("the renderer on"),
                    elsewhere,
                    "{label}: {}",
                    passed_over.reason
                );
            }
        }
    }
}

#[test]
fn every_cuda_bridge_cell_plans_a_route_and_names_why_the_bridge_was_not_taken() {
    let decoder_native: [&[&str]; 4] =
        [&[], &["CudaDevice"], &["DmaBuf"], &["CudaDevice", "DmaBuf"]];
    let buses = [None, Some(NVDEC_BUS), Some("0000:01:00.0")];
    let imports: [Result<(), String>; 2] = [Ok(()), Err("no heap".into())];
    let mut cells = 0;
    for native in decoder_native {
        for dec_bus in buses {
            for gpu_bus in buses {
                for import in &imports {
                    for (depth, wide, shares) in [
                        (8u8, false, true),
                        (8, true, true),
                        (8, true, false),
                        (10, false, true),
                        (10, true, true),
                        (10, true, false),
                    ] {
                        cells += 1;
                        let v = sources()
                            .into_iter()
                            .find(|v| v.codec == "hevc" && v.colour.bit_depth == depth)
                            .unwrap();
                        let mut inputs = base(Some(VideoSource {
                            width: 1920,
                            height: 1080,
                            ..v
                        }));
                        inputs.video_decoders = vec![nvdec_decoder(native, dec_bus)];
                        inputs.gpu.dmabuf_import = import.clone();
                        inputs.gpu.pci_bus_id = gpu_bus.map(str::to_string);
                        inputs.gpu.texture_format_16bit_norm = wide;
                        inputs.gpu.external_memory_fd = shares;
                        let label = format!("{native:?} dec={dec_bus:?} gpu={gpu_bus:?} import={import:?} depth={depth} wide={wide} fd={shares}");
                        let planned = plan(&inputs, &[]);
                        let video = planned.video.clone().expect(&label).expect(&label);
                        let cuda = native.contains(&"CudaDevice");
                        let same = dec_bus.is_some() && dec_bus == gpu_bus;
                        let bridge = cuda && same && shares && (depth == 8 || wide);
                        let elsewhere = dec_bus.zip(gpu_bus).is_some_and(|(d, g)| d != g);
                        let dmabuf = native.contains(&"DmaBuf")
                            && import.is_ok()
                            && !elsewhere
                            && (depth == 8 || wide);
                        let expected = if bridge {
                            FrameRoute::CudaBridge
                        } else if dmabuf {
                            FrameRoute::DmaBuf
                        } else {
                            FrameRoute::CpuCopy
                        };
                        assert_eq!(video.frames, expected, "{label}");
                        let frames_reason = planned
                            .rejected
                            .iter()
                            .find(|r| r.stage == "frames")
                            .map(|r| r.reason.clone());
                        if expected == FrameRoute::CpuCopy && !native.is_empty() {
                            let why = frames_reason.expect(&label);
                            if cuda {
                                assert!(why.contains("cuda bridge"), "{label}: {why}");
                            }
                            if cuda && depth > 8 && !wide {
                                assert!(why.contains("16 bit normalised"), "{label}: {why}");
                            } else if cuda && !same {
                                assert!(why.contains("refused"), "{label}: {why}");
                            } else if cuda && !shares {
                                assert!(
                                    why.contains("VULKAN_EXTERNAL_MEMORY_FD"),
                                    "{label}: {why}"
                                );
                            }
                        } else {
                            assert!(frames_reason.is_none(), "{label}: {frames_reason:?}");
                        }
                    }
                }
            }
        }
    }
    assert_eq!(cells, 4 * 3 * 3 * 2 * 6);
}

fn slow_detile_inputs(ms_per_megapixel: f64, width: u32, height: u32) -> PlaybackInputs {
    let mut inputs = hevc10_inputs(Ok(()));
    inputs.video_decoders[0].native.push("SandDetile".into());
    inputs.gpu.detile_ms_per_megapixel = Some(ms_per_megapixel);
    inputs.gpu.detile_spread_ms_per_megapixel = Some(0.0);
    inputs.gpu.max_texture_dimension = width.max(height);
    inputs.video.as_mut().unwrap().width = width;
    inputs.video.as_mut().unwrap().height = height;
    inputs.video.as_mut().unwrap().frame_rate = 24.0;
    inputs
        .video_decoders
        .push(decoder("software hevc", false, "hevc", &[8, 10, 12], 8192));
    inputs
}

const PI_DETILE_MS_PER_MEGAPIXEL: f64 = 11.464;
const PI_DECODE_MS_PER_FRAME: f64 = 84.5;
const PI_SHOWN_MS_PER_FRAME: f64 = 161.3;
#[test]
fn a_gpu_without_drm_format_modifiers_copies_tiled_dmabuf_frames() {
    use lumina_video_core::playback_plan::{frame_route, DMABUF, SAND_DETILE};
    for modifiers in [false, true] {
        for detiled in [false, true] {
            for depth in [8u8, 10] {
                let mut gpu = gpus().pop().unwrap();
                gpu.texture_format_16bit_norm = true;
                gpu.dmabuf_import = Ok(());
                gpu.drm_format_modifier = modifiers;
                let mut hw = decoder("hw hevc", true, "hevc", &[8, 10], 4096);
                hw.native = vec![DMABUF.into()];
                if detiled {
                    hw.native.push(SAND_DETILE.into());
                }
                let route = frame_route(&hw, &gpu, depth);
                let cell = format!("modifiers={modifiers} detiled={detiled} depth={depth}");
                if modifiers || detiled {
                    assert_eq!(route, Ok(FrameRoute::DmaBuf), "{cell}");
                } else {
                    let why = route.expect_err(&cell);
                    assert!(why.contains("VK_EXT_image_drm_format_modifier"), "{why}");
                }
            }
        }
    }
}

const PI_SOFTWARE_CORES: f64 = 1.0;

fn pi_megapixels() -> f64 {
    3840.0 * 2160.0 / PIXELS_PER_MEGAPIXEL
}

fn pi_upload_ms_per_megapixel() -> f64 {
    (PI_SHOWN_MS_PER_FRAME - PI_DECODE_MS_PER_FRAME) / pi_megapixels()
}

fn pi_inputs() -> PlaybackInputs {
    let mut inputs = slow_detile_inputs(PI_DETILE_MS_PER_MEGAPIXEL, 3840, 2160);
    inputs.video.as_mut().unwrap().frame_rate = 23.976;
    inputs.gpu.name = "V3D 7.1.7.0".into();
    inputs.gpu.dmabuf_import = Ok(());
    inputs.gpu.detile_spread_ms_per_megapixel = Some(0.5);
    inputs.gpu.upload_10bit_ms_per_megapixel = Some(pi_upload_ms_per_megapixel());
    inputs.gpu.upload_10bit_spread_ms_per_megapixel = Some(0.4);
    inputs.gpu.upload_8bit_ms_per_megapixel = Some(pi_upload_ms_per_megapixel());
    inputs.gpu.upload_8bit_spread_ms_per_megapixel = Some(0.4);
    inputs.gpu.max_texture_dimension = 8192;
    inputs.video_decoders[0].name = "v4l2-stateless hevc".into();
    inputs.video_decoders[0].native = vec!["DmaBuf".into(), "SandDetile".into()];
    inputs.video_decoders[0].cpu_share = Some(0.0);
    inputs.video_decoders[1].decode_ms_per_frame = Some(PI_DECODE_MS_PER_FRAME);
    inputs.video_decoders[1].decode_spread_ms = Some(2.0);
    inputs.video_decoders[1].decode_source =
        Some("wall time per frame on 4 threads, 438 frames in 37 s".into());
    inputs.video_decoders[1].cpu_share = Some(PI_SOFTWARE_CORES);
    inputs
}

#[test]
fn every_dmabuf_cell_shares_frames_only_when_this_gpu_can_sample_them() {
    use lumina_video_core::playback_plan::frame_route;

    let renderer = "0000:00:02.0";
    let elsewhere = "0000:03:00.0";
    for bus in [None, Some(renderer), Some(elsewhere)] {
        for depth in [8u8, 10, 12] {
            for bits in 0..8u8 {
                let [wide, sand, detiles] = [0, 1, 2].map(|i| bits & (1 << i) != 0);
                let mut decoder = dmabuf_decoder();
                decoder.pci_bus_id = bus.map(str::to_string);
                if sand {
                    decoder.native.push("SandDetile".into());
                }
                let mut gpu = hevc10_inputs(Ok(())).gpu;
                gpu.pci_bus_id = Some(renderer.into());
                gpu.texture_format_16bit_norm = wide;
                gpu.sand_detile = detiles;
                let sampled = if sand { detiles } else { depth <= 8 || wide };
                let shared = bus != Some(elsewhere) && sampled;
                let route = frame_route(&decoder, &gpu, depth);
                assert_eq!(
                    route == Ok(FrameRoute::DmaBuf),
                    shared,
                    "{bus:?} {depth} bit, wide {wide}, sand {sand}, detiles {detiles}: {route:?}"
                );
            }
        }
    }
}

#[test]
fn the_pi_5_keeps_the_hardware_decoder_when_software_decode_plus_its_upload_costs_more_than_the_de_tile(
) {
    let planned = plan(&pi_inputs(), &[]);
    let video = planned.video.clone().unwrap().unwrap();
    assert_eq!(video.decoder.name, "v4l2-stateless hevc");
    assert_eq!(video.frames, FrameRoute::DmaBuf);
    let cost = video.decoder_cost.clone().expect("chosen cost");
    let detile = cost
        .stages
        .iter()
        .find(|s| s.name == StageName::Detile)
        .expect("de-tile stage");
    assert!(
        (detile.ms_per_frame - PI_DETILE_MS_PER_MEGAPIXEL * pi_megapixels()).abs() < 0.2,
        "{detile:?}"
    );
    assert!(
        cost.ms_per_frame() < PI_SHOWN_MS_PER_FRAME,
        "{}",
        cost.text()
    );
    assert_eq!(cost.cpu_share, Some(0.0));
    let over = video.over_frame_interval_ms.expect("over the interval");
    assert!((over - 53.4).abs() < 0.3, "{over}");
    let list = options(&planned);
    let chosen = list
        .iter()
        .find(|o| o.stage == "decoder" && o.state == OptionState::Chosen)
        .expect("chosen decoder");
    assert!(
        chosen.reason.contains("over the frame interval by 53.4 ms"),
        "{}",
        chosen.reason
    );
    assert!(
        chosen.reason.contains("frames will be dropped"),
        "{}",
        chosen.reason
    );
    assert!(chosen.reason.contains("V3D 7.1.7.0"), "{}", chosen.reason);
    assert!(chosen.reason.contains("de-tile"), "{}", chosen.reason);
    let lost = list
        .iter()
        .find(|o| o.name == "software hevc")
        .expect("software option");
    assert_eq!(lost.state, OptionState::Alternative, "{lost:?}");
    let estimate = lost.cost.as_ref().expect("software estimate");
    assert!(
        (estimate.ms_per_frame() - PI_SHOWN_MS_PER_FRAME).abs() < 1.5,
        "{}",
        estimate.text()
    );
    let stages: Vec<_> = estimate.stages.iter().map(|s| s.name).collect();
    assert!(stages.contains(&StageName::Decode));
    assert!(stages.contains(&StageName::Upload));
    for stage in &estimate.stages {
        assert!(!stage.source.is_empty(), "{stage:?}");
    }
    assert_eq!(estimate.cpu_share, Some(PI_SOFTWARE_CORES));
}

#[test]
fn only_a_sand_decoder_pays_a_de_tile_stage_on_the_dmabuf_route() {
    let mut inputs = pi_inputs();
    let sand =
        candidate_cost(&inputs.video_decoders[0], 3840, 2160, 10, &inputs.gpu).expect("SAND cost");
    assert!(sand.stages.iter().any(|s| s.name == StageName::Detile));
    inputs.video_decoders[0].native = vec!["DmaBuf".into()];
    let tiled = candidate_cost(&inputs.video_decoders[0], 3840, 2160, 10, &inputs.gpu);
    assert!(
        tiled
            .iter()
            .all(|c| c.stages.iter().all(|s| s.name != StageName::Detile)),
        "{tiled:?}"
    );
}

#[test]
fn a_software_route_cheaper_by_decode_alone_loses_to_the_de_tile_once_its_upload_is_counted() {
    let mut inputs = pi_inputs();
    inputs.video_decoders[1].decode_ms_per_frame = Some(50.0);
    let planned = plan(&inputs, &[]);
    let video = planned.video.clone().unwrap().unwrap();
    let software = candidate_cost(&inputs.video_decoders[1], 3840, 2160, 10, &inputs.gpu)
        .expect("software cost");
    let hard = candidate_cost(&inputs.video_decoders[0], 3840, 2160, 10, &inputs.gpu)
        .expect("hardware cost");
    assert!(50.0 < hard.ms_per_frame(), "{}", hard.text());
    assert!(
        software.ms_per_frame() > hard.ms_per_frame(),
        "{}",
        software.text()
    );
    assert_eq!(video.decoder.name, "v4l2-stateless hevc");
    let why = planned
        .rejected
        .iter()
        .find(|r| r.option == "software hevc")
        .expect("software rejection");
    assert!(why.reason.contains("upload"), "{}", why.reason);
    assert!(why.reason.contains("95.1"), "{}", why.reason);
}

#[test]
fn a_software_decoder_measured_faster_than_the_de_tile_is_chosen_and_the_lost_hardware_shows_both_estimates(
) {
    let mut inputs = pi_inputs();
    inputs.video_decoders[1].decode_ms_per_frame = Some(20.0);
    inputs.gpu.upload_10bit_ms_per_megapixel = Some(0.5);
    inputs.gpu.upload_10bit_spread_ms_per_megapixel = Some(0.1);
    let planned = plan(&inputs, &[]);
    let video = planned.video.clone().unwrap().unwrap();
    assert_eq!(video.decoder.name, "software hevc");
    assert_eq!(video.over_frame_interval_ms, None);
    let why = planned
        .rejected
        .iter()
        .find(|r| r.option == "v4l2-stateless hevc")
        .expect("hardware rejection");
    assert!(why.reason.contains("de-tile"), "{}", why.reason);
    assert!(why.reason.contains("95.1"), "{}", why.reason);
    assert!(why.reason.contains("24.1"), "{}", why.reason);
    let lost = options(&planned)
        .into_iter()
        .find(|o| o.name == "v4l2-stateless hevc")
        .expect("hardware option");
    assert_eq!(lost.state, OptionState::Alternative, "{lost:?}");
}

#[test]
fn two_routes_whose_estimates_are_within_their_spread_break_the_tie_on_the_lower_cpu_share() {
    let mut inputs = pi_inputs();
    inputs.video_decoders.clear();
    let mut greedy = decoder("software greedy", false, "hevc", &[8, 10], 8192);
    greedy.decode_ms_per_frame = Some(84.5);
    greedy.decode_spread_ms = Some(2.0);
    greedy.cpu_share = Some(1.0);
    let mut lean = decoder("software lean", false, "hevc", &[8, 10], 8192);
    lean.decode_ms_per_frame = Some(85.0);
    lean.decode_spread_ms = Some(2.0);
    lean.cpu_share = Some(0.25);
    inputs.video_decoders = vec![greedy, lean];
    let planned = plan(&inputs, &[]);
    assert_eq!(
        planned.video.clone().unwrap().unwrap().decoder.name,
        "software lean"
    );
    inputs.video_decoders[1].decode_ms_per_frame = Some(100.0);
    let planned = plan(&inputs, &[]);
    assert_eq!(
        planned.video.clone().unwrap().unwrap().decoder.name,
        "software greedy"
    );
}

#[test]
fn a_slow_de_tile_still_plans_the_hardware_decoder_when_the_software_cost_is_unknown() {
    let planned = plan(&slow_detile_inputs(10.0, 3840, 1604), &[]);
    let video = planned.video.clone().unwrap().unwrap();
    assert_eq!(video.decoder.name, "hw hevc");
    let cost = video.decoder_cost.expect("de-tile cost");
    assert!(cost.ms_per_frame() > 40.0, "{}", cost.ms_per_frame());
    assert!(video.over_frame_interval_ms.is_some());
    let chosen = options(&planned)
        .into_iter()
        .find(|o| o.stage == "decoder" && o.state == OptionState::Chosen)
        .expect("chosen decoder");
    assert!(
        chosen.reason.contains("frame interval"),
        "{}",
        chosen.reason
    );
    let lost = options(&planned)
        .into_iter()
        .find(|o| o.name == "software hevc")
        .expect("software option");
    assert_eq!(lost.cost, None);
    assert!(lost.reason.contains("unknown"), "{}", lost.reason);
}

#[test]
fn a_source_of_unknown_bit_depth_refuses_no_decoder_on_depth_and_estimates_no_cost() {
    for offered in [vec![8u8], vec![10], vec![8, 10]] {
        let mut inputs = pi_inputs();
        inputs.video.as_mut().unwrap().colour.bit_depth = 0;
        inputs.video_decoders[0].bit_depths = offered.clone();
        inputs.video_decoders[1].decode_ms_per_frame = Some(1.0);
        inputs.video_decoders[1].decode_spread_ms = Some(0.0);
        let planned = plan(&inputs, &[]);
        let video = planned.video.clone().unwrap().unwrap();
        assert!(
            video.decoder.hardware,
            "{offered:?}: {}",
            video.decoder.name
        );
        assert_eq!(video.decoder_cost, None, "{offered:?}");
        assert!(
            planned
                .rejected
                .iter()
                .all(|r| !r.reason.contains("bit support")),
            "{offered:?}: {:?}",
            planned.rejected
        );
    }
}

#[test]
fn a_measured_detile_cost_inside_the_frame_interval_keeps_the_hardware_decoder() {
    let planned = plan(&slow_detile_inputs(10.0, 1920, 804), &[]);
    let video = planned.video.clone().unwrap().unwrap();
    assert_eq!(video.decoder.name, "hw hevc");
    assert_eq!(video.over_frame_interval_ms, None);
}

#[test]
fn a_hardware_decoder_with_no_software_alternative_stays_whatever_the_detile_cost() {
    let mut inputs = slow_detile_inputs(10.0, 3840, 1604);
    inputs.video_decoders.truncate(1);
    let planned = plan(&inputs, &[]);
    assert_eq!(planned.video.unwrap().unwrap().decoder.name, "hw hevc");
}

fn expected_deinterlace(
    field_order: FieldOrder,
    textures: u32,
    over_budget: bool,
) -> (Deinterlace, Option<&'static str>) {
    let bottom_first = field_order == FieldOrder::BottomFirst;
    let fields = |method| Deinterlace::Fields {
        method,
        bottom_first,
    };
    match field_order {
        FieldOrder::Progressive => (Deinterlace::None, None),
        FieldOrder::Unknown => (Deinterlace::None, Some("field order")),
        _ if textures < FIELD_TEXTURES => (Deinterlace::None, Some("textures per shader stage")),
        _ if over_budget => (fields(DeinterlaceMethod::Bob), Some("field interval")),
        _ => (fields(DeinterlaceMethod::MotionAdaptive), None),
    }
}

#[test]
fn the_deinterlace_method_follows_the_field_order_the_texture_limit_and_the_measured_cost() {
    let field_budget_ms = 1000.0 / (25.0 * 2.0);
    let megapixels = 1920.0 * 1080.0 / 1_000_000.0;
    let costs = [
        None,
        Some(0.5 * field_budget_ms),
        Some(2.0 * field_budget_ms),
    ];
    for field_order in FIELD_ORDERS {
        for textures in [0, FIELD_TEXTURES - 1, FIELD_TEXTURES, 16] {
            for cost in costs {
                let mut inputs = base(Some(VideoSource {
                    codec: "h264".into(),
                    width: 1920,
                    height: 1080,
                    frame_rate: 25.0,
                    field_order,
                    colour: ColourInfo::default(),
                }));
                inputs.video_decoders = software_all();
                inputs.deinterlacer = DeinterlaceCaps {
                    sampled_textures_per_stage: textures,
                    adaptive_ms_per_megapixel: cost.map(|ms| ms / megapixels),
                };
                let planned = plan(&inputs, &[]);
                let got = planned.video.unwrap().unwrap().deinterlace;
                let reasons: Vec<&str> = planned
                    .rejected
                    .iter()
                    .filter(|r| r.stage == "deinterlace")
                    .map(|r| r.reason.as_str())
                    .collect();
                let over_budget = cost.is_some_and(|c| c > field_budget_ms);
                let (want, reason) = expected_deinterlace(field_order, textures, over_budget);
                let case = format!("{field_order:?} {textures} {cost:?}: {got:?} {reasons:?}");
                assert_eq!(got, want, "{case}");
                match reason {
                    Some(r) => assert!(reasons.iter().any(|x| x.contains(r)), "{case}"),
                    None => assert!(reasons.is_empty(), "{case}"),
                }
            }
        }
    }
}
