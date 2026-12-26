use hwmedia::sink::{
    Bitstream, Eld, EldFormat, EldLayout, OutputKind, Reading, Sink, SinkEntry, SinkReading,
};

use super::{plan_audio, AudioOutputCaps, AudioPlan, AudioSource, BitstreamCodec, Carrier};
use crate::audio_policy::{AudioCodec, OutputPreference};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SinkFormat {
    DolbyDigital,
    DolbyDigitalPlus,
    DolbyAtmosDdPlus,
    Dts,
    DtsHd,
    DtsX,
    DolbyTrueHd,
    DolbyAtmosTrueHd,
}

impl SinkFormat {
    pub const ALL: [SinkFormat; 8] = [
        SinkFormat::DolbyDigital,
        SinkFormat::DolbyDigitalPlus,
        SinkFormat::DolbyAtmosDdPlus,
        SinkFormat::Dts,
        SinkFormat::DtsHd,
        SinkFormat::DtsX,
        SinkFormat::DolbyTrueHd,
        SinkFormat::DolbyAtmosTrueHd,
    ];

    pub fn codec(self) -> BitstreamCodec {
        match self {
            SinkFormat::DolbyDigital => BitstreamCodec::Ac3,
            SinkFormat::DolbyDigitalPlus | SinkFormat::DolbyAtmosDdPlus => BitstreamCodec::Eac3,
            SinkFormat::Dts => BitstreamCodec::Dts,
            SinkFormat::DtsHd | SinkFormat::DtsX => BitstreamCodec::DtsHd,
            SinkFormat::DolbyTrueHd | SinkFormat::DolbyAtmosTrueHd => BitstreamCodec::TrueHd,
        }
    }

    pub fn eld_format(self) -> EldFormat {
        match self.codec() {
            BitstreamCodec::Ac3 => EldFormat::Ac3,
            BitstreamCodec::Eac3 => EldFormat::Eac3,
            BitstreamCodec::Dts => EldFormat::Dts,
            BitstreamCodec::DtsHd => EldFormat::DtsHd,
            BitstreamCodec::TrueHd => EldFormat::TrueHd,
        }
    }

    pub fn object_audio(self) -> bool {
        matches!(
            self,
            SinkFormat::DolbyAtmosDdPlus | SinkFormat::DtsX | SinkFormat::DolbyAtmosTrueHd
        )
    }

    pub fn label(self) -> String {
        match self {
            SinkFormat::DolbyAtmosDdPlus => "Dolby Atmos (Dolby Digital Plus)".into(),
            SinkFormat::DtsX => "DTS:X".into(),
            SinkFormat::DolbyAtmosTrueHd => "Dolby Atmos (TrueHD)".into(),
            other => other.eld_format().label(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RouteKind {
    Hdmi,
    Spdif,
    Platform,
}

impl RouteKind {
    pub fn label(self) -> &'static str {
        match self {
            RouteKind::Hdmi => "HDMI (ARC or eARC behind it is the sink's own)",
            RouteKind::Spdif => "S/PDIF",
            RouteKind::Platform => "platform media pipeline",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Support {
    Yes,
    No(String),
    Unknown(String),
}

impl Support {
    pub fn word(&self) -> &'static str {
        match self {
            Support::Yes => "yes",
            Support::No(_) => "no",
            Support::Unknown(_) => "unknown",
        }
    }

    pub fn reason(&self) -> Option<&str> {
        match self {
            Support::Yes => None,
            Support::No(why) | Support::Unknown(why) => Some(why),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FormatVerdict {
    pub format: SinkFormat,
    pub support: Support,
    pub max_channels: Option<u8>,
    pub rates_hz: Vec<u32>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PassthroughRoute {
    pub kind: RouteKind,
    pub name: String,
    pub source: String,
    pub pcm_channels: u32,
    pub formats: Vec<FormatVerdict>,
}

impl PassthroughRoute {
    pub fn verdict(&self, format: SinkFormat) -> Option<&FormatVerdict> {
        self.formats.iter().find(|v| v.format == format)
    }

    pub fn accepted(&self) -> Vec<SinkFormat> {
        self.formats
            .iter()
            .filter(|v| v.support == Support::Yes)
            .map(|v| v.format)
            .collect()
    }

    pub fn core_verdict(&self, codec: BitstreamCodec) -> Option<&FormatVerdict> {
        self.formats
            .iter()
            .find(|v| v.format.codec() == codec && !v.format.object_audio())
    }

    pub fn refusal(
        &self,
        codec: BitstreamCodec,
        source_rate: u32,
        preference: OutputPreference,
    ) -> Option<String> {
        let Some(verdict) = self.core_verdict(codec) else {
            return Some("the route has no verdict for this format".into());
        };
        match &verdict.support {
            Support::Yes => {}
            Support::No(why) => return Some(why.clone()),
            Support::Unknown(why) => {
                if preference != OutputPreference::PreferPassthrough {
                    return Some(format!(
                        "{why}; it is tried only when the output preference is {}",
                        OutputPreference::PreferPassthrough.label()
                    ));
                }
            }
        }
        (source_rate > 0
            && !verdict.rates_hz.is_empty()
            && !verdict.rates_hz.contains(&source_rate))
        .then(|| {
            format!(
                "the sink lists {:?} Hz for it and the source is {source_rate} Hz",
                verdict.rates_hz
            )
        })
    }

    pub fn unavailable(name: &str, why: &str) -> PassthroughRoute {
        PassthroughRoute {
            kind: RouteKind::Hdmi,
            name: name.to_string(),
            source: why.to_string(),
            pcm_channels: 0,
            formats: SinkFormat::ALL
                .iter()
                .map(|format| FormatVerdict {
                    format: *format,
                    support: Support::No(why.to_string()),
                    max_channels: None,
                    rates_hz: Vec::new(),
                })
                .collect(),
        }
    }
}

const PREFERRED_SOURCE_RATE: u32 = 48_000;

fn source_rate(entry: &SinkEntry) -> u32 {
    if entry.sample_rates.contains(&PREFERRED_SOURCE_RATE) {
        PREFERRED_SOURCE_RATE
    } else {
        entry
            .sample_rates
            .first()
            .copied()
            .unwrap_or(PREFERRED_SOURCE_RATE)
    }
}

fn hdmi_support(format: SinkFormat, entry: Option<&SinkEntry>, caps: &AudioOutputCaps) -> Support {
    let label = format.label();
    let Some(entry) = entry else {
        return Support::No(format!(
            "the sink does not list {}",
            format.eld_format().label()
        ));
    };
    let rate = source_rate(entry);
    let source = AudioSource {
        codec: Some(format.codec()),
        channels: entry.max_channels,
        sample_rate: rate,
    };
    let carried = matches!(
        plan_audio(&source, caps),
        AudioPlan::Passthrough { codec, .. } if codec == format.codec()
    );
    if !carried {
        let carrier = Carrier::for_codec(format.codec(), rate);
        return Support::No(match carrier {
            Some(c) => format!(
                "the sink lists it but not the {} Hz {} channel carrier it needs",
                c.sample_rate, c.channels
            ),
            None => format!("no IEC 61937 carrier exists for {label} at {rate} Hz"),
        });
    }
    if !format.object_audio() {
        return Support::Yes;
    }
    match &entry.object_audio {
        Reading::Read(true) => Support::Yes,
        Reading::Read(false) => Support::No(format!(
            "the sink lists {} without the object audio flag",
            format.eld_format().label()
        )),
        Reading::Unread(_) => Support::Unknown(format!(
            "the sink lists {} but this reading drops the descriptor byte that flags object audio",
            format.eld_format().label()
        )),
    }
}

fn hdmi_route_of(
    name: &str,
    source: &str,
    entries: &[SinkEntry],
    pcm_channels: u32,
) -> PassthroughRoute {
    let caps = AudioOutputCaps::from_sink_entries(entries);
    let formats = SinkFormat::ALL
        .iter()
        .map(|format| {
            let entry = entries.iter().find(|e| e.format == format.eld_format());
            FormatVerdict {
                format: *format,
                support: hdmi_support(*format, entry, &caps),
                max_channels: entry.map(|e| u8::try_from(e.max_channels).unwrap_or(u8::MAX)),
                rates_hz: entry.map(|e| e.sample_rates.clone()).unwrap_or_default(),
            }
        })
        .collect();
    PassthroughRoute {
        kind: RouteKind::Hdmi,
        name: name.to_string(),
        source: source.to_string(),
        pcm_channels,
        formats,
    }
}

pub fn hdmi_route(name: &str, source: &str, eld: &Eld) -> PassthroughRoute {
    let entries = match Sink::from_eld(OutputKind::Hdmi, name, source, eld) {
        Reading::Read(sink) => sink.entries().to_vec(),
        Reading::Unread(_) => Vec::new(),
    };
    hdmi_route_of(name, source, &entries, eld.layout().channels())
}

pub fn sink_route(sink: &Sink) -> Option<PassthroughRoute> {
    match sink.kind {
        OutputKind::Hdmi => {
            let pcm_channels = sink.entry(EldFormat::Lpcm).map_or(0, |e| {
                EldLayout::from_channels(u32::from(e.max_channels)).channels()
            });
            Some(hdmi_route_of(
                &sink.name,
                &sink.source,
                sink.entries(),
                pcm_channels,
            ))
        }
        OutputKind::Spdif => {
            let mut route = spdif_route(&sink.name);
            route.source = sink.source.clone();
            Some(route)
        }
        _ => None,
    }
}

pub const SPDIF_CHANNELS: u16 = 2;
pub const SPDIF_MAX_CARRIER_HZ: u32 = 48_000;

pub fn spdif_route(name: &str) -> PassthroughRoute {
    let formats = SinkFormat::ALL
        .iter()
        .map(|format| {
            let carrier = Carrier::for_codec(format.codec(), PREFERRED_SOURCE_RATE);
            let fits = carrier.is_some_and(|c| {
                c.channels <= SPDIF_CHANNELS && c.sample_rate <= SPDIF_MAX_CARRIER_HZ
            });
            let support = match (fits, format.object_audio(), carrier) {
                (true, false, _) => Support::Unknown(
                    "S/PDIF carries it, but the link has no return channel: what the receiver decodes cannot be read".into(),
                ),
                (_, _, Some(c)) => Support::No(format!(
                    "it needs a {} Hz {} channel carrier and S/PDIF carries {} channels at {} Hz",
                    c.sample_rate, c.channels, SPDIF_CHANNELS, SPDIF_MAX_CARRIER_HZ
                )),
                (_, _, None) => Support::No("no IEC 61937 carrier exists for it".into()),
            };
            FormatVerdict {
                format: *format,
                support,
                max_channels: None,
                rates_hz: Vec::new(),
            }
        })
        .collect();
    PassthroughRoute {
        kind: RouteKind::Spdif,
        name: name.to_string(),
        source: "the IEC 60958 consumer link".into(),
        pcm_channels: u32::from(SPDIF_CHANNELS),
        formats,
    }
}

pub type PlatformAudio = hwmedia::CodecCaps;
pub type PlatformOutput = SinkReading;

fn output_label(output: &PlatformOutput) -> String {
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

fn output_verdict(output: &PlatformOutput, format: SinkFormat) -> Support {
    let sink = match output {
        Reading::Unread(why) => {
            return Support::Unknown(format!("the active sound output was not read: {why}"))
        }
        Reading::Read(sink) => sink,
    };
    match (&sink.bitstream, &sink.kind) {
        (Bitstream::Absent(_), _) => Support::No(format!(
            "the sound output is {}, which takes no bitstream",
            sink.name
        )),
        (Bitstream::Unread(_), OutputKind::Spdif) => spdif_route(&sink.name)
            .verdict(format)
            .map(|v| v.support.clone())
            .unwrap_or_else(|| Support::No("no verdict".into())),
        (Bitstream::Unread(why), _) => Support::Unknown(format!(
            "the sound output {} does not say what it accepts: {why}",
            sink.name
        )),
        (Bitstream::Listed(entries), _) => {
            let Some(entry) = entries.iter().find(|e| e.format == format.eld_format()) else {
                return Support::No(format!(
                    "the receiver does not list {}",
                    format.eld_format().label()
                ));
            };
            if !format.object_audio() {
                return Support::Yes;
            }
            match &entry.object_audio {
                Reading::Read(true) => Support::Yes,
                Reading::Read(false) => Support::No(format!(
                    "the receiver lists {} without object audio",
                    format.eld_format().label()
                )),
                Reading::Unread(why) => Support::Unknown(why.clone()),
            }
        }
    }
}

fn both(pipeline: Support, output: Support) -> Support {
    match (pipeline, output) {
        (Support::No(a), _) => Support::No(a),
        (_, Support::No(b)) => Support::No(b),
        (Support::Unknown(a), Support::Unknown(b)) => Support::Unknown(format!("{a}; {b}")),
        (Support::Unknown(a), Support::Yes) | (Support::Yes, Support::Unknown(a)) => {
            Support::Unknown(a)
        }
        (Support::Yes, Support::Yes) => Support::Yes,
    }
}

pub fn platform_route(name: &str, offered: &[PlatformAudio]) -> PassthroughRoute {
    platform_route_to(
        name,
        offered,
        &Reading::Unread("the platform did not say".into()),
    )
}

pub fn platform_route_to(
    name: &str,
    offered: &[PlatformAudio],
    output: &PlatformOutput,
) -> PassthroughRoute {
    let listed = offered
        .iter()
        .map(|o| o.codec.name())
        .collect::<Vec<_>>()
        .join(", ");
    let formats = SinkFormat::ALL
        .iter()
        .map(|format| {
            let entry = offered
                .iter()
                .find(|o| AudioCodec::classify(o.codec.name()).bitstream() == Some(format.codec()));
            let pipeline = match entry {
                None => Support::No(format!(
                    "the platform pipeline takes only: {}",
                    if listed.is_empty() {
                        "nothing"
                    } else {
                        &listed
                    }
                )),
                Some(e) => match (&e.unverified, format.object_audio(), e.object_audio) {
                    (Some(why), _, _) => Support::Unknown(why.clone()),
                    (None, false, _) => Support::Yes,
                    (None, true, Some(true)) => Support::Yes,
                    (None, true, Some(false)) => Support::No(
                        "the platform says it has no object audio for this format".into(),
                    ),
                    (None, true, None) => Support::Unknown(
                        "the platform takes the bitstream but does not report object audio".into(),
                    ),
                },
            };
            let support = if entry.is_some() {
                both(pipeline, output_verdict(output, *format))
            } else {
                pipeline
            };
            FormatVerdict {
                format: *format,
                support,
                max_channels: entry
                    .filter(|e| e.max_channels != 0)
                    .map(|e| e.max_channels.min(u16::from(u8::MAX)) as u8),
                rates_hz: entry.map(|e| e.sample_rates.clone()).unwrap_or_default(),
            }
        })
        .collect();
    PassthroughRoute {
        kind: RouteKind::Platform,
        name: name.to_string(),
        source: format!(
            "the platform decoder list and the sound output ({})",
            output_label(output)
        ),
        pcm_channels: offered
            .iter()
            .filter(|o| o.codec.name().starts_with("pcm"))
            .map(|o| u32::from(o.max_channels))
            .max()
            .unwrap_or(0),
        formats,
    }
}
