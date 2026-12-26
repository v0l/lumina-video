use std::sync::Arc;
use std::time::Duration;

use super::{
    AudioOutputCaps, BitstreamCodec, ChannelLayout, PassthroughRoute, PassthroughSink, SinkError,
};
use crate::audio_policy::{AudioCodec, OutputPreference, TrackDesc};

pub trait BitstreamDevice: Send + Sync {
    fn route(&self) -> PassthroughRoute;
    fn sink(&self) -> Result<Box<dyn PassthroughSink>, SinkError>;
    fn lip_sync_offset(&self) -> Duration {
        Duration::ZERO
    }
}

#[derive(Clone)]
pub struct BitstreamOutput(Arc<dyn BitstreamDevice>);

impl BitstreamOutput {
    pub fn new(device: impl BitstreamDevice + 'static) -> Self {
        Self(Arc::new(device))
    }

    pub fn route(&self) -> PassthroughRoute {
        self.0.route()
    }

    pub fn sink(&self) -> Result<Box<dyn PassthroughSink>, SinkError> {
        self.0.sink()
    }

    pub fn lip_sync_offset(&self) -> Duration {
        self.0.lip_sync_offset()
    }
}

impl std::fmt::Debug for BitstreamOutput {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("BitstreamOutput")
    }
}

pub const PREFERS_PCM: &str = "the output preference ranks PCM first, so the sound is decoded";

fn all_codecs() -> impl Iterator<Item = BitstreamCodec> {
    AudioCodec::BITSTREAMS
        .into_iter()
        .filter_map(AudioCodec::bitstream)
}

pub fn player_caps(pcm: &AudioOutputCaps) -> AudioOutputCaps {
    AudioOutputCaps {
        passthrough: all_codecs().collect(),
        max_carrier_rate: 0,
        hbr: true,
        ..pcm.clone()
    }
}

#[derive(Debug, Clone)]
pub struct Bitstreaming {
    pub output: BitstreamOutput,
    pub preference: OutputPreference,
}

#[derive(Debug, Clone, PartialEq)]
pub struct BitstreamTracks {
    pub caps: AudioOutputCaps,
    pub tracks: Vec<Result<(), String>>,
    pub opening: u32,
}

impl BitstreamTracks {
    pub fn closed(route: &PassthroughRoute, preference: OutputPreference) -> Option<String> {
        let refusals: Vec<String> = all_codecs()
            .map(|c| route.refusal(c, 0, preference))
            .collect::<Option<_>>()?;
        Some(format!("{}: {}", route.name, refusals.first()?))
    }

    pub fn plan(
        route: &PassthroughRoute,
        preference: OutputPreference,
        pcm_channels: u32,
        tracks: &[(TrackDesc, u32)],
        opening: u32,
    ) -> Self {
        let caps = AudioOutputCaps {
            pcm_layouts: vec![ChannelLayout::Stereo],
            passthrough: all_codecs()
                .filter(|c| route.refusal(*c, 0, preference).is_none())
                .collect(),
            ..player_caps(&AudioOutputCaps::default())
        };
        let tracks = tracks
            .iter()
            .map(|(track, rate)| {
                crate::playback_plan::bitstream_choice(
                    route,
                    preference,
                    pcm_channels,
                    track,
                    *rate,
                )
            })
            .collect();
        Self {
            caps,
            tracks,
            opening,
        }
    }

    pub fn refusal(&self, track: usize) -> Option<&str> {
        match self.tracks.get(track) {
            Some(Ok(())) => None,
            Some(Err(why)) => Some(why),
            None => Some("there is no such audio track"),
        }
    }
}
