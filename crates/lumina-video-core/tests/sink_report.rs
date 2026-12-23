use lumina_video_core::audio_passthrough::{
    hdmi_route, platform_route, platform_route_to, sink_route, spdif_route, DescriptorDetail, Eld,
    EldFormat, EldSad, RouteKind, SinkFormat, Support,
};
#[path = "sink_support/mod.rs"]
mod sink_support;
use sink_support::platform_audio;

const ALL_RATES: [u32; 7] = [32_000, 44_100, 48_000, 88_200, 96_000, 176_400, 192_000];
const JOC: u8 = 0x01;
const DTS_X: u8 = 0x02;
const MAT_OBJECTS: u8 = 0x01;

fn sad(format: EldFormat, max_channels: u8, rates: &[u32], detail: u8) -> EldSad {
    EldSad {
        format,
        max_channels,
        rates_hz: rates.to_vec(),
        detail,
    }
}

fn edid_with(sads: &[EldSad], speakers: u8, name: &str) -> Vec<u8> {
    let eld = Eld::from_descriptors(name, true, speakers, 0, sads);
    edid_from_sad_bytes(&eld.sads, speakers, name)
}

fn edid_from_sad_bytes(sads: &[u8], speakers: u8, name: &str) -> Vec<u8> {
    let mut base = vec![0u8; 128];
    base[54..58].copy_from_slice(&[0, 0, 0, 0xfc]);
    let mut text = name.as_bytes().to_vec();
    text.push(b'\n');
    text.resize(13, b' ');
    base[59..72].copy_from_slice(&text);
    base[126] = 1;
    let mut cta = vec![0x02, 0x03, 0, 0x40];
    cta.push((1 << 5) | sads.len() as u8);
    cta.extend(sads);
    cta.extend([(4 << 5) | 3, speakers, 0, 0]);
    cta[2] = cta.len() as u8;
    cta.resize(128, 0);
    base.extend(cta);
    base
}

fn atmos_receiver() -> Vec<EldSad> {
    vec![
        sad(EldFormat::Lpcm, 8, &ALL_RATES, 0x07),
        sad(EldFormat::Ac3, 6, &[32_000, 44_100, 48_000], 80),
        sad(EldFormat::Dts, 6, &[44_100, 48_000], 192),
        sad(EldFormat::Eac3, 8, &[44_100, 48_000], JOC),
        sad(EldFormat::DtsHd, 8, &ALL_RATES[1..], DTS_X | 0x01),
        sad(EldFormat::TrueHd, 8, &ALL_RATES[1..], MAT_OBJECTS),
    ]
}

fn word(route: &lumina_video_core::audio_passthrough::PassthroughRoute, f: SinkFormat) -> String {
    let v = route.verdict(f).expect("every format has a verdict");
    match v.support.reason() {
        Some(why) => format!("{}: {why}", v.support.word()),
        None => v.support.word().to_string(),
    }
}

const MARANTZ_AVR_2019_SADS: [u8; 21] = [
    0x0f, 0x7f, 0x07, 0x3d, 0x1e, 0xc0, 0x15, 0x07, 0x50, 0x5f, 0x7e, 0x03, 0x57, 0x06, 0x03, 0x67,
    0x7e, 0x03, 0x5f, 0x7e, 0x01,
];
const MARANTZ_AVR_2019_SPEAKERS: u8 = 0x5f;
const LG_TV_SSCR2_2024_SADS: [u8; 18] = [
    0x0d, 0x7f, 0x07, 0x57, 0x17, 0x03, 0x15, 0x07, 0x50, 0x3d, 0x1e, 0xc0, 0x5f, 0x7e, 0x07, 0x67,
    0x04, 0x07,
];
const LG_TV_SSCR2_2024_SPEAKERS: u8 = 0x4f;

#[test]
fn the_descriptors_of_a_real_marantz_receiver_and_a_real_lg_tv_take_every_format() {
    let sinks = [
        (
            "marantz-AVR",
            &MARANTZ_AVR_2019_SADS[..],
            MARANTZ_AVR_2019_SPEAKERS,
            8,
        ),
        (
            "LG TV SSCR2",
            &LG_TV_SSCR2_2024_SADS[..],
            LG_TV_SSCR2_2024_SPEAKERS,
            6,
        ),
    ];
    for (name, sads, speakers, pcm_channels) in sinks {
        let eld = Eld::from_edid(&edid_from_sad_bytes(sads, speakers, name)).unwrap();
        let route = hdmi_route("HDMI-A-1", "EDID", &eld);
        assert_eq!(route.pcm_channels, pcm_channels, "{name}");
        for f in SinkFormat::ALL {
            assert_eq!(word(&route, f), "yes", "{name} {f:?}");
        }
    }
}

#[test]
fn an_edid_from_an_atmos_receiver_reports_dd_dts_and_all_three_object_formats() {
    let edid = edid_with(&atmos_receiver(), 0x4f, "AV RECEIVER");
    let eld = Eld::from_edid(&edid).expect("audio block");
    assert_eq!(eld.monitor_name, "AV RECEIVER");
    assert_eq!(eld.speaker_channels(), 8);
    let route = hdmi_route("HDMI-A-1", "EDID", &eld);
    assert_eq!(route.kind, RouteKind::Hdmi);
    assert_eq!(route.pcm_channels, 8);
    assert_eq!(route.accepted(), SinkFormat::ALL.to_vec());
    let ddp = route.verdict(SinkFormat::DolbyDigitalPlus).unwrap();
    assert_eq!(ddp.max_channels, Some(8));
    assert_eq!(ddp.rates_hz, vec![44_100, 48_000]);
}

#[test]
fn a_tv_that_lists_dd_plus_without_the_joc_flag_is_dd_plus_and_not_atmos() {
    let mut sads = atmos_receiver();
    for s in &mut sads {
        if matches!(
            s.format,
            EldFormat::Eac3 | EldFormat::DtsHd | EldFormat::TrueHd
        ) {
            s.detail = 0;
        }
    }
    let eld = Eld::from_edid(&edid_with(&sads, 0x01, "TV")).unwrap();
    let route = hdmi_route("HDMI-A-1", "EDID", &eld);
    assert_eq!(word(&route, SinkFormat::DolbyDigitalPlus), "yes");
    for f in [
        SinkFormat::DolbyAtmosDdPlus,
        SinkFormat::DtsX,
        SinkFormat::DolbyAtmosTrueHd,
    ] {
        assert!(word(&route, f).starts_with("no: the sink lists"), "{f:?}");
    }
}

#[test]
fn the_alsa_eld_text_drops_the_object_audio_byte_so_atmos_reads_unknown_not_no() {
    let mut eld = Eld::from_descriptors("AVR", true, 0x4f, 0, &atmos_receiver());
    eld.detail = DescriptorDetail::Dropped;
    let route = hdmi_route("hw:0,3", "ALSA ELD", &eld);
    assert_eq!(word(&route, SinkFormat::DolbyDigital), "yes");
    assert_eq!(word(&route, SinkFormat::DolbyTrueHd), "yes");
    for f in [
        SinkFormat::DolbyAtmosDdPlus,
        SinkFormat::DtsX,
        SinkFormat::DolbyAtmosTrueHd,
    ] {
        assert!(word(&route, f).starts_with("unknown: "), "{f:?}");
    }
}

#[test]
fn every_sink_in_the_generated_space_gets_a_verdict_and_a_reason_for_each_format() {
    let bitstreams = [
        EldFormat::Ac3,
        EldFormat::Dts,
        EldFormat::Eac3,
        EldFormat::DtsHd,
        EldFormat::TrueHd,
    ];
    let pcm = [
        sad(EldFormat::Lpcm, 2, &[48_000], 0x01),
        sad(EldFormat::Lpcm, 6, &[44_100, 48_000, 96_000], 0x07),
        sad(EldFormat::Lpcm, 8, &ALL_RATES, 0x07),
    ];
    let mut cells = 0;
    for mask in 0u32..(1 << bitstreams.len()) {
        for pcm in &pcm {
            for detail in [0u8, 0xff] {
                let mut sads = vec![pcm.clone()];
                for (i, f) in bitstreams.iter().enumerate() {
                    if mask & (1 << i) != 0 {
                        sads.push(sad(*f, 8, &[48_000], detail));
                    }
                }
                let eld = Eld::from_edid(&edid_with(&sads, 0x4f, "X")).unwrap();
                let route = hdmi_route("c", "EDID", &eld);
                assert_eq!(route.formats.len(), SinkFormat::ALL.len());
                for v in &route.formats {
                    cells += 1;
                    let listed = sads.iter().any(|s| s.format == v.format.eld_format());
                    if !listed {
                        assert!(matches!(v.support, Support::No(_)), "{v:?}");
                    }
                    if v.support != Support::Yes {
                        assert!(!v.support.reason().unwrap_or_default().is_empty());
                    }
                    if v.format.object_audio() && v.support == Support::Yes {
                        assert_eq!(detail, 0xff);
                    }
                    if listed && !v.format.object_audio() {
                        assert_eq!(v.support, Support::Yes, "{v:?} with pcm {pcm:?}");
                    }
                }
            }
        }
    }
    assert_eq!(cells, 32 * 3 * 2 * SinkFormat::ALL.len());
}

#[test]
fn an_edid_with_only_basic_audio_is_stereo_pcm_and_one_without_audio_is_none() {
    let mut edid = edid_with(&[], 0x01, "MON");
    let eld = Eld::from_edid(&edid).expect("basic audio");
    assert_eq!(eld.max_pcm_channels(), Some(2));
    assert!(eld.bitstreams().is_empty());
    edid[128 + 3] = 0;
    edid[128 + 4] = 0;
    assert_eq!(Eld::from_edid(&edid), None);
    assert_eq!(Eld::from_edid(&[0u8; 128]), None);
    assert_eq!(Eld::from_edid(&[]), None);
}

#[test]
fn spdif_carries_the_core_formats_only_and_says_the_receiver_cannot_be_read() {
    let route = spdif_route("hw:1,1 ALC1220 Digital");
    assert_eq!(route.pcm_channels, 2);
    for f in [SinkFormat::DolbyDigital, SinkFormat::Dts] {
        assert!(
            word(&route, f).starts_with("unknown: S/PDIF carries it"),
            "{f:?}"
        );
    }
    for f in SinkFormat::ALL {
        if !matches!(f, SinkFormat::DolbyDigital | SinkFormat::Dts) {
            assert!(
                word(&route, f).starts_with("no: it needs a"),
                "{f:?} {}",
                word(&route, f)
            );
        }
    }
    assert!(route.accepted().is_empty());
}

#[test]
fn a_spdif_sink_reading_becomes_a_spdif_route_with_its_own_source() {
    let sink = hwmedia::sink::Sink {
        name: "ALC1220 Digital".into(),
        kind: hwmedia::sink::OutputKind::Spdif,
        source: "/proc/asound/pcm hw:1,1".into(),
        profile: None,
        bitstream: hwmedia::sink::Bitstream::Unread("not listed".into()),
    };
    let route = sink_route(&sink).expect("a route");
    assert_eq!(route.kind, RouteKind::Spdif);
    assert_eq!(route.name, "ALC1220 Digital");
    assert_eq!(route.source, "/proc/asound/pcm hw:1,1");
    let analogue = hwmedia::sink::Sink {
        kind: hwmedia::sink::OutputKind::Speakers,
        bitstream: hwmedia::sink::Bitstream::Absent("analogue".into()),
        ..sink
    };
    assert!(sink_route(&analogue).is_none());
}

#[test]
fn a_platform_that_takes_only_pcm_refuses_every_bitstream_with_what_it_does_take() {
    let pcm_only = [platform_audio("pcm_s16le", 6, &[48_000], None, None)];
    let route = platform_route("webOS Starfish", &pcm_only);
    assert_eq!(route.pcm_channels, 6);
    for f in SinkFormat::ALL {
        assert_eq!(
            word(&route, f),
            "no: the platform pipeline takes only: pcm_s16le",
            "{f:?}"
        );
    }
    let with_ddp = [
        pcm_only[0].clone(),
        platform_audio("eac3", 8, &[48_000], None, None),
    ];
    let earc = sink_support::hdmi(
        "external_arc",
        &Eld::from_descriptors("avr", true, 0x4f, 0, &[]),
        None,
    );
    let unread = platform_route("tv", &with_ddp);
    assert!(unread.accepted().is_empty());
    assert!(word(&unread, SinkFormat::DolbyDigitalPlus).contains("sound output was not read"));
    let no_sads = platform_route_to("tv", &with_ddp, &earc);
    assert!(word(&no_sads, SinkFormat::DolbyDigitalPlus)
        .starts_with("unknown: the sound output external_arc"));
    let route = platform_route_to("tv", &with_ddp, &c4_earc());
    assert_eq!(route.accepted(), vec![SinkFormat::DolbyDigitalPlus]);
    assert!(word(&route, SinkFormat::DolbyAtmosDdPlus).starts_with("unknown: "));
    assert!(word(&platform_route("none", &[]), SinkFormat::Dts).ends_with("only: nothing"));
}

const C4_EARC_SADS: [[u8; 3]; 11] = [
    [0x0f, 0x7f, 0x07],
    [0x15, 0x07, 0x50],
    [0x3d, 0x1e, 0xc0],
    [0x57, 0x06, 0x03],
    [0x67, 0x7e, 0x03],
    [0x67, 0x7e, 0x03],
    [0x5f, 0x7e, 0x01],
    [0x5f, 0x7e, 0x01],
    [0x5f, 0x7e, 0x03],
    [0x5f, 0x7e, 0x03],
    [0x5f, 0x7e, 0x03],
];

fn c4_earc() -> hwmedia::sink::SinkReading {
    sink_support::hdmi(
        "external_arc",
        &Eld::from_sad_bytes("eARC", C4_EARC_SADS.concat()),
        Some(true),
    )
}

#[test]
fn the_c4_passes_dd_ddp_atmos_and_dts_only_when_its_pipeline_and_receiver_both_take_them() {
    let entry =
        |codec: &str, ch, atmos| platform_audio(codec, ch, &[32_000, 44_100, 48_000], None, atmos);
    let c4 = [
        entry("pcm_s16le", 2, None),
        entry("ac3", 6, None),
        entry("eac3", 8, Some(true)),
        entry("dts", 6, None),
    ];
    let route = platform_route_to("tv", &c4, &c4_earc());
    assert_eq!(
        route.accepted(),
        vec![
            SinkFormat::DolbyDigital,
            SinkFormat::DolbyDigitalPlus,
            SinkFormat::DolbyAtmosDdPlus,
            SinkFormat::Dts
        ]
    );
    assert!(word(&route, SinkFormat::DolbyTrueHd).contains("takes only: pcm_s16le, ac3, eac3, dts"));
    let speakers = platform_route_to("tv", &c4, &sink_support::speakers("tv_speaker"));
    assert!(speakers.accepted().is_empty());
    assert!(
        word(&speakers, SinkFormat::DolbyDigital).contains("tv_speaker, which takes no bitstream")
    );
    let bluetooth = platform_route_to("tv", &c4, &sink_support::no_bitstream("bt_soundbar"));
    assert!(bluetooth.accepted().is_empty());
    let optical = platform_route_to("tv", &c4, &sink_support::spdif("external_optical"));
    assert!(word(&optical, SinkFormat::DolbyDigitalPlus).starts_with("no: "));
    assert!(word(&optical, SinkFormat::DolbyDigital).starts_with("unknown: "));
}

#[cfg(all(target_os = "linux", feature = "ffmpeg"))]
#[test]
fn the_report_reads_the_connector_edid_first_and_the_alsa_eld_only_without_one() {
    use lumina_video_core::probe::passthrough_report;
    let root = std::env::temp_dir().join(format!("lumina-sink-report-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let (drm, asound) = (root.join("drm"), root.join("asound"));
    let connector = drm.join("card1-HDMI-A-1");
    std::fs::create_dir_all(&connector).unwrap();
    std::fs::create_dir_all(asound.join("card0")).unwrap();
    std::fs::write(connector.join("status"), "connected\n").unwrap();
    std::fs::write(
        connector.join("edid"),
        edid_with(&atmos_receiver(), 0x4f, "AVR"),
    )
    .unwrap();
    std::fs::write(
        asound.join("cards"),
        " 0 [HDMI          ]: HDA-Intel - HDA NVidia\n                      HDA NVidia at 0x1\n 1 [PCH           ]: HDA-Intel - HDA Intel PCH\n                      HDA Intel PCH at 0x2\n",
    )
    .unwrap();
    std::fs::write(
        asound.join("pcm"),
        "00-03: HDMI 0 : HDMI 0 : playback 1\n01-01: ALC Digital : ALC Digital : playback 1\n",
    )
    .unwrap();
    std::fs::write(
        asound.join("card0/eld#0.0"),
        "monitor_present\t\t1\neld_valid\t\t1\nmonitor_name\t\tAVR\nspeakers\t\t[0x4f] FL/FR\n\
         sad_count\t\t2\nsad0_coding_type\t[0x1] LPCM\nsad0_channels\t\t8\nsad0_rates\t\t[0x1ee0] x\n\
         sad1_coding_type\t[0xa] E-AC-3/DD+\nsad1_channels\t\t8\nsad1_rates\t\t[0xc0] 44100 48000\n",
    )
    .unwrap();
    let supported = |report: &serde_json::Value, route: usize, format: &str| {
        report["passthrough"][route]["formats"]
            .as_array()
            .unwrap()
            .iter()
            .find(|f| f["format"] == format)
            .map(|f| f["supported"].as_str().unwrap().to_string())
            .unwrap()
    };
    let with_edid = passthrough_report(&drm, &asound).json;
    assert_eq!(with_edid["passthrough"].as_array().unwrap().len(), 2);
    assert_eq!(with_edid["passthrough"][0]["name"], "card1-HDMI-A-1");
    assert_eq!(
        with_edid["passthrough"][0]["read_from"],
        "the connector EDID"
    );
    assert_eq!(with_edid["passthrough"][0]["pcm_channels"], 8);
    assert_eq!(
        supported(&with_edid, 0, "Dolby Atmos (Dolby Digital Plus)"),
        "yes"
    );
    assert_eq!(supported(&with_edid, 0, "DTS:X"), "yes");
    assert_eq!(with_edid["passthrough"][1]["route"], "S/PDIF");
    assert_eq!(supported(&with_edid, 1, "Dolby Digital"), "unknown");

    std::fs::write(connector.join("status"), "disconnected\n").unwrap();
    let eld_only = passthrough_report(&drm, &asound).json;
    assert_eq!(supported(&eld_only, 0, "Dolby Digital Plus"), "yes");
    assert_eq!(
        supported(&eld_only, 0, "Dolby Atmos (Dolby Digital Plus)"),
        "yes"
    );
    assert!(eld_only["passthrough"][0]["read_from"]
        .as_str()
        .unwrap()
        .contains("eld#0.0 and "));
    std::fs::remove_file(connector.join("edid")).unwrap();
    let eld_only = passthrough_report(&drm, &asound).json;
    assert!(eld_only["passthrough"][0]["read_from"]
        .as_str()
        .unwrap()
        .ends_with("eld#0.0"));
    assert_eq!(supported(&eld_only, 0, "Dolby Digital Plus"), "yes");
    assert_eq!(
        supported(&eld_only, 0, "Dolby Atmos (Dolby Digital Plus)"),
        "unknown"
    );
    assert_eq!(supported(&eld_only, 0, "DTS"), "no");
    let _ = std::fs::remove_dir_all(&root);
}
