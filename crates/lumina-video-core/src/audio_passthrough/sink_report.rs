use super::{plan_audio, AudioPlan, AudioSource, BitstreamCodec, Carrier, Eld, EldFormat, EldSad};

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
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DescriptorDetail {
    Read,
    Dropped,
}

const PREFERRED_SOURCE_RATE: u32 = 48_000;

fn source_rate(sad: &EldSad) -> u32 {
    if sad.rates_hz.contains(&PREFERRED_SOURCE_RATE) {
        PREFERRED_SOURCE_RATE
    } else {
        sad.rates_hz
            .first()
            .copied()
            .unwrap_or(PREFERRED_SOURCE_RATE)
    }
}

fn hdmi_support(
    format: SinkFormat,
    sad: Option<&EldSad>,
    eld: &Eld,
    detail: DescriptorDetail,
) -> Support {
    let label = format.label();
    let Some(sad) = sad else {
        return Support::No(format!(
            "the sink does not list {}",
            format.eld_format().label()
        ));
    };
    let Some(caps) = eld.caps() else {
        return Support::No("no sink is connected".into());
    };
    let rate = source_rate(sad);
    let source = AudioSource {
        codec: Some(format.codec()),
        channels: u16::from(sad.max_channels),
        sample_rate: rate,
    };
    let carried = matches!(
        plan_audio(&source, &caps),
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
    match detail {
        DescriptorDetail::Dropped => Support::Unknown(format!(
            "the sink lists {} but this reading drops the descriptor byte that flags object audio",
            format.eld_format().label()
        )),
        DescriptorDetail::Read if sad.object_audio() => Support::Yes,
        DescriptorDetail::Read => Support::No(format!(
            "the sink lists {} without the object audio flag",
            format.eld_format().label()
        )),
    }
}

pub fn hdmi_route(
    name: &str,
    source: &str,
    eld: &Eld,
    detail: DescriptorDetail,
) -> PassthroughRoute {
    let descriptors = eld.descriptors();
    let formats = SinkFormat::ALL
        .iter()
        .map(|format| {
            let sad = descriptors.iter().find(|s| s.format == format.eld_format());
            FormatVerdict {
                format: *format,
                support: hdmi_support(*format, sad, eld, detail),
                max_channels: sad.map(|s| s.max_channels),
                rates_hz: sad.map(|s| s.rates_hz.clone()).unwrap_or_default(),
            }
        })
        .collect();
    PassthroughRoute {
        kind: RouteKind::Hdmi,
        name: name.to_string(),
        source: source.to_string(),
        pcm_channels: eld.layout().channels(),
        formats,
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

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlatformAudio {
    pub codec: String,
    pub max_channels: u16,
    pub sample_rates: Vec<u32>,
    pub unverified: Option<String>,
    pub object_audio: Option<bool>,
}

impl PlatformAudio {
    pub fn new(
        codec: &str,
        max_channels: u16,
        sample_rates: &[u32],
        unverified: Option<&str>,
        object_audio: Option<bool>,
    ) -> PlatformAudio {
        PlatformAudio {
            codec: codec.to_string(),
            max_channels,
            sample_rates: sample_rates.to_vec(),
            unverified: unverified.map(str::to_string),
            object_audio,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PlatformOutput {
    Unread(String),
    Speakers(String),
    Hdmi { name: String, eld: Eld, object_audio: Option<bool> },
    Spdif(String),
    NoBitstream(String),
}

impl PlatformOutput {
    pub fn label(&self) -> String {
        match self {
            PlatformOutput::Unread(why) => format!("not read ({why})"),
            PlatformOutput::Speakers(n) | PlatformOutput::Spdif(n) | PlatformOutput::NoBitstream(n) => {
                n.clone()
            }
            PlatformOutput::Hdmi { name, eld, .. } => format!("{name}: {}", eld.accepts_summary()),
        }
    }

    fn verdict(&self, format: SinkFormat) -> Support {
        match self {
            PlatformOutput::Unread(why) => {
                Support::Unknown(format!("the active sound output was not read: {why}"))
            }
            PlatformOutput::Speakers(name) | PlatformOutput::NoBitstream(name) => {
                Support::No(format!("the sound output is {name}, which takes no bitstream"))
            }
            PlatformOutput::Spdif(name) => {
                let spdif = spdif_route(name);
                spdif
                    .verdict(format)
                    .map(|v| v.support.clone())
                    .unwrap_or_else(|| Support::No("no verdict".into()))
            }
            PlatformOutput::Hdmi { eld, object_audio, .. } => {
                let sad = eld
                    .descriptors()
                    .into_iter()
                    .find(|s| s.format == format.eld_format());
                let Some(sad) = sad else {
                    return Support::No(format!(
                        "the receiver does not list {}",
                        format.eld_format().label()
                    ));
                };
                if !format.object_audio() {
                    return Support::Yes;
                }
                if !sad.object_audio() {
                    return Support::No(format!(
                        "the receiver lists {} without the object audio flag",
                        format.eld_format().label()
                    ));
                }
                match object_audio {
                    Some(false) => Support::No("the TV reports its link has no object audio".into()),
                    _ => Support::Yes,
                }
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
        &PlatformOutput::Unread("the platform did not say".into()),
    )
}

pub fn platform_route_to(
    name: &str,
    offered: &[PlatformAudio],
    output: &PlatformOutput,
) -> PassthroughRoute {
    let listed = offered
        .iter()
        .map(|o| o.codec.as_str())
        .collect::<Vec<_>>()
        .join(", ");
    let formats = SinkFormat::ALL
        .iter()
        .map(|format| {
            let entry = offered
                .iter()
                .find(|o| BitstreamCodec::from_codec_name(&o.codec, None) == Some(format.codec()));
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
                both(pipeline, output.verdict(*format))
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
        source: format!("the platform decoder list and the sound output ({})", output.label()),
        pcm_channels: offered
            .iter()
            .filter(|o| o.codec.starts_with("pcm"))
            .map(|o| u32::from(o.max_channels))
            .max()
            .unwrap_or(0),
        formats,
    }
}

const SPDIF_NAME_MARKS: [&str; 4] = ["digital", "s/pdif", "spdif", "iec958"];

pub fn spdif_devices(proc_asound_pcm: &str) -> Vec<String> {
    proc_asound_pcm
        .lines()
        .filter_map(|line| {
            let (id, rest) = line.split_once(": ")?;
            let name = rest.split(" : ").next()?.trim();
            let playback = line.contains("playback");
            let lower = name.to_lowercase();
            let digital = SPDIF_NAME_MARKS.iter().any(|m| lower.contains(m));
            let (card, device) = id.split_once('-')?;
            let (card, device) = (card.parse::<u32>().ok()?, device.parse::<u32>().ok()?);
            (playback && digital).then(|| format!("hw:{card},{device} {name}"))
        })
        .collect()
}
