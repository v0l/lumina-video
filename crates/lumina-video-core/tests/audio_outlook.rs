#![cfg(all(
    target_os = "linux",
    feature = "ffmpeg",
    any(feature = "hwmedia", feature = "tv-pipeline")
))]

use std::sync::Arc;
use std::time::Duration;

use hwmedia::fake::{FakeBackend, Script};
use hwmedia::sink::SinkReading;
use hwmedia::{
    Backend, Capabilities, ClockOwner, Codec, CodecCaps, Direction, Implementation, Media,
    OutputModes, PresentCaps, PresentTargetKind,
};
use lumina_video_core::audio_outlook::{AudioAbility, FrameSink, TrackFacts};
use lumina_video_core::audio_passthrough::{
    hdmi_route, spdif_route, AudioOutputCaps, ChannelLayout, DescriptorDetail, Eld,
    PassthroughRoute, SinkFormat,
};
use lumina_video_core::audio_policy::{AudioCodec, OutputPreference, Route, SinkCaps};
use lumina_video_core::colour::DisplayCaps;
use lumina_video_core::ffmpeg_media::FfmpegAudioProvider;
use lumina_video_core::media_backend::{
    AudioDecode, AudioDecoderProvider, AudioOutput, ContainerInfo, MediaError, NativeHandle,
    StreamInfo, StreamKind, OBJECT_AUDIO_PROFILE,
};
use lumina_video_core::playback_plan::{
    plan, AudioSource, DisplayModes, GpuCaps, PlaybackInputs, SinkRange, PLAYER_DECODES,
};
use lumina_video_core::player_builder::{audio_ability, PresentedLayer};
use lumina_video_core::presented::plan_tracks;

#[path = "sink_support/mod.rs"]
mod sink_support;

const EARC_AVR_SADS: [u8; 18] = [
    0x0d, 0x7f, 0x07, 0x57, 0x06, 0x03, 0x15, 0x07, 0x50, 0x3d, 0x1e, 0xc0, 0x5f, 0x7e, 0x01, 0x67,
    0x7e, 0x01,
];
const DD_SOUNDBAR_SADS: [u8; 6] = [0x09, 0x07, 0x07, 0x15, 0x07, 0x50];
const MONITOR_SADS: [u8; 3] = [0x09, 0x07, 0x07];

fn eld(sads: &[u8]) -> Eld {
    Eld {
        monitor_name: "receiver".into(),
        connected: true,
        speakers: 0x4f,
        sads: sads.to_vec(),
        audio_sync_delay_ms: 0,
        detail: DescriptorDetail::Read,
    }
}

#[derive(Clone, Copy)]
struct Builds(&'static [&'static str]);

impl AudioDecoderProvider for Builds {
    fn name(&self) -> &str {
        "listed"
    }
    fn supports(&self, stream: &StreamInfo) -> Result<(), String> {
        self.supports_codec(&stream.codec)
    }
    fn supports_codec(&self, codec: &str) -> Result<(), String> {
        self.0
            .contains(&codec)
            .then_some(())
            .ok_or_else(|| format!("no decoder for {codec}"))
    }
    fn open(&self, _: &StreamInfo, _: AudioOutput) -> Result<Box<dyn AudioDecode>, MediaError> {
        Err(MediaError::Unsupported("never opened".into()))
    }
}

const DECODER_SETS: [Builds; 3] = [
    Builds(&["aac", "ac3", "eac3", "dts", "truehd", "flac", "opus"]),
    Builds(&["aac", "ac3", "eac3"]),
    Builds(&[]),
];

fn track(codec: &str, channels: u32, language: &str, default: bool, atmos: bool) -> TrackFacts {
    TrackFacts {
        codec: codec.into(),
        profile: atmos.then(|| OBJECT_AUDIO_PROFILE.to_string()),
        channels,
        sample_rate: Some(48_000),
        language: Some(language.into()),
        default,
        object_audio: atmos,
    }
}

fn toy_story() -> Vec<TrackFacts> {
    vec![
        track("truehd", 8, "eng", true, true),
        track("ac3", 6, "eng", false, false),
    ]
}

fn track_sets() -> Vec<Vec<TrackFacts>> {
    let mut sets = vec![
        toy_story(),
        vec![
            track("truehd", 8, "eng", true, true),
            track("aac", 2, "eng", false, false),
        ],
        vec![
            track("dts", 6, "fre", false, false),
            track("eac3", 6, "eng", true, true),
            track("ac3", 6, "eng", false, false),
        ],
        vec![
            track("ac3", 6, "ger", false, false),
            track("truehd", 8, "eng", false, false),
        ],
    ];
    for codec in ["aac", "ac3", "eac3", "dts", "truehd", "flac", "opus"] {
        for channels in [1, 2, 6, 8] {
            sets.push(vec![track(codec, channels, "eng", true, false)]);
        }
    }
    sets
}

fn container(tracks: &[TrackFacts]) -> ContainerInfo {
    ContainerInfo {
        duration: Some(Duration::from_secs(600)),
        streams: tracks
            .iter()
            .enumerate()
            .map(|(index, t)| StreamInfo {
                index,
                kind: StreamKind::Audio,
                codec: t.codec.clone(),
                extradata: Vec::new(),
                native: NativeHandle::default(),
                profile: t.profile.clone(),
                bit_depth: None,
                language: t.language.clone(),
                title: None,
                default: t.default,
                forced: false,
                hearing_impaired: false,
                bitmap_subtitle: false,
                width: 0,
                height: 0,
                frame_rate: None,
                pixel_aspect_ratio: None,
                channels: t.channels,
                sample_rate: t.sample_rate.unwrap_or(0),
                bit_rate: 0,
                time_base: (1, 1000),
                start_time: None,
            })
            .collect(),
        chapters: Vec::new(),
        programs: Vec::new(),
    }
}

fn tv(audio: &[&str]) -> Arc<dyn Backend> {
    let mut caps = Capabilities::empty("fake tv");
    let mut video = CodecCaps::new(
        Media::Video,
        Direction::Decode,
        Codec::Hevc,
        Implementation::Hardware,
    );
    video.output = OutputModes::present_only(PresentCaps {
        targets: vec![PresentTargetKind::Layer],
        clocks: vec![ClockOwner::Platform],
    });
    caps.entries.push(video);
    for codec in audio {
        let channels = if *codec == "pcm_s16le" { 2 } else { 6 };
        let object_audio = (*codec == "eac3").then_some(true);
        let mut a = sink_support::platform_audio(codec, channels, &[48_000], None, object_audio);
        a.output = OutputModes::present_only(PresentCaps {
            targets: vec![PresentTargetKind::Default],
            clocks: vec![ClockOwner::Platform],
        });
        caps.entries.push(a);
    }
    FakeBackend::shared(Script::new(caps))
}

const C4_PIPELINE: [&str; 5] = ["opus", "pcm_s16le", "ac3", "eac3", "dts"];

fn layer(audio: &[&str], sound: SinkReading, decoders: Builds) -> PresentedLayer {
    PresentedLayer::new(tv(audio), (1920, 1080))
        .with_media(
            Arc::new(lumina_video_core::ffmpeg_media::FfmpegDemuxerProvider),
            Arc::new(decoders),
        )
        .with_sound(Arc::new(move || sound.clone()))
}

#[test]
fn the_c4_passes_the_toy_story_4_dolby_digital_track_and_not_the_truehd_default() {
    let earc = sink_support::hdmi("eARC", &eld(&EARC_AVR_SADS), None);
    let ability = audio_ability(
        Some(&layer(&C4_PIPELINE, earc, DECODER_SETS[0])),
        None,
        None,
    )
    .unwrap();
    let got = ability
        .outlook(&toy_story(), OutputPreference::Auto)
        .unwrap();
    assert_eq!((got.track, got.route), (1, Route::Passthrough));
    assert_eq!(got.out.display(), "Dolby Digital bitstream, 5.1");
    let receiver = ability.receiver().unwrap().as_ref().unwrap();
    assert_eq!(receiver.name, "eARC");
    assert_eq!(receiver.formats.len(), 6);
    let verdicts = ability.bitstreams(OutputPreference::Auto);
    let refused: Vec<AudioCodec> = verdicts
        .iter()
        .filter(|v| v.refusal.is_some())
        .map(|v| v.codec)
        .collect();
    assert_eq!(refused, [AudioCodec::DtsHd, AudioCodec::TrueHd]);
    let truehd = verdicts.iter().find(|v| v.codec == AudioCodec::TrueHd);
    assert!(truehd
        .and_then(|v| v.refusal.as_deref())
        .unwrap()
        .contains("takes only"));
}

#[test]
fn on_the_layer_route_the_outlook_is_the_first_candidate_of_the_plan_in_every_cell() {
    let sounds = [
        sink_support::hdmi("eARC", &eld(&EARC_AVR_SADS), None),
        sink_support::hdmi("eARC", &eld(&EARC_AVR_SADS), Some(false)),
        sink_support::hdmi("ARC", &eld(&DD_SOUNDBAR_SADS), None),
        sink_support::speakers("TV speakers"),
        sink_support::spdif("optical"),
        sink_support::no_bitstream("bluetooth"),
        SinkReading::Unread("permission denied".into()),
    ];
    let pipelines: [&[&str]; 4] = [&C4_PIPELINE, &["pcm_s16le", "ac3"], &["pcm_s16le"], &[]];
    let (mut passed, mut decoded, mut refused) = (0, 0, 0);
    for sound in &sounds {
        for pipeline in pipelines {
            for decoders in DECODER_SETS {
                let layer = layer(pipeline, sound.clone(), decoders);
                let ability = audio_ability(Some(&layer), None, None).unwrap();
                for tracks in track_sets() {
                    for preference in OutputPreference::ALL {
                        let info = container(&tracks);
                        assert_eq!(info.audio_facts(), tracks);
                        let planning =
                            plan_tracks(layer.backend(), &decoders, &info, preference, sound)
                                .unwrap();
                        let got = ability.outlook(&tracks, preference);
                        let Some(first) = planning.candidates.first() else {
                            assert!(got.is_err());
                            refused += 1;
                            continue;
                        };
                        let got = got.unwrap();
                        assert_eq!(
                            (got.track as u32, got.route),
                            (first.track, first.route),
                            "{tracks:?} {pipeline:?} {preference:?}"
                        );
                        assert_eq!(got.out.codec, first.codec.display());
                        let verdicts = ability.bitstreams(preference);
                        let taken = verdicts
                            .iter()
                            .any(|v| v.codec == first.codec && v.refusal.is_none());
                        if first.route == Route::Passthrough {
                            assert!(taken);
                            assert_eq!(got.out.channels, first.channels);
                            passed += 1;
                        } else {
                            assert_eq!(
                                got.out.channels,
                                planning.sink.output_channels(first.channels)
                            );
                            decoded += 1;
                        }
                    }
                }
            }
        }
    }
    assert!(passed > 0 && decoded > 0 && refused > 0);
}

fn frame_inputs(
    sink: &FrameSink,
    tracks: &[TrackFacts],
    decoders: Builds,
    preference: OutputPreference,
) -> PlaybackInputs {
    let info = container(tracks);
    PlaybackInputs {
        video: None,
        audio: Some(AudioSource {
            tracks: info.audio_track_descs(),
            sample_rate: 48_000,
        }),
        video_decoders: vec![],
        audio_decoders: decoders.0.iter().map(|c| AudioCodec::classify(c)).collect(),
        gpu: GpuCaps {
            name: "unused".into(),
            texture_format_16bit_norm: false,
            external_memory_fd: false,
            drm_format_modifier: false,
            rgb10a2_surface: false,
            max_texture_dimension: 0,
            dmabuf_import: Ok(()),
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
        },
        display: DisplayModes {
            caps: DisplayCaps::sdr(),
            surface: None,
            refresh_mhz: vec![],
            link_bit_depths: vec![],
        },
        sink: sink.sink.clone(),
        sink_unread: sink.sink_unread.clone(),
        preference,
        preferred_language: None,
        buffer_history: Default::default(),
        decoders_not_offered: vec![],
        deinterlacer: Default::default(),
        passthrough_routes: sink.routes.clone(),
        player_output: Some(sink.player.clone()),
        decoder_override: None,
    }
}

#[test]
fn on_the_frame_route_the_outlook_is_what_the_plan_chooses_in_every_cell() {
    let bitstreams = SinkFormat::ALL.map(SinkFormat::codec).to_vec();
    let players = [
        AudioOutputCaps::default(),
        AudioOutputCaps {
            pcm_layouts: vec![ChannelLayout::Stereo, ChannelLayout::Surround71],
            passthrough: bitstreams,
            ..AudioOutputCaps::default()
        },
    ];
    let route_sets: [Vec<PassthroughRoute>; 4] = [
        vec![],
        vec![hdmi_route("avr", "test", &eld(&EARC_AVR_SADS))],
        vec![
            hdmi_route("monitor", "test", &eld(&MONITOR_SADS)),
            hdmi_route("soundbar", "test", &eld(&DD_SOUNDBAR_SADS)),
        ],
        vec![spdif_route("spdif")],
    ];
    let (mut passed, mut decoded, mut refused) = (0, 0, 0);
    for player in &players {
        for routes in &route_sets {
            for max_channels in [1, 2, 6, 8] {
                for unread in [None, Some("no device".to_string())] {
                    for decoders in DECODER_SETS {
                        let sink = FrameSink {
                            sink: SinkRange {
                                name: "sink".into(),
                                caps: SinkCaps::pcm(max_channels),
                                rates: None,
                                buffer_frames: None,
                            },
                            sink_unread: unread.clone(),
                            routes: routes.clone(),
                            player: player.clone(),
                        };
                        let ability = AudioAbility::of_frames(sink.clone(), Arc::new(decoders));
                        for tracks in track_sets() {
                            for preference in OutputPreference::ALL {
                                let planned =
                                    plan(&frame_inputs(&sink, &tracks, decoders, preference), &[])
                                        .audio
                                        .unwrap();
                                let got = ability.outlook(&tracks, preference);
                                let Ok(a) = planned else {
                                    assert!(got.is_err());
                                    refused += 1;
                                    continue;
                                };
                                let got = got.unwrap();
                                assert_eq!(
                                    (got.track as u32, got.route, got.out.channels),
                                    (a.choice.track, a.choice.route, a.channels)
                                );
                                if a.choice.route == Route::Passthrough {
                                    assert!(player.accepts(a.choice.codec.bitstream().unwrap()));
                                    passed += 1;
                                } else {
                                    assert!(a.channels <= player.max_pcm_channels());
                                    decoded += 1;
                                }
                            }
                        }
                    }
                }
            }
        }
    }
    assert!(passed > 0 && decoded > 0 && refused > 0);
}

#[test]
fn a_player_with_no_bitstream_output_refuses_every_bitstream_even_on_a_receiver_that_takes_them() {
    let sink = FrameSink {
        sink: SinkRange {
            name: "hdmi".into(),
            caps: SinkCaps::pcm(8),
            rates: None,
            buffer_frames: None,
        },
        sink_unread: None,
        routes: vec![hdmi_route("avr", "test", &eld(&EARC_AVR_SADS))],
        player: AudioOutputCaps::default(),
    };
    let ability = AudioAbility::of_frames(sink, Arc::new(DECODER_SETS[0]));
    for v in ability.bitstreams(OutputPreference::PreferPassthrough) {
        assert_eq!(v.refusal.as_deref(), Some(PLAYER_DECODES));
    }
    assert_eq!(ability.pcm_channels(), 2);
    let got = ability
        .outlook(&toy_story(), OutputPreference::Auto)
        .unwrap();
    assert_eq!(got.out.display(), "PCM stereo");
}

#[test]
fn a_codec_name_gets_the_same_decoder_answer_as_the_opened_stream() {
    lumina_video_core::ffmpeg_media::providers();
    for codec in [
        "aac", "ac3", "EAC3", "dts", "dca", "truehd", "flac", "opus", "mp3",
    ] {
        FfmpegAudioProvider
            .supports_codec(codec)
            .unwrap_or_else(|why| panic!("{codec}: {why}"));
    }
    assert!(FfmpegAudioProvider.supports_codec("no such codec").is_err());
    assert!(FfmpegAudioProvider
        .supports_codec("hdmv_pgs_subtitle")
        .is_err());
}
