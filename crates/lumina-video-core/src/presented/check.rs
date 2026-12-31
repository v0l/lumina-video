use std::time::{Duration, Instant};

use serde_json::{json, Value};

use crate::media_info::redact_credentials;
use crate::player_api::{PlayerEvent, Track};
use crate::player_builder::{BuiltPlayer, PlayerBuilder, PresentedLayer, PresentedSession};
use crate::probe::{next_audio_track, AudioSwitch, ProbeOptions, Report, SubtitleChoice};

const POLL: Duration = Duration::from_millis(5);

#[derive(Default)]
struct Seen {
    tracks: Vec<Track>,
    buffering_changes: u32,
    rebuffers: u32,
    rebuffered: Duration,
    waiting_since: Option<Instant>,
    failure: Option<String>,
    ended: bool,
    position: Option<Duration>,
    cues: Option<crate::cue_watch::CueWatch>,
}

impl Seen {
    fn take(&mut self, session: &mut PresentedSession) {
        for event in session.poll() {
            match event {
                PlayerEvent::Position(s) => {
                    self.position = Some(Duration::from_secs_f64(s.max(0.0)));
                }
                PlayerEvent::Tracks(t) => self.tracks = t,
                PlayerEvent::Buffering(percent) => {
                    let waiting = percent < 100;
                    if waiting != self.waiting_since.is_some() {
                        self.buffering_changes += 1;
                        match self.waiting_since.take() {
                            Some(since) => self.rebuffered += since.elapsed(),
                            None => {
                                self.rebuffers += 1;
                                self.waiting_since = Some(Instant::now());
                            }
                        }
                    }
                }
                PlayerEvent::Failed(why) => self.failure = Some(why),
                PlayerEvent::Ended { .. } | PlayerEvent::Exited => self.ended = true,
                _ => {}
            }
        }
    }

    fn watch_cues(&mut self, session: &PresentedSession) {
        let (Some(cues), Some(position)) = (self.cues.as_mut(), self.position) else {
            return;
        };
        let picture = session
            .reading()
            .feed
            .and_then(|f| f.displayed_pts_us)
            .map(|us| Duration::from_micros(us.max(0) as u64));
        cues.observe(position, picture, |_| Vec::new());
    }

    fn rebuffer_time(&self) -> Duration {
        self.rebuffered + self.waiting_since.map_or(Duration::ZERO, |s| s.elapsed())
    }

    fn play(&mut self, session: &mut PresentedSession, length: Duration) -> Value {
        let began = Instant::now();
        let changes = self.buffering_changes;
        let rebuffers = self.rebuffers;
        let rebuffered = self.rebuffer_time();
        let from = session.reading();
        while began.elapsed() < length && !self.ended && self.failure.is_none() {
            self.take(session);
            self.watch_cues(session);
            std::thread::sleep(POLL);
        }
        let to = session.reading();
        let position = |r: &crate::player_api::PipelineReading| {
            r.feed.as_ref().map_or(0.0, |f| f.position_secs)
        };
        let shown = to.presented.as_ref();
        json!({
            "seconds": began.elapsed().as_secs_f64(),
            "track": self.tracks.iter().find(|t| t.selected).map(|t| t.id),
            "route": session.player().audio_route().map(|r| format!("{r:?}")),
            "plan": shown.and_then(|p| p.audio_plan.playing.clone()),
            "not_used": shown.map(|p| p.audio_plan.tried.clone()).unwrap_or_default(),
            "position_from_s": position(&from),
            "position_to_s": position(&to),
            "video_frames_sent": to.feed.as_ref().map(|f| f.sent),
            "underruns": to.audio_health.as_ref().and_then(|h| h.underruns),
            "buffering_changes": self.buffering_changes - changes,
            "rebuffers": self.rebuffers - rebuffers,
            "rebuffer_seconds": self.rebuffer_time().saturating_sub(rebuffered).as_secs_f64(),
        })
    }
}

pub fn check_presented(
    source: &str,
    probe: &ProbeOptions,
    seconds: f64,
    switch: Option<&AudioSwitch>,
    layer: PresentedLayer,
) -> Result<Report, String> {
    let cues = match &probe.subtitles {
        Some(SubtitleChoice::Embedded(_)) => {
            return Err("the platform layer has no embedded subtitles, give a subtitle file".into())
        }
        choice => choice
            .as_ref()
            .map(crate::cue_watch::CueWatch::open)
            .transpose()?,
    };
    let mut builder = PlayerBuilder::new(crate::probe::url_of(source))
        .audio_preference(probe.preference)
        .start_at(probe.start_secs as u32)
        .with_presented_layer(layer);
    if let Some(channels) = probe.sink_max_channels {
        builder = builder.sink_max_channels(channels);
    }
    if let Some(file) = &probe.audio_history {
        builder = builder.audio_history(file);
    }
    let BuiltPlayer::Presented(mut session) = builder.negotiate().open()? else {
        return Err("the plan does not show this source on the platform layer".into());
    };
    let mut seen = Seen {
        cues,
        ..Seen::default()
    };
    seen.take(&mut session);
    let total = Duration::from_secs_f64(seconds);
    let mut switched = Value::Null;
    let (before, after) = match switch {
        None => (seen.play(&mut session, total), Value::Null),
        Some(s) => {
            let before = seen.play(&mut session, Duration::from_secs_f64(s.after_secs));
            let playing = seen.tracks.iter().position(|t| t.selected);
            let ids: Vec<i64> = seen.tracks.iter().map(|t| t.id).collect();
            let to = s
                .track
                .or_else(|| next_audio_track(&ids, playing))
                .filter(|to| ids.contains(to))
                .ok_or_else(|| format!("no audio track to switch to, the source has {ids:?}"))?;
            session.set_audio(to);
            switched = json!({ "asked_for_track": to, "after_s": s.after_secs });
            let rest = total.saturating_sub(Duration::from_secs_f64(s.after_secs));
            (before, seen.play(&mut session, rest))
        }
    };
    let log = session.player().log().to_vec();
    session.stop();
    Ok(Report {
        json: json!({
            "source": redact_credentials(source),
            "player": "platform layer",
            "audio_tracks": seen.tracks.iter().map(|t| json!({
                "id": t.id,
                "codec": t.codec,
                "language": t.lang,
                "channels": t.channels,
            })).collect::<Vec<_>>(),
            "played": before,
            "audio_switch": switched,
            "played_after_switch": after,
            "subtitles": seen.cues.as_ref().map(|c| c.json()),
            "ended": seen.ended,
            "failure": seen.failure.map(|f| redact_credentials(&f)),
            "log": log.iter().map(|l| redact_credentials(l)).collect::<Vec<_>>(),
        }),
    })
}
