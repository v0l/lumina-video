use std::sync::Arc;

use hwmedia::sink::{Bitstream, OutputKind, Reading, Sink, SinkEntry, SinkReading};
use hwmedia::{Codec, CodecCaps, Direction, Implementation, Media};

use crate::audio_outlook::{AudioAbility, FrameSink, Receiver, TrackFacts};
use crate::audio_passthrough::{
    platform_route_to, AudioOutputCaps, BitstreamCodec, ChannelLayout, EldFormat, PassthroughRoute,
    SinkFormat,
};
use crate::audio_policy::{AudioCodec, OutputPreference, Route, SinkCaps};
use crate::media_backend::{
    AudioDecode, AudioDecoderProvider, AudioOutput, MediaError, StreamInfo,
};
use crate::media_info::AudioTrack;
use crate::playback_plan::{OptionState, PlanOption, SinkRange, AUDIO_BUFFER_STAGE};
use crate::player_api::AudioOut;

pub const PLAYER: &str = "ExoPlayer";

struct Encoding {
    name: &'static str,
    codec: BitstreamCodec,
    object_audio: bool,
}

const fn encoding(name: &'static str, codec: BitstreamCodec, object_audio: bool) -> Encoding {
    Encoding {
        name,
        codec,
        object_audio,
    }
}

const ENCODINGS: [Encoding; 7] = [
    encoding("ac3", BitstreamCodec::Ac3, false),
    encoding("eac3", BitstreamCodec::Eac3, false),
    encoding("eac3-joc", BitstreamCodec::Eac3, true),
    encoding("dts", BitstreamCodec::Dts, false),
    encoding("dts-hd", BitstreamCodec::DtsHd, false),
    encoding("dts-x", BitstreamCodec::DtsHd, true),
    encoding("truehd", BitstreamCodec::TrueHd, false),
];

fn encoding_named(name: &str) -> Option<&'static Encoding> {
    ENCODINGS.iter().find(|e| e.name == name)
}

fn eld_format(codec: BitstreamCodec) -> Option<EldFormat> {
    SinkFormat::ALL
        .iter()
        .find(|f| f.codec() == codec)
        .map(|f| f.eld_format())
}

fn codec_name(codec: BitstreamCodec) -> &'static str {
    match codec {
        BitstreamCodec::Ac3 => "ac3",
        BitstreamCodec::Eac3 => "eac3",
        BitstreamCodec::Dts => "dts",
        BitstreamCodec::DtsHd => "dtshd",
        BitstreamCodec::TrueHd => "truehd",
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BridgeOutput {
    pub routed: bool,
    pub hdmi: bool,
    pub name: String,
    pub channels: Vec<u32>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BridgeReading {
    pub encodings: Vec<String>,
    pub max_channels: u32,
    pub decoders: Vec<String>,
    pub outputs: Vec<BridgeOutput>,
}

fn numbers(field: Option<&&str>) -> Vec<u32> {
    field
        .map(|f| f.split(',').filter_map(|n| n.parse().ok()).collect())
        .unwrap_or_default()
}

impl BridgeReading {
    pub fn parse(payload: &str) -> BridgeReading {
        let mut out = BridgeReading::default();
        for line in payload.lines() {
            let fields: Vec<&str> = line.split('\t').collect();
            let text = |i: usize| fields.get(i).copied().unwrap_or_default().to_string();
            match fields[0] {
                "encoding" => out.encodings.push(text(1)),
                "channels" => out.max_channels = text(1).parse().unwrap_or_default(),
                "decoder" => out.decoders.push(text(1)),
                "output" => out.outputs.push(BridgeOutput {
                    routed: text(1) == "1",
                    hdmi: text(2) == "1",
                    name: text(3),
                    channels: numbers(fields.get(4)),
                }),
                _ => {}
            }
        }
        out
    }

    fn lists(&self, codec: BitstreamCodec) -> bool {
        self.encodings
            .iter()
            .filter_map(|n| encoding_named(n))
            .any(|e| e.codec == codec)
    }

    fn lists_object_audio(&self, codec: BitstreamCodec) -> bool {
        self.encodings
            .iter()
            .filter_map(|n| encoding_named(n))
            .any(|e| e.codec == codec && e.object_audio)
    }

    fn output(&self) -> Option<&BridgeOutput> {
        self.outputs
            .iter()
            .find(|o| o.routed)
            .or_else(|| self.outputs.iter().find(|o| o.hdmi))
            .or_else(|| self.outputs.first())
    }
}

struct PlatformDecoders(Vec<AudioCodec>);

impl AudioDecoderProvider for PlatformDecoders {
    fn name(&self) -> &str {
        PLAYER
    }

    fn supports(&self, stream: &StreamInfo) -> Result<(), String> {
        self.supports_codec(&stream.codec)
    }

    fn supports_codec(&self, codec: &str) -> Result<(), String> {
        self.0
            .contains(&AudioCodec::classify(codec))
            .then_some(())
            .ok_or_else(|| format!("this device has no {codec} decoder"))
    }

    fn open(&self, _: &StreamInfo, _: AudioOutput) -> Result<Box<dyn AudioDecode>, MediaError> {
        Err(MediaError::Unsupported(format!(
            "{PLAYER} opens the decoder itself"
        )))
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Orders {
    pub refuse: Vec<&'static str>,
    pub force: Vec<&'static str>,
    pub max_channels: u32,
}

impl Orders {
    pub fn payload(&self) -> String {
        format!(
            "refuse\t{}\nforce\t{}\nchannels\t{}",
            self.refuse.join(","),
            self.force.join(","),
            self.max_channels
        )
    }
}

#[derive(Debug, Clone)]
pub struct DeviceAudio {
    pub sink: SinkReading,
    pub player: BridgeReading,
}

impl DeviceAudio {
    fn sink_entries(&self) -> &[SinkEntry] {
        self.sink.read().map_or(&[], |s| s.entries())
    }

    fn sink_entry(&self, codec: BitstreamCodec) -> Option<&SinkEntry> {
        let format = eld_format(codec)?;
        self.sink_entries().iter().find(|e| e.format == format)
    }

    pub fn sends_dts_core(&self) -> bool {
        self.player.lists(BitstreamCodec::Dts) && !self.player.lists(BitstreamCodec::DtsHd)
    }

    fn player_sends(&self, codec: BitstreamCodec) -> bool {
        self.player.lists(codec) || (codec == BitstreamCodec::DtsHd && self.sends_dts_core())
    }

    fn output_name(&self) -> String {
        match (&self.sink, self.player.output()) {
            (Reading::Read(sink), _) => sink.name.clone(),
            (_, Some(output)) => output.name.clone(),
            _ => "sound output".into(),
        }
    }

    fn accepted(&self) -> SinkReading {
        let mut entries = self.sink_entries().to_vec();
        for codec in AudioCodec::BITSTREAMS
            .iter()
            .filter_map(|c| c.bitstream())
            .filter(|c| self.player_sends(*c))
        {
            let Some(format) = eld_format(codec) else {
                continue;
            };
            let object_audio = self.player.lists_object_audio(codec);
            match entries.iter_mut().find(|e| e.format == format) {
                Some(entry) if object_audio => entry.object_audio = Reading::Read(true),
                Some(_) => {}
                None => entries.push(SinkEntry {
                    format,
                    max_channels: 0,
                    sample_rates: Vec::new(),
                    object_audio: Reading::Read(object_audio),
                    native: Vec::new(),
                }),
            }
        }
        let player_answered = self.player.max_channels > 0;
        let sink_answered = self.sink.read().is_some();
        if entries.is_empty() && (sink_answered || !player_answered) {
            return self.sink.clone();
        }
        let (kind, source) = match &self.sink {
            Reading::Read(sink) => (sink.kind.clone(), sink.source.clone()),
            Reading::Unread(_) => (OutputKind::Other("unread".into()), PLAYER.to_string()),
        };
        Reading::Read(Sink {
            name: self.output_name(),
            kind,
            source,
            profile: None,
            bitstream: Bitstream::Listed(entries),
        })
    }

    fn pipeline(&self) -> Vec<CodecCaps> {
        AudioCodec::BITSTREAMS
            .iter()
            .filter_map(|c| c.bitstream())
            .map(|codec| {
                let mut caps = CodecCaps::new(
                    Media::Audio,
                    Direction::Decode,
                    Codec::Other(codec_name(codec).into()),
                    Implementation::Hardware,
                );
                let entry = self.sink_entry(codec);
                caps.max_channels = entry.map_or(0, |e| e.max_channels);
                caps.object_audio = Some(true);
                caps.unverified = (entry.is_some() && !self.player_sends(codec)).then(|| {
                    format!("the sound output lists it and {PLAYER}'s own check does not")
                });
                caps
            })
            .collect()
    }

    pub fn route(&self) -> PassthroughRoute {
        platform_route_to(PLAYER, &self.pipeline(), &self.accepted())
    }

    pub fn pcm_channels(&self) -> Result<u32, String> {
        let output = self
            .player
            .output()
            .ok_or("Android lists no sound output")?;
        output
            .channels
            .iter()
            .max()
            .copied()
            .ok_or_else(|| format!("{} does not say how many channels it takes", output.name))
    }

    fn frame_sink(&self) -> FrameSink {
        let read = self.pcm_channels();
        FrameSink {
            sink: SinkRange {
                name: self.output_name(),
                caps: SinkCaps::pcm(
                    read.clone()
                        .unwrap_or(u32::from(ChannelLayout::Stereo.channels())),
                ),
                rates: None,
                buffer_frames: None,
            },
            sink_unread: read.err(),
            routes: vec![self.route()],
            player: AudioOutputCaps {
                pcm_layouts: vec![
                    ChannelLayout::Mono,
                    ChannelLayout::Stereo,
                    ChannelLayout::Surround51,
                    ChannelLayout::Surround71,
                ],
                passthrough: AudioCodec::BITSTREAMS
                    .iter()
                    .filter_map(|c| c.bitstream())
                    .collect(),
                ..AudioOutputCaps::default()
            },
        }
    }

    pub fn decoders(&self) -> Vec<AudioCodec> {
        let mut out = vec![AudioCodec::Pcm];
        for mime in &self.player.decoders {
            let codec = AudioCodec::classify(mime);
            if codec != AudioCodec::Other && !out.contains(&codec) {
                out.push(codec);
            }
        }
        out
    }

    pub fn ability(&self) -> AudioAbility {
        AudioAbility::of_frames(
            self.frame_sink(),
            Arc::new(PlatformDecoders(self.decoders())),
        )
        .with_receiver(match &self.sink {
            Reading::Read(sink) => Ok(Receiver {
                name: sink.name.clone(),
                formats: self
                    .sink_entries()
                    .iter()
                    .map(|e| e.format.short_label().to_string())
                    .collect(),
            }),
            Reading::Unread(why) => Err(why.clone()),
        })
        .sending_dts_core(self.sends_dts_core())
    }

    fn passes(ability: &AudioAbility, track: &TrackFacts, preference: OutputPreference) -> bool {
        ability
            .outlook(std::slice::from_ref(track), preference)
            .is_ok_and(|o| o.route == Route::Passthrough)
    }

    pub fn orders(&self, preference: OutputPreference) -> Orders {
        let ability = self.ability();
        let widest = u32::from(ChannelLayout::Surround71.channels());
        let mut orders = Orders {
            max_channels: self.player.max_channels.max(widest),
            ..Orders::default()
        };
        for codec in AudioCodec::BITSTREAMS {
            let Some(bitstream) = codec.bitstream() else {
                continue;
            };
            let track = TrackFacts {
                codec: codec_name(bitstream).into(),
                channels: widest,
                ..TrackFacts::default()
            };
            let names = ENCODINGS.iter().filter(|e| e.codec == bitstream);
            if !Self::passes(&ability, &track, preference) {
                orders.refuse.extend(names.clone().map(|e| e.name));
            }
            if !Self::passes(&ability, &track, OutputPreference::PreferPassthrough) {
                continue;
            }
            let object_audio = self.player.lists_object_audio(bitstream)
                || self
                    .sink_entry(bitstream)
                    .is_some_and(|e| e.object_audio == Reading::Read(true));
            let core_only = bitstream == BitstreamCodec::DtsHd && self.sends_dts_core();
            if (!self.player_sends(bitstream) || self.player.max_channels < widest) && !core_only {
                orders.force.extend(
                    names
                        .filter(|e| !e.object_audio || object_audio)
                        .map(|e| e.name),
                );
            }
        }
        orders
    }

    pub fn options(&self, tracks: &[TrackFacts], preference: OutputPreference) -> Vec<PlanOption> {
        let mut options = self.ability().plan_options(tracks, preference);
        options.retain(|o| o.stage != AUDIO_BUFFER_STAGE);
        if self.sends_dts_core() {
            let hd = AudioCodec::DtsHd.display();
            for o in options.iter_mut().filter(|o| {
                o.state == OptionState::Chosen
                    && o.name.starts_with(hd)
                    && o.name.ends_with(Route::Passthrough.display())
            }) {
                o.reason.push_str(", the DTS core only");
            }
        }
        options
    }
}

pub fn facts_of(track: &AudioTrack) -> TrackFacts {
    TrackFacts {
        codec: track.codec.clone().unwrap_or_default(),
        profile: None,
        channels: track.channels.unwrap_or_default(),
        sample_rate: track.sample_rate,
        language: track.language.clone(),
        default: track.default,
        object_audio: track.object_audio,
    }
}

pub fn opened_output(payload: &str) -> Option<AudioOut> {
    let fields: Vec<&str> = payload.split('\t').collect();
    let [encoding, pcm, rate, channels, mime] = fields[..] else {
        return None;
    };
    let passthrough = pcm != "1";
    Some(AudioOut {
        passthrough,
        codec: AudioCodec::classify(if passthrough { encoding } else { mime })
            .display()
            .to_string(),
        channels: channels.parse().ok()?,
        atmos: passthrough && encoding_named(encoding).is_some_and(|e| e.object_audio),
        sample_rate: rate.parse().ok().filter(|r| *r > 0),
    })
}
