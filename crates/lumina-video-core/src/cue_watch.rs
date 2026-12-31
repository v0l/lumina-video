use std::time::Duration;

use serde_json::{json, Value};

use crate::media_info::{redact_credentials, EmbeddedCue};
use crate::report::SubtitleChoice;
use crate::subtitles::SubtitleTrack;

struct Appeared {
    text: String,
    cue: Duration,
    position: Duration,
    picture: Option<Duration>,
}

impl Appeared {
    fn offset_ms(&self) -> Option<f64> {
        self.picture
            .map(|p| (p.as_secs_f64() - self.cue.as_secs_f64()) * 1000.0)
    }
}

pub struct CueWatch {
    choice: SubtitleChoice,
    external: Option<SubtitleTrack>,
    before: Option<Duration>,
    appeared: Vec<Appeared>,
}

impl CueWatch {
    pub fn open(choice: &SubtitleChoice) -> Result<CueWatch, String> {
        let external = match choice {
            SubtitleChoice::Embedded(_) => None,
            SubtitleChoice::External(source) => Some(load(source)?),
        };
        Ok(CueWatch {
            choice: choice.clone(),
            external,
            before: None,
            appeared: Vec::new(),
        })
    }

    pub fn embedded_track(&self) -> Option<u32> {
        match self.choice {
            SubtitleChoice::Embedded(index) => Some(index),
            SubtitleChoice::External(_) => None,
        }
    }

    pub fn jumped(&mut self) {
        self.before = None;
    }

    pub fn observe(
        &mut self,
        position: Duration,
        picture: Option<Duration>,
        embedded: impl FnOnce(Duration) -> Vec<EmbeddedCue>,
    ) {
        let before = self.before.replace(position);
        let Some(before) = before.filter(|b| *b < position) else {
            return;
        };
        let showing: Vec<(Duration, String)> = match &self.external {
            Some(track) => track
                .get_cue_at(position)
                .map(|c| (c.start, c.text.clone()))
                .into_iter()
                .collect(),
            None => embedded(position)
                .into_iter()
                .map(|c| (c.start, c.text))
                .collect(),
        };
        for (cue, text) in showing {
            if before < cue {
                self.appeared.push(Appeared {
                    text,
                    cue,
                    position,
                    picture,
                });
            }
        }
    }

    pub fn json(&self) -> Value {
        let mut offsets: Vec<f64> = self.appeared.iter().filter_map(|a| a.offset_ms()).collect();
        offsets.sort_by(f64::total_cmp);
        json!({
            "source": match &self.choice {
                SubtitleChoice::Embedded(index) => format!("embedded track {index}"),
                SubtitleChoice::External(from) => redact_credentials(from),
            },
            "cues_in_file": self.external.as_ref().map(SubtitleTrack::len),
            "cues_shown": self.appeared.len(),
            "picture_minus_cue_ms": {
                "median": offsets.get(offsets.len() / 2),
                "min": offsets.first(),
                "max": offsets.last(),
            },
            "cues": self.appeared.iter().map(|a| json!({
                "text": a.text,
                "cue_s": a.cue.as_secs_f64(),
                "position_s": a.position.as_secs_f64(),
                "picture_s": a.picture.map(|p| p.as_secs_f64()),
                "picture_minus_cue_ms": a.offset_ms(),
            })).collect::<Vec<_>>(),
        })
    }
}

fn load(source: &str) -> Result<SubtitleTrack, String> {
    let text = if source.starts_with("http://") || source.starts_with("https://") {
        crate::network::fetch_text(source)
    } else {
        std::fs::read_to_string(source.trim_start_matches("file://")).map_err(|e| e.to_string())
    }
    .map_err(|e| format!("subtitles {}: {e}", redact_credentials(source)))?;
    let track = if text.trim_start_matches('\u{feff}').starts_with("WEBVTT") {
        SubtitleTrack::from_vtt(&text)
    } else {
        SubtitleTrack::from_srt(&text)
    };
    track.map_err(|e| format!("subtitles {}: {e}", redact_credentials(source)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cue(start_ms: u64) -> Vec<EmbeddedCue> {
        vec![EmbeddedCue {
            start: Duration::from_millis(start_ms),
            end: Duration::from_millis(start_ms + 500),
            text: "hello".into(),
            stream: None,
        }]
    }

    #[test]
    fn a_cue_is_measured_once_against_the_picture_when_it_comes_up() {
        let ms = Duration::from_millis;
        let mut w = CueWatch::open(&SubtitleChoice::Embedded(0)).unwrap();
        w.observe(ms(980), Some(ms(20)), |_| Vec::new());
        w.observe(ms(1020), Some(ms(60)), |_| cue(1000));
        w.observe(ms(1060), Some(ms(100)), |_| cue(1000));
        let j = w.json();
        assert_eq!(j["cues_shown"], 1, "{j:#}");
        assert_eq!(j["picture_minus_cue_ms"]["median"], -940.0, "{j:#}");
    }

    #[test]
    fn a_cue_joined_in_the_middle_after_a_jump_is_not_a_measurement() {
        let ms = Duration::from_millis;
        let mut w = CueWatch::open(&SubtitleChoice::Embedded(0)).unwrap();
        w.observe(ms(980), None, |_| Vec::new());
        w.jumped();
        w.observe(ms(9200), None, |_| cue(9000));
        w.observe(ms(9240), None, |_| cue(9000));
        assert_eq!(w.json()["cues_shown"], 0);
    }
}
