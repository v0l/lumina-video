use std::sync::Arc;

use crate::audio_passthrough::{AudioOutputCaps, PassthroughRoute};
use crate::audio_policy::{
    language_to_open, plan_audio, wanted_language, AudioCodec, Decoders, OutputPreference, Route,
    SinkCaps, TrackDesc,
};
use crate::media_backend::AudioDecoderProvider;
use crate::playback_plan::{bitstream_table, plan_audio_track, AudioSource, AudioStage, SinkRange};
use crate::player_api::AudioOut;

pub const NOTHING_PLAYS: &str = "no track can be passed through or decoded";

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TrackFacts {
    pub codec: String,
    pub profile: Option<String>,
    pub channels: u32,
    pub sample_rate: Option<u32>,
    pub language: Option<String>,
    pub default: bool,
    pub object_audio: bool,
}

impl TrackFacts {
    fn desc(&self, index: usize) -> TrackDesc {
        TrackDesc {
            index: index as u32,
            codec: AudioCodec::classify(&self.codec),
            channels: self.channels,
            language: self.language.clone(),
            default: self.default,
            object_audio: self.object_audio,
            description: crate::audio_desc::is_audio_description(
                self.language.as_deref(),
                None,
                None,
            ),
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct AudioOutlook {
    pub track: usize,
    pub route: Route,
    pub out: AudioOut,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Receiver {
    pub name: String,
    pub formats: Vec<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct LayerSink {
    pub pcm_channels: u32,
    pub route: PassthroughRoute,
    pub receiver: Result<Receiver, String>,
}

impl LayerSink {
    pub fn caps(&self, preference: OutputPreference) -> SinkCaps {
        let mut caps = SinkCaps::pcm(self.pcm_channels);
        caps.accept_route_with(&self.route, preference);
        caps
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct FrameSink {
    pub sink: SinkRange,
    pub sink_unread: Option<String>,
    pub routes: Vec<PassthroughRoute>,
    pub player: AudioOutputCaps,
}

impl FrameSink {
    fn stage<'a>(
        &'a self,
        decoders: &'a [AudioCodec],
        preference: OutputPreference,
        history: &'a crate::audio_buffer::BufferHistory,
    ) -> AudioStage<'a> {
        AudioStage {
            decoders,
            sink: &self.sink,
            sink_unread: self.sink_unread.as_deref(),
            player: Some(&self.player),
            routes: &self.routes,
            preference,
            preferred_language: None,
            history,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
enum Path {
    Layer(LayerSink),
    Frames(FrameSink),
}

#[derive(Clone)]
pub struct AudioAbility {
    path: Path,
    decoders: Arc<dyn AudioDecoderProvider>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BitstreamVerdict {
    pub codec: AudioCodec,
    pub refusal: Option<String>,
}

impl AudioAbility {
    pub fn of_layer(sink: LayerSink, decoders: Arc<dyn AudioDecoderProvider>) -> AudioAbility {
        AudioAbility {
            path: Path::Layer(sink),
            decoders,
        }
    }

    pub fn of_frames(sink: FrameSink, decoders: Arc<dyn AudioDecoderProvider>) -> AudioAbility {
        AudioAbility {
            path: Path::Frames(sink),
            decoders,
        }
    }

    pub fn receiver(&self) -> Option<&Result<Receiver, String>> {
        match &self.path {
            Path::Layer(l) => Some(&l.receiver),
            Path::Frames(_) => None,
        }
    }

    pub fn pcm_channels(&self) -> u32 {
        match &self.path {
            Path::Layer(l) => l.pcm_channels,
            Path::Frames(f) => {
                let player = f.player.max_pcm_channels();
                match f.sink_unread {
                    Some(_) => player,
                    None => player.min(f.sink.caps.max_channels),
                }
            }
        }
    }

    pub fn bitstreams(&self, preference: OutputPreference) -> Vec<BitstreamVerdict> {
        match &self.path {
            Path::Layer(l) => {
                let caps = l.caps(preference);
                AudioCodec::BITSTREAMS
                    .iter()
                    .map(|codec| BitstreamVerdict {
                        codec: *codec,
                        refusal: (!caps.accepts_bitstream(*codec)).then(|| {
                            codec
                                .bitstream()
                                .and_then(|b| l.route.core_verdict(b))
                                .and_then(|v| v.support.reason())
                                .unwrap_or("the route has no verdict for this format")
                                .to_string()
                        }),
                    })
                    .collect()
            }
            Path::Frames(f) => bitstream_table(&f.stage(&[], preference, &Default::default())),
        }
    }

    pub fn outlook(
        &self,
        tracks: &[TrackFacts],
        preference: OutputPreference,
    ) -> Result<AudioOutlook, String> {
        let descs: Vec<TrackDesc> = tracks.iter().enumerate().map(|(i, t)| t.desc(i)).collect();
        let decodes = |t: &TrackDesc| {
            tracks
                .get(t.index as usize)
                .is_some_and(|f| self.decoders.supports_codec(&f.codec).is_ok())
        };
        let (choice, channels) = match &self.path {
            Path::Layer(l) => {
                let sink = l.caps(preference);
                let none = |_: &TrackDesc| false;
                let decoders = Decoders {
                    native: &decodes,
                    other: &none,
                };
                let wanted = wanted_language();
                let language = language_to_open(&descs, wanted.as_deref());
                let choice = plan_audio(&descs, &sink, &decoders, preference, language)
                    .into_iter()
                    .next()
                    .ok_or(NOTHING_PLAYS)?;
                let channels = sink.output_channels(choice.channels);
                (choice, channels)
            }
            Path::Frames(f) => {
                let decoders: Vec<AudioCodec> = descs
                    .iter()
                    .filter(|t| decodes(t))
                    .map(|t| t.codec)
                    .collect();
                let source = AudioSource {
                    sample_rate: tracks
                        .iter()
                        .find(|t| t.default)
                        .or(tracks.first())
                        .and_then(|t| t.sample_rate)
                        .unwrap_or_default(),
                    tracks: descs.clone(),
                };
                let plan = plan_audio_track(
                    &source,
                    &f.stage(&decoders, preference, &Default::default()),
                )
                .map_err(|r| r.reason)?;
                (plan.choice, plan.channels)
            }
        };
        let passthrough = choice.route == Route::Passthrough;
        Ok(AudioOutlook {
            track: choice.track as usize,
            route: choice.route,
            out: AudioOut {
                passthrough,
                codec: choice.codec.display().to_string(),
                channels: if passthrough {
                    choice.channels
                } else {
                    channels
                },
                atmos: descs
                    .iter()
                    .any(|t| t.index == choice.track && t.object_audio),
            },
        })
    }
}
