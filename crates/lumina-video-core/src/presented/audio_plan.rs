use crate::audio_policy::{route_refusals, Candidate, Decoders, Route, SinkCaps, TrackDesc};

use crate::media_names::channel_layout;

pub use crate::player_api::AudioPlanReading;

pub(crate) fn track_label(track: &TrackDesc) -> String {
    format!(
        "{} {}",
        track.codec.display(),
        channel_layout(track.channels)
    )
}

fn candidate_label(c: &Candidate) -> String {
    format!("{} {}", c.codec.display(), channel_layout(c.channels))
}

pub fn audio_route_playing(c: &Candidate) -> String {
    format!(
        "{}, {}, {}",
        candidate_label(c),
        c.route.display(),
        c.tier.display()
    )
}

pub fn refused_rows(
    tracks: &[TrackDesc],
    sink: &SinkCaps,
    decoders: &Decoders,
    plan: &[Candidate],
) -> Vec<String> {
    let mut rows = Vec::new();
    for t in tracks
        .iter()
        .filter(|t| !plan.iter().any(|c| c.track == t.index))
    {
        for (route, reason) in route_refusals(t, sink, decoders) {
            let what = match route {
                Route::Passthrough => "passthrough",
                _ => "decode",
            };
            rows.push(format!("{} {what}: {reason}", track_label(t)));
        }
    }
    rows
}

pub struct Outcome<T> {
    pub opened: Option<(Candidate, T)>,
    pub tried: Vec<String>,
}

pub fn try_in_order<T>(
    plan: &[Candidate],
    mut open: impl FnMut(&Candidate) -> Result<T, String>,
) -> Outcome<T> {
    let mut tried = Vec::new();
    for c in plan {
        match open(c) {
            Ok(opened) => {
                return Outcome {
                    opened: Some((c.clone(), opened)),
                    tried,
                };
            }
            Err(e) => tried.push(format!("{} {}: {e}", candidate_label(c), c.route.display())),
        }
    }
    Outcome {
        opened: None,
        tried,
    }
}

pub fn failure_text(tried: &[String]) -> String {
    format!("No audio track can be played here. {}", tried.join(". "))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audio_policy::{plan_audio, AudioCodec, OutputPreference, Tier};

    fn track(index: u32, codec: AudioCodec, channels: u32, default: bool) -> TrackDesc {
        TrackDesc {
            index,
            codec,
            channels,
            language: Some("eng".into()),
            default,
            object_audio: false,
            description: false,
        }
    }

    fn plan_for(tracks: &[TrackDesc], sink: &SinkCaps) -> Vec<Candidate> {
        let native = |t: &TrackDesc| t.codec != AudioCodec::TrueHd;
        let none = |_: &TrackDesc| false;
        let d = Decoders {
            native: &native,
            other: &none,
        };
        plan_audio(tracks, sink, &d, OutputPreference::Auto, Some("eng"))
    }

    #[test]
    fn a_failed_open_moves_to_the_next_candidate_and_is_remembered() {
        let tracks = vec![
            track(0, AudioCodec::Eac3, 6, true),
            track(1, AudioCodec::Ac3, 6, false),
        ];
        let plan = plan_for(&tracks, &SinkCaps::pcm(6));
        assert_eq!(plan.len(), 2);
        let out = try_in_order(&plan, |c| {
            if c.track == 0 {
                Err("Failed to build cpal stream".to_string())
            } else {
                Ok(c.track)
            }
        });
        let (picked, value) = out.opened.unwrap();
        assert_eq!((picked.track, value), (1, 1));
        assert_eq!(
            out.tried,
            vec!["Dolby Digital Plus 5.1 decode: Failed to build cpal stream".to_string()]
        );
    }

    #[test]
    fn an_exhausted_list_fails_with_every_reason() {
        let tracks = vec![track(0, AudioCodec::Aac, 2, true)];
        let plan = plan_for(&tracks, &SinkCaps::pcm(2));
        let out: Outcome<()> = try_in_order(&plan, |_| Err("no audio output".to_string()));
        assert!(out.opened.is_none());
        assert_eq!(
            failure_text(&out.tried),
            "No audio track can be played here. AAC stereo decode: no audio output"
        );
    }

    #[test]
    fn truehd_on_a_pcm_tv_is_listed_as_refused_and_the_core_plays() {
        let tracks = vec![
            track(0, AudioCodec::TrueHd, 8, true),
            track(1, AudioCodec::Eac3, 6, false),
        ];
        let sink = SinkCaps::pcm(2);
        let plan = plan_for(&tracks, &sink);
        let native = |t: &TrackDesc| t.codec != AudioCodec::TrueHd;
        let none = |_: &TrackDesc| false;
        let d = Decoders {
            native: &native,
            other: &none,
        };
        let rows = refused_rows(&tracks, &sink, &d, &plan);
        assert_eq!(
            rows,
            vec![
                "TrueHD 7.1 passthrough: the output does not accept TrueHD as a bitstream"
                    .to_string(),
                "TrueHD 7.1 decode: no decoder for TrueHD in this build".to_string(),
            ]
        );
        assert_eq!(plan[0].track, 1);
        assert_eq!(plan[0].tier, Tier::Downmix);
        assert_eq!(
            audio_route_playing(&plan[0]),
            "Dolby Digital Plus 5.1, decode and downmix, downmixed PCM"
        );
    }
}
