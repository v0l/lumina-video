use std::path::Path;

use crate::audio_outlook::{AudioAbility, TrackFacts};
use crate::audio_policy::OutputPreference;
use crate::player_builder::PresentedLayer;
use crate::report::{CheckOptions, ProbeOptions, Report};

pub struct Planned {
    pub report: Report,
    pub tracks: Vec<TrackFacts>,
    pub ability: AudioAbility,
}

pub fn not_here(what: &str) -> String {
    format!(
        "{what} is not available on this platform ({}): this build has no FFmpeg probe for it",
        std::env::consts::OS
    )
}

#[cfg(probe_backend)]
pub fn caps(options: &ProbeOptions) -> Result<Report, String> {
    Ok(crate::probe::caps(options))
}

#[cfg(target_os = "android")]
pub fn caps(options: &ProbeOptions) -> Result<Report, String> {
    crate::android_play::caps(options.preference)
}

#[cfg(not(any(probe_backend, target_os = "android")))]
pub fn caps(_options: &ProbeOptions) -> Result<Report, String> {
    Err(not_here("play caps"))
}

#[cfg(probe_backend)]
pub fn measure_audio(seconds: u64, history: Option<&Path>) -> Result<Report, String> {
    crate::probe::measure_audio(seconds, history)
}

#[cfg(not(probe_backend))]
pub fn measure_audio(_seconds: u64, _history: Option<&Path>) -> Result<Report, String> {
    Err(not_here("play measure-audio"))
}

#[cfg(probe_backend)]
pub fn read_rate(source: &str, start_secs: u64, seconds: f64) -> Result<Report, String> {
    crate::probe::read_rate(source, start_secs, seconds)
}

#[cfg(not(probe_backend))]
pub fn read_rate(_source: &str, _start_secs: u64, _seconds: f64) -> Result<Report, String> {
    Err(not_here("play read"))
}

#[cfg(probe_backend)]
pub fn plan(
    source: &str,
    options: &ProbeOptions,
    layer: Option<PresentedLayer>,
    speaker_limit: Option<u32>,
) -> Result<Planned, String> {
    use crate::player_builder::{audio_ability, PlayerBuilder, PlayerRoute};

    let mut builder = PlayerBuilder::new(source)
        .start_at(options.start_secs as u32)
        .audio_preference(options.preference);
    if let Some(layer) = layer.clone() {
        builder = builder.with_presented_layer(layer);
    }
    let config = builder.negotiate();
    let mut report = match config.route() {
        PlayerRoute::Frames => crate::probe::plan(source, options)?,
        PlayerRoute::Presented => Report {
            json: serde_json::json!({
                "source": crate::media_info::redact_credentials(source),
                "plan": { "options": crate::report::options_json(&config.plan()?) },
            }),
        },
    };
    let ability = audio_ability(layer.as_ref(), speaker_limit, options.bitstream.as_ref())?;
    report.json["route"] = config.route().name().into();
    Ok(Planned {
        report,
        tracks: config.audio_tracks()?,
        ability,
    })
}

#[cfg(target_os = "android")]
pub fn plan(
    source: &str,
    options: &ProbeOptions,
    _layer: Option<PresentedLayer>,
    speaker_limit: Option<u32>,
) -> Result<Planned, String> {
    let (report, tracks) = crate::android_play::plan(source, options.preference)?;
    Ok(Planned {
        report,
        tracks,
        ability: crate::player_builder::audio_ability(None, speaker_limit, None)?,
    })
}

#[cfg(not(any(probe_backend, target_os = "android")))]
pub fn plan(
    _source: &str,
    _options: &ProbeOptions,
    _layer: Option<PresentedLayer>,
    _speaker_limit: Option<u32>,
) -> Result<Planned, String> {
    Err(not_here("play plan"))
}

fn android_only(then: Option<OutputPreference>) -> Result<(), String> {
    match then {
        Some(_) => Err("--then-prefer works on Android only".into()),
        None => Ok(()),
    }
}

#[cfg(probe_backend)]
pub fn check(
    source: &str,
    options: &CheckOptions,
    then: Option<OutputPreference>,
    layer: Option<PresentedLayer>,
) -> Result<Report, String> {
    android_only(then)?;
    match layer {
        Some(layer) => check_layer(source, options, layer),
        None => crate::probe::check(source, options),
    }
}

#[cfg(any(target_os = "android", target_os = "ios"))]
pub fn check(
    source: &str,
    options: &CheckOptions,
    then: Option<OutputPreference>,
    _layer: Option<PresentedLayer>,
) -> Result<Report, String> {
    crate::frame_play::check(
        source,
        options.probe.preference,
        then,
        std::time::Duration::from_secs_f64(options.seconds),
        options.probe.variant_height,
    )
}

#[cfg(not(any(probe_backend, target_os = "android", target_os = "ios")))]
pub fn check(
    _source: &str,
    _options: &CheckOptions,
    then: Option<OutputPreference>,
    _layer: Option<PresentedLayer>,
) -> Result<Report, String> {
    android_only(then)?;
    Err(not_here("play check"))
}

#[cfg(all(
    probe_backend,
    target_os = "linux",
    any(feature = "hwmedia", feature = "tv-pipeline")
))]
fn check_layer(
    source: &str,
    options: &CheckOptions,
    layer: PresentedLayer,
) -> Result<Report, String> {
    crate::presented::check_presented(
        source,
        &options.probe,
        options.seconds,
        options.switch_audio.as_ref(),
        layer,
    )
}

#[cfg(all(
    probe_backend,
    not(all(target_os = "linux", any(feature = "hwmedia", feature = "tv-pipeline")))
))]
fn check_layer(
    _source: &str,
    _options: &CheckOptions,
    _layer: PresentedLayer,
) -> Result<Report, String> {
    Err(not_here("play check on a platform video layer"))
}

#[cfg(not(all(
    target_os = "linux",
    ffmpeg_backend,
    any(feature = "hwmedia", feature = "tv-pipeline")
)))]
pub fn tv() -> Result<Report, String> {
    Err("play tv reads an LG TV's decoders and sound output, and this build is not for one".into())
}

#[cfg(all(
    target_os = "linux",
    ffmpeg_backend,
    any(feature = "hwmedia", feature = "tv-pipeline")
))]
pub use tv_set::{tv, tv_report_of};

#[cfg(all(
    target_os = "linux",
    ffmpeg_backend,
    any(feature = "hwmedia", feature = "tv-pipeline")
))]
mod tv_set {
    use hwmedia::webos::device::{read_device, read_sound, sink_from};
    use hwmedia::webos::device::{DeviceReading, SoundReading};
    use hwmedia::webos::offer;

    use crate::audio_passthrough::platform_route_to;
    use crate::report::Report;

    pub fn tv() -> Result<Report, String> {
        Ok(tv_report_of(&read_device(), &read_sound()))
    }

    pub fn tv_report_of(device: &DeviceReading, sound: &SoundReading) -> Report {
        let output = sink_from(sound);
        let audio = offer::starfish_audio_entries(device);
        let route = platform_route_to("tv", &audio, &output);
        let video: Vec<serde_json::Value> = offer::starfish_video_entries(device)
            .iter()
            .map(|e| {
                serde_json::json!({
                    "codec": e.codec.name(),
                    "max": format!("{}x{}@{}", e.max_width, e.max_height, e.max_frame_rate),
                    "hdr": e.hdr.iter().map(|h| format!("{h:?}")).collect::<Vec<_>>(),
                    "unverified": e.unverified,
                })
            })
            .collect();
        let formats: Vec<serde_json::Value> = route
            .formats
            .iter()
            .map(|v| {
                serde_json::json!({
                    "format": v.format.label(),
                    "support": v.support.word(),
                    "reason": v.support.reason(),
                    "max_channels": v.max_channels,
                })
            })
            .collect();
        Report {
            json: serde_json::json!({
                "read": offer::summary(device),
                "sound_output": crate::presented::sound_output::label(&output),
                "video": video,
                "passthrough": formats,
            }),
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use hwmedia::webos::device::*;

        fn c4_reading() -> (DeviceReading, SoundReading) {
            let audio = |name: &str, channels| AudioLimit {
                name: name.into(),
                channels,
            };
            (
                DeviceReading {
                    codec_file: Ok(CodecFile {
                        video: vec![VideoLimit {
                            name: "HEVC".into(),
                            codec: Some(hwmedia::Codec::Hevc),
                            max_width: 4096,
                            max_height: 2304,
                            max_frame_rate: 120,
                        }],
                        audio: vec![
                            audio("PCM", 2),
                            audio("AC3", 6),
                            audio("EAC3", 8),
                            audio("DTS", 6),
                        ],
                    }),
                    display: Ok(DisplayConfig {
                        hdr: Some(true),
                        dolby_vision: Some(true),
                        dolby_atmos: Some(true),
                    }),
                },
                SoundReading {
                    output: Ok(SoundOutput::Arc),
                    arc: Ok(ArcState {
                        activation: "eARC".into(),
                        sads: vec![[0x15, 0x07, 0x50], [0x57, 0x06, 0x03], [0x3d, 0x1e, 0xc0]],
                        object_audio: Some(true),
                    }),
                    route: None,
                },
            )
        }

        #[test]
        fn play_tv_prints_what_the_c4_said_and_both_verdicts_per_format() {
            let (device, sound) = c4_reading();
            let text = tv_report_of(&device, &sound).text();
            assert!(text.contains("EAC3 8"), "{text}");
            assert!(text.contains("dolby vision Some(true)"), "{text}");
            assert!(text.contains("sound_output: eARC"), "{text}");
            assert!(text.contains("DolbyVision"), "{text}");
            let json = tv_report_of(&device, &sound).json;
            let word = |label: &str| {
                json["passthrough"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .find(|f| f["format"] == label)
                    .map(|f| f["support"].as_str().unwrap().to_string())
            };
            assert_eq!(
                word("Dolby Atmos (Dolby Digital Plus)").as_deref(),
                Some("yes")
            );
            assert_eq!(word("DTS").as_deref(), Some("yes"));
            assert_eq!(word("Dolby TrueHD").as_deref(), Some("no"));
            let unread = DeviceReading {
                codec_file: Err("no file".into()),
                display: Err("no luna-send".into()),
            };
            let text = tv_report_of(&unread, &sound).text();
            assert!(text.contains("codec list not read: no file"), "{text}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_refusal_names_the_command_and_the_platform() {
        let why = not_here("play plan");
        assert!(why.starts_with("play plan is not available"), "{why}");
        assert!(why.contains(std::env::consts::OS), "{why}");
    }

    #[test]
    fn switching_the_preference_while_playing_is_android_only() {
        assert!(android_only(None).is_ok());
        assert!(android_only(Some(OutputPreference::PreferPcm)).is_err());
    }
}
