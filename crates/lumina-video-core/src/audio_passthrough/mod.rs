#[cfg(not(target_arch = "wasm32"))]
mod bitstream;
#[cfg(not(target_arch = "wasm32"))]
mod device;
pub mod framing;
mod iec61937;
mod sink_report;
#[cfg(all(
    ffmpeg_backend,
    any(target_os = "linux", target_os = "macos", target_os = "windows")
))]
mod thread;

#[cfg(all(
    ffmpeg_backend,
    any(target_os = "linux", target_os = "macos", target_os = "windows")
))]
pub use thread::{Handover, PassthroughExit, PassthroughThread};

#[cfg(not(target_arch = "wasm32"))]
pub use bitstream::{
    source_of, BitstreamReader, CompressedFrame, PassthroughError, PassthroughPlayer,
    PassthroughSink, Pump, SinkError, CODEC_CHANGE_PAUSE, SEEK_PAUSE,
};
#[cfg(not(target_arch = "wasm32"))]
pub use device::{
    player_caps, BitstreamDevice, BitstreamOutput, BitstreamTracks, Bitstreaming, PREFERS_PCM,
};
pub use framing::FramingError;
pub use hwmedia::sink::{
    DescriptorDetail, Eld, EldFormat, EldLayout, EldSad, OutputKind, SinkReading,
};
use hwmedia::sink::{Reading, Sink, SinkEntry};
pub use iec61937::{Iec61937Packer, PackError};
pub use sink_report::{
    hdmi_route, platform_route, platform_route_to, sink_route, spdif_route, FormatVerdict,
    PassthroughRoute, PlatformAudio, PlatformOutput, RouteKind, SinkFormat, Support,
    SPDIF_CHANNELS, SPDIF_MAX_CARRIER_HZ,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum BitstreamCodec {
    Ac3,
    Eac3,
    Dts,
    DtsHd,
    TrueHd,
}

impl BitstreamCodec {
    pub fn from_codec_name(name: &str, profile: Option<&str>) -> Option<Self> {
        match name {
            "ac3" => Some(Self::Ac3),
            "eac3" => Some(Self::Eac3),
            "truehd" => Some(Self::TrueHd),
            "dts" | "dca" => {
                let hd = profile.is_some_and(|p| p.contains("HD") || p.contains("DTS:X"));
                Some(if hd { Self::DtsHd } else { Self::Dts })
            }
            _ => None,
        }
    }

    pub fn needs_hbr(self) -> bool {
        matches!(self, Self::DtsHd | Self::TrueHd)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ChannelLayout {
    Mono,
    Stereo,
    Surround51,
    Surround71,
}

impl ChannelLayout {
    pub fn channels(self) -> u16 {
        match self {
            Self::Mono => 1,
            Self::Stereo => 2,
            Self::Surround51 => 6,
            Self::Surround71 => 8,
        }
    }

    pub fn largest_within(channels: u16) -> Self {
        match channels {
            0 | 1 => Self::Mono,
            2..=5 => Self::Stereo,
            6 | 7 => Self::Surround51,
            _ => Self::Surround71,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudioOutputCaps {
    pub pcm_layouts: Vec<ChannelLayout>,
    pub pcm_rates: Vec<u32>,
    pub passthrough: Vec<BitstreamCodec>,
    pub max_carrier_rate: u32,
    pub hbr: bool,
}

impl Default for AudioOutputCaps {
    fn default() -> Self {
        Self {
            pcm_layouts: vec![ChannelLayout::Stereo],
            pcm_rates: Vec::new(),
            passthrough: Vec::new(),
            max_carrier_rate: 0,
            hbr: false,
        }
    }
}

impl AudioOutputCaps {
    pub fn from_short_audio_descriptors(sads: &[u8]) -> Self {
        let eld = Eld::from_sad_bytes("", sads.to_vec());
        match Sink::from_eld(OutputKind::Hdmi, "", "", &eld) {
            Reading::Read(sink) => Self::from_sink_entries(sink.entries()),
            Reading::Unread(_) => Self::from_sink_entries(&[]),
        }
    }

    pub fn from_eld(eld: &Eld) -> Option<Self> {
        eld.connected
            .then(|| Self::from_short_audio_descriptors(&eld.sads))
    }

    pub fn from_sink_entries(entries: &[SinkEntry]) -> Self {
        let mut caps = Self {
            pcm_layouts: Vec::new(),
            ..Self::default()
        };
        for entry in entries {
            let channels = entry.max_channels;
            let rate_list = &entry.sample_rates;
            match entry.format {
                EldFormat::Lpcm => {
                    let top = ChannelLayout::largest_within(channels);
                    for layout in [
                        ChannelLayout::Stereo,
                        ChannelLayout::Surround51,
                        ChannelLayout::Surround71,
                    ] {
                        if layout <= top && !caps.pcm_layouts.contains(&layout) {
                            caps.pcm_layouts.push(layout);
                        }
                    }
                    for rate in rate_list {
                        if !caps.pcm_rates.contains(rate) {
                            caps.pcm_rates.push(*rate);
                        }
                        caps.max_carrier_rate = caps.max_carrier_rate.max(*rate);
                    }
                    if channels >= 8 && rate_list.contains(&192_000) {
                        caps.hbr = true;
                    }
                }
                EldFormat::Ac3 => caps.add_passthrough(BitstreamCodec::Ac3),
                EldFormat::Dts => caps.add_passthrough(BitstreamCodec::Dts),
                EldFormat::Eac3 => {
                    caps.add_passthrough(BitstreamCodec::Eac3);
                    for rate in rate_list {
                        if let Some(carrier) = Carrier::for_codec(BitstreamCodec::Eac3, *rate) {
                            caps.max_carrier_rate = caps.max_carrier_rate.max(carrier.sample_rate);
                        }
                    }
                }
                EldFormat::DtsHd => {
                    caps.add_passthrough(BitstreamCodec::DtsHd);
                    caps.hbr = true;
                }
                EldFormat::TrueHd => {
                    caps.add_passthrough(BitstreamCodec::TrueHd);
                    caps.hbr = true;
                }
                _ => {}
            }
        }
        caps.pcm_layouts.sort();
        caps.pcm_rates.sort_unstable();
        if caps.pcm_layouts.is_empty() {
            caps.pcm_layouts.push(ChannelLayout::Stereo);
        }
        caps
    }

    fn add_passthrough(&mut self, codec: BitstreamCodec) {
        if !self.passthrough.contains(&codec) {
            self.passthrough.push(codec);
        }
    }

    pub fn max_pcm_channels(&self) -> u32 {
        let widest = self.pcm_layouts.iter().max();
        u32::from(widest.unwrap_or(&ChannelLayout::Stereo).channels())
    }

    pub fn accepts(&self, codec: BitstreamCodec) -> bool {
        self.passthrough.contains(&codec)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AudioSource {
    pub codec: Option<BitstreamCodec>,
    pub channels: u16,
    pub sample_rate: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Carrier {
    pub sample_rate: u32,
    pub channels: u16,
}

impl Carrier {
    pub fn for_codec(codec: BitstreamCodec, source_rate: u32) -> Option<Self> {
        let family_192 = match source_rate {
            32_000 => None,
            44_100 | 88_200 | 176_400 => Some(176_400),
            48_000 | 96_000 | 192_000 => Some(192_000),
            _ => None,
        };
        match codec {
            BitstreamCodec::Ac3 => Some(Self {
                sample_rate: source_rate,
                channels: 2,
            }),
            BitstreamCodec::Dts => Some(Self {
                sample_rate: dts_core_rate(source_rate),
                channels: 2,
            }),
            BitstreamCodec::Eac3 => match source_rate {
                44_100 | 48_000 => Some(Self {
                    sample_rate: source_rate * 4,
                    channels: 2,
                }),
                _ => None,
            },
            BitstreamCodec::DtsHd | BitstreamCodec::TrueHd => family_192.map(|rate| Self {
                sample_rate: rate,
                channels: 8,
            }),
        }
    }

    pub fn bytes_per_second(self) -> u64 {
        u64::from(self.sample_rate) * u64::from(self.channels) * 2
    }
}

pub fn dts_core_rate(stream_rate: u32) -> u32 {
    let mut rate = stream_rate;
    while rate > 48_000 && rate.is_multiple_of(2) {
        rate /= 2;
    }
    rate
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AudioPlan {
    Pcm {
        layout: ChannelLayout,
        sample_rate: u32,
    },
    Passthrough {
        codec: BitstreamCodec,
        carrier: Carrier,
    },
}

pub fn plan_audio(source: &AudioSource, caps: &AudioOutputCaps) -> AudioPlan {
    if let Some(plan) = source
        .codec
        .and_then(|codec| passthrough_plan(codec, source.sample_rate, caps))
    {
        return plan;
    }
    pcm_plan(source, caps)
}

fn passthrough_plan(
    codec: BitstreamCodec,
    sample_rate: u32,
    caps: &AudioOutputCaps,
) -> Option<AudioPlan> {
    let fits = |codec: BitstreamCodec| {
        let carrier = Carrier::for_codec(codec, sample_rate)?;
        let link_ok = if codec.needs_hbr() {
            caps.hbr
        } else {
            carrier.sample_rate <= caps.max_carrier_rate || caps.max_carrier_rate == 0
        };
        (caps.accepts(codec) && link_ok).then_some(AudioPlan::Passthrough { codec, carrier })
    };
    match codec {
        BitstreamCodec::DtsHd => fits(BitstreamCodec::DtsHd).or_else(|| fits(BitstreamCodec::Dts)),
        other => fits(other),
    }
}

fn pcm_plan(source: &AudioSource, caps: &AudioOutputCaps) -> AudioPlan {
    let within = caps
        .pcm_layouts
        .iter()
        .copied()
        .filter(|l| l.channels() <= source.channels.max(1))
        .max();
    let layout = within
        .or_else(|| caps.pcm_layouts.iter().copied().min())
        .unwrap_or(ChannelLayout::Stereo);
    let sample_rate = if caps.pcm_rates.is_empty() || caps.pcm_rates.contains(&source.sample_rate) {
        source.sample_rate
    } else {
        caps.pcm_rates
            .iter()
            .copied()
            .find(|r| *r >= source.sample_rate)
            .or_else(|| caps.pcm_rates.last().copied())
            .unwrap_or(source.sample_rate)
    };
    AudioPlan::Pcm {
        layout,
        sample_rate,
    }
}

pub fn pcm_output_channels(
    source: &AudioSource,
    caps: &AudioOutputCaps,
    device_channels: u16,
) -> u16 {
    let pcm_caps = AudioOutputCaps {
        passthrough: Vec::new(),
        ..caps.clone()
    };
    let wanted = match plan_audio(source, &pcm_caps) {
        AudioPlan::Pcm { layout, .. } => layout.channels(),
        AudioPlan::Passthrough { .. } => ChannelLayout::Stereo.channels(),
    };
    ChannelLayout::largest_within(wanted.min(device_channels.max(1))).channels()
}

#[cfg(test)]
mod tests;
