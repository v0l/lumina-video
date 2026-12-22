use std::sync::Arc;

use crate::audio_passthrough::PlatformOutput;
use hwmedia::sink::Reading;

pub use crate::player_builder::SoundSource;

pub fn label(output: &PlatformOutput) -> String {
    match output {
        Reading::Unread(why) => format!("not read ({why})"),
        Reading::Read(sink) => match sink.entries() {
            [] => sink.name.clone(),
            entries => format!(
                "{}: {}",
                sink.name,
                entries
                    .iter()
                    .map(|e| e.format.short_label())
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
        },
    }
}

pub fn tv_sound() -> SoundSource {
    Arc::new(|| {
        let started = std::time::Instant::now();
        let output = hwmedia::webos::device::sink();
        tracing::info!(
            "presented: sound output read in {} ms: {}",
            started.elapsed().as_millis(),
            label(&output)
        );
        output
    })
}

#[cfg(test)]
mod tests {
    use crate::audio_passthrough::{platform_route_to, PlatformAudio, SinkFormat, Support};
    use hwmedia::webos::device::{sink_from, ArcState, SoundOutput, SoundReading};
    use hwmedia::{Codec, CodecCaps, Direction, Implementation, Media};

    fn c4() -> SoundReading {
        SoundReading {
            output: Ok(SoundOutput::Arc),
            arc: Ok(ArcState {
                activation: "eARC".into(),
                sads: vec![[0x15, 0x07, 0x50], [0x57, 0x06, 0x03], [0x3d, 0x1e, 0xc0]],
                object_audio: Some(true),
            }),
            route: None,
        }
    }

    fn c4_pipeline() -> Vec<PlatformAudio> {
        ["pcm_s16le", "ac3", "eac3", "dts"]
            .iter()
            .map(|c| {
                let mut caps = CodecCaps::new(
                    Media::Audio,
                    Direction::Decode,
                    Codec::Other(c.to_string()),
                    Implementation::Hardware,
                );
                caps.max_channels = 6;
                caps.sample_rates = vec![48_000];
                caps.object_audio = (*c == "eac3").then_some(true);
                caps
            })
            .collect()
    }

    #[test]
    fn the_c4_receiver_takes_dd_ddp_atmos_and_dts_from_the_pipeline() {
        let route = platform_route_to("tv", &c4_pipeline(), &sink_from(&c4()));
        assert_eq!(
            route.accepted(),
            vec![
                SinkFormat::DolbyDigital,
                SinkFormat::DolbyDigitalPlus,
                SinkFormat::DolbyAtmosDdPlus,
                SinkFormat::Dts
            ]
        );
    }

    #[test]
    fn speakers_and_an_unread_output_pass_nothing_for_sure() {
        let speakers = SoundReading {
            output: Ok(SoundOutput::TvSpeaker),
            arc: Err("not asked".into()),
            route: None,
        };
        let route = platform_route_to("tv", &c4_pipeline(), &sink_from(&speakers));
        assert!(route.accepted().is_empty());
        let unread = SoundReading {
            output: Err("no luna-send".into()),
            arc: Err("no luna-send".into()),
            route: None,
        };
        let route = platform_route_to("tv", &c4_pipeline(), &sink_from(&unread));
        assert!(route.accepted().is_empty());
        assert!(matches!(
            route.verdict(SinkFormat::DolbyDigital).map(|v| &v.support),
            Some(Support::Unknown(_))
        ));
    }

    #[test]
    fn optical_and_bluetooth_pass_nothing_for_sure() {
        for output in [SoundOutput::Optical, SoundOutput::Bluetooth] {
            let reading = SoundReading {
                output: Ok(output),
                arc: Err("not asked".into()),
                route: None,
            };
            let route = platform_route_to("tv", &c4_pipeline(), &sink_from(&reading));
            assert!(route.accepted().is_empty());
        }
    }
}
