use hwmedia::sink::android::{read_with, AudioSystem};
use hwmedia::sink::android_recorded::Recorded;
use hwmedia::sink::{Reading, SinkReading};
use lumina_video_core::android_audio::{opened_output, BridgeReading, DeviceAudio};
use lumina_video_core::audio_outlook::TrackFacts;
use lumina_video_core::audio_passthrough::BitstreamCodec;
use lumina_video_core::audio_policy::{AudioCodec, OutputPreference, Route};
use lumina_video_core::playback_plan::OptionState;

const FORMATS: [(&str, &str, &str, AudioCodec); 5] = [
    ("ac3", "ENCODING_AC3", "ac3", AudioCodec::Ac3),
    ("eac3", "ENCODING_E_AC3", "eac3", AudioCodec::Eac3),
    ("dts", "ENCODING_DTS", "dts", AudioCodec::Dts),
    ("dts-hd", "ENCODING_DTS_HD", "dtshd", AudioCodec::DtsHd),
    (
        "truehd",
        "ENCODING_DOLBY_TRUEHD",
        "truehd",
        AudioCodec::TrueHd,
    ),
];
const NOTHING: u32 = 0;
const EVERYTHING: u32 = (1 << FORMATS.len()) - 1;

fn listed(
    set: u32,
) -> impl Iterator<
    Item = (
        usize,
        &'static (&'static str, &'static str, &'static str, AudioCodec),
    ),
> {
    FORMATS
        .iter()
        .enumerate()
        .filter(move |(i, _)| set & (1 << i) != 0)
}

fn android_sink(set: u32) -> SinkReading {
    let mut text = String::from("api 33\noutput 7 TYPE_HDMI receiver\nrouted 7\n");
    for (_, (_, encoding, ..)) in listed(set) {
        text.push_str(&format!(
            "direct {encoding} 48000 CHANNEL_OUT_7POINT1_SURROUND - AUDIO_ENCAPSULATION_TYPE_NONE\n"
        ));
    }
    let recorded = Recorded::parse(&text).unwrap();
    assert_eq!(recorded.api_level(), Ok(33));
    read_with(&recorded)
}

fn unread() -> SinkReading {
    Reading::Unread("Android API 28 is below 29".into())
}

fn bridge(set: u32, max_channels: u32, hdmi: Option<&str>, decoders: &[&str]) -> BridgeReading {
    let mut text = format!("channels\t{max_channels}\n");
    for (_, (name, ..)) in listed(set) {
        text.push_str(&format!("encoding\t{name}\n"));
    }
    for d in decoders {
        text.push_str(&format!("decoder\taudio/{d}\n"));
    }
    if let Some(channels) = hdmi {
        text.push_str(&format!("output\t1\t1\treceiver\t{channels}\n"));
    }
    BridgeReading::parse(&text)
}

fn device(sink: SinkReading, player: BridgeReading) -> DeviceAudio {
    DeviceAudio { sink, player }
}

fn track(codec: &str, channels: u32) -> TrackFacts {
    TrackFacts {
        codec: codec.into(),
        channels,
        sample_rate: Some(48_000),
        default: true,
        ..TrackFacts::default()
    }
}

#[test]
fn every_sink_ability_has_a_route_or_a_reason() {
    for sink_set in NOTHING..=EVERYTHING {
        for player_set in [NOTHING, sink_set, EVERYTHING] {
            for decodes in [true, false] {
                for hdmi in [None, Some("2"), Some("2,6,8"), Some("")] {
                    let names: Vec<&str> = FORMATS.iter().map(|f| f.2).collect();
                    let audio = device(
                        android_sink(sink_set),
                        bridge(player_set, 8, hdmi, if decodes { &names } else { &[] }),
                    );
                    for preference in OutputPreference::ALL {
                        check_cell(&audio, sink_set, player_set, decodes, preference);
                    }
                }
            }
        }
    }
}

fn check_cell(
    audio: &DeviceAudio,
    sink_set: u32,
    player_set: u32,
    decodes: bool,
    preference: OutputPreference,
) {
    let ability = audio.ability();
    let orders = audio.orders(preference);
    for (i, (name, _, codec, class)) in FORMATS.iter().enumerate() {
        let core = *class == AudioCodec::DtsHd && audio.sends_dts_core();
        let player = player_set & (1 << i) != 0 || core;
        let sink = sink_set & (1 << i) != 0;
        let can_pass = player || (sink && preference == OutputPreference::PreferPassthrough);
        let cell = format!(
            "{name} sink {sink_set:05b} player {player_set:05b} decodes {decodes} {preference:?}"
        );
        let tracks = [track(codec, 6)];
        let options = audio.options(&tracks, preference);
        assert!(
            options
                .iter()
                .all(|o| o.state == OptionState::Chosen || !o.reason.is_empty()),
            "{cell}"
        );
        let passes = can_pass && !(decodes && preference == OutputPreference::PreferPcm);
        match ability.outlook(&tracks, preference) {
            Ok(out) => {
                assert_eq!(out.out.passthrough, passes, "{cell}");
                assert!(out.out.channels > 0, "{cell}");
                assert!(
                    options.iter().any(|o| o.state == OptionState::Chosen),
                    "{cell}"
                );
            }
            Err(why) => {
                assert!(!can_pass && !decodes && !why.is_empty(), "{cell}: {why}");
                assert!(
                    options.iter().any(|o| o.state == OptionState::Refused),
                    "{cell}"
                );
            }
        }
        assert_eq!(orders.refuse.contains(name), !passes, "{cell}: {orders:?}");
        assert_eq!(
            orders.force.contains(name),
            sink && !player,
            "{cell}: {orders:?}"
        );
    }
}

#[test]
fn a_box_below_android_10_uses_what_the_player_reads() {
    let audio = device(unread(), bridge(0b00001, 6, Some("2,6"), &["ac3", "dts"]));
    let ability = audio.ability();
    let ac3 = ability
        .outlook(&[track("ac3", 6)], OutputPreference::Auto)
        .unwrap();
    assert_eq!(ac3.route, Route::Passthrough);
    assert_eq!(ac3.out.display(), "Dolby Digital bitstream, 5.1");
    let dts = ability
        .outlook(&[track("dts", 6)], OutputPreference::Auto)
        .unwrap();
    assert!(!dts.out.passthrough);
    assert_eq!(dts.out.channels, 6);
}

#[test]
fn without_hdmi_the_sound_is_decoded_and_the_reason_is_told() {
    let audio = device(
        android_sink(NOTHING),
        bridge(NOTHING, 2, Some("2"), &["ac3"]),
    );
    let out = audio
        .ability()
        .outlook(&[track("ac3", 6)], OutputPreference::Auto)
        .unwrap();
    assert_eq!((out.route, out.out.channels), (Route::DecodeDownmix, 2));
    let options = audio.options(&[track("ac3", 6)], OutputPreference::Auto);
    assert!(options
        .iter()
        .any(|o| o.state == OptionState::Refused && o.reason.contains("takes no bitstream")));
}

#[test]
fn dts_hd_goes_out_as_its_core_when_only_dts_is_taken() {
    let audio = device(android_sink(0b00100), bridge(0b00100, 6, Some("2"), &[]));
    assert!(audio.sends_dts_core());
    let out = audio
        .ability()
        .outlook(&[track("dtshd", 8)], OutputPreference::Auto)
        .unwrap();
    assert_eq!((out.out.passthrough, out.out.codec.as_str()), (true, "DTS"));
    let options = audio.options(&[track("dtshd", 8)], OutputPreference::Auto);
    let chosen = options
        .iter()
        .find(|o| o.state == OptionState::Chosen)
        .unwrap();
    assert!(chosen.reason.contains("DTS core only"), "{chosen:?}");
}

#[test]
fn a_narrower_player_limit_is_widened_for_a_wide_bitstream() {
    let audio = device(android_sink(0b10000), bridge(0b10000, 6, Some("2,8"), &[]));
    let orders = audio.orders(OutputPreference::Auto);
    assert!(orders.force.contains(&"truehd"), "{orders:?}");
    assert_eq!(orders.max_channels, 8);
}

#[test]
fn what_the_player_opened_is_read_back() {
    for (payload, shown, passthrough, rate) in [
        (
            "ac3\t0\t48000\t6\taudio/ac3",
            "Dolby Digital bitstream, 5.1",
            true,
            48_000,
        ),
        (
            "eac3-joc\t0\t48000\t6\taudio/eac3-joc",
            "Dolby Digital Plus Atmos bitstream, 5.1",
            true,
            48_000,
        ),
        (
            "dts\t0\t48000\t6\taudio/vnd.dts.hd",
            "DTS bitstream, 5.1",
            true,
            48_000,
        ),
        (
            "truehd\t0\t192000\t8\taudio/true-hd",
            "TrueHD bitstream, 7.1",
            true,
            192_000,
        ),
        (
            "2\t1\t44100\t2\taudio/mp4a-latm",
            "PCM stereo",
            false,
            44_100,
        ),
    ] {
        let out = opened_output(payload).unwrap();
        assert_eq!(
            out.display().to_lowercase(),
            shown.to_lowercase(),
            "{payload}"
        );
        assert_eq!(
            (out.passthrough, out.sample_rate),
            (passthrough, Some(rate))
        );
    }
    assert_eq!(opened_output(""), None);
}

#[test]
fn every_android_type_is_classified() {
    for (text, codec) in [
        ("audio/ac3", AudioCodec::Ac3),
        ("audio/eac3", AudioCodec::Eac3),
        ("audio/eac3-joc", AudioCodec::Eac3),
        ("ec-3", AudioCodec::Eac3),
        ("audio/vnd.dts", AudioCodec::Dts),
        ("audio/vnd.dts.hd", AudioCodec::DtsHd),
        ("audio/vnd.dts.uhd;profile=p2", AudioCodec::DtsHd),
        ("audio/true-hd", AudioCodec::TrueHd),
        ("audio/mp4a-latm", AudioCodec::Aac),
        ("mp4a.40.2", AudioCodec::Aac),
        ("audio/mpeg", AudioCodec::Mp3),
        ("audio/raw", AudioCodec::Pcm),
        ("audio/opus", AudioCodec::Opus),
        ("audio/flac", AudioCodec::Flac),
        ("audio/vorbis", AudioCodec::Vorbis),
    ] {
        assert_eq!(AudioCodec::classify(text), codec, "{text}");
    }
    assert!(AudioCodec::Eac3.bitstream() == Some(BitstreamCodec::Eac3));
}
