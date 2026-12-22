use std::time::{Duration, Instant};

const SECOND: Duration = Duration::from_secs(1);
const REPORT_EVERY: usize = 5;

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SecondOffset {
    pub frames: u32,
    pub mean_ms: f64,
    pub min_ms: f64,
    pub max_ms: f64,
}

pub fn offset_ms(video_pts: Duration, audio_position: Duration) -> f64 {
    (video_pts.as_secs_f64() - audio_position.as_secs_f64()) * 1000.0
}

pub struct PlaybackContext {
    pub shown_fps: f32,
    pub source_fps: Option<f32>,
    pub underruns: u64,
    pub sink: Option<String>,
    pub sink_latency_ms: f64,
    pub user_delay_ms: i32,
    pub decoder: Option<String>,
}

impl PlaybackContext {
    pub fn text(&self) -> String {
        format!(
            "shown {:.1} fps of {} fps, underruns {}, sink {} (latency {:.0} ms, user delay {} ms), decoder {}",
            self.shown_fps,
            self.source_fps.map_or("-".into(), |f| format!("{f:.1}")),
            self.underruns,
            self.sink.as_deref().unwrap_or("none"),
            self.sink_latency_ms,
            self.user_delay_ms,
            self.decoder.as_deref().unwrap_or("-"),
        )
    }
}

pub struct AvOffsetTrace {
    started: Option<Instant>,
    frames: u32,
    sum: f64,
    min: f64,
    max: f64,
    seconds: Vec<SecondOffset>,
}

impl Default for AvOffsetTrace {
    fn default() -> Self {
        AvOffsetTrace {
            started: None,
            frames: 0,
            sum: 0.0,
            min: f64::MAX,
            max: f64::MIN,
            seconds: Vec::new(),
        }
    }
}

impl AvOffsetTrace {
    pub fn note(&mut self, offset_ms: f64, now: Instant) -> Option<String> {
        let started = *self.started.get_or_insert(now);
        let mut line = None;
        if now.saturating_duration_since(started) >= SECOND {
            if self.frames > 0 {
                self.seconds.push(SecondOffset {
                    frames: self.frames,
                    mean_ms: self.sum / self.frames as f64,
                    min_ms: self.min,
                    max_ms: self.max,
                });
            }
            *self = AvOffsetTrace {
                started: Some(now),
                seconds: std::mem::take(&mut self.seconds),
                ..AvOffsetTrace::default()
            };
            if self.seconds.len() >= REPORT_EVERY {
                line = Some(report(&self.seconds));
                self.seconds.clear();
            }
        }
        self.frames += 1;
        self.sum += offset_ms;
        self.min = self.min.min(offset_ms);
        self.max = self.max.max(offset_ms);
        line
    }
}

pub fn report(seconds: &[SecondOffset]) -> String {
    let means: Vec<String> = seconds
        .iter()
        .map(|s| format!("{:.0}", s.mean_ms))
        .collect();
    let min = seconds.iter().map(|s| s.min_ms).fold(f64::MAX, f64::min);
    let max = seconds.iter().map(|s| s.max_ms).fold(f64::MIN, f64::max);
    let frames: u32 = seconds.iter().map(|s| s.frames).sum();
    format!(
        "av-offset: audio minus video presentation per second ms [{}], min {min:.0} max {max:.0}, {frames} frames (positive: sound late)",
        means.join(" ")
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_frame_shown_before_its_sound_is_a_positive_offset() {
        assert!(
            (offset_ms(Duration::from_millis(5_100), Duration::from_millis(5_000)) - 100.0).abs()
                < 1e-6
        );
        assert!(
            (offset_ms(Duration::from_millis(4_000), Duration::from_millis(5_000)) + 1000.0).abs()
                < 1e-6
        );
    }

    #[test]
    fn the_context_names_fps_underruns_sink_latency_and_decoder() {
        let text = PlaybackContext {
            shown_fps: 24.96,
            source_fps: Some(25.0),
            underruns: 2,
            sink: Some("Scarlett".into()),
            sink_latency_ms: 13.0,
            user_delay_ms: 0,
            decoder: Some("Software".into()),
        }
        .text();
        for part in [
            "shown 25.0 fps of 25.0 fps",
            "underruns 2",
            "sink Scarlett (latency 13 ms",
            "decoder Software",
        ] {
            assert!(text.contains(part), "{text}");
        }
    }

    #[test]
    fn one_line_every_five_seconds_with_a_mean_per_second() {
        let mut t = AvOffsetTrace::default();
        let t0 = Instant::now();
        let mut lines = Vec::new();
        for i in 0..(25 * 11) {
            let at = t0 + Duration::from_millis(i * 40);
            let second = i / 25;
            if let Some(l) = t.note(second as f64 * 10.0 + 5.0, at) {
                lines.push(l);
            }
        }
        assert_eq!(lines.len(), 2, "{lines:?}");
        assert!(lines[0].contains("[5 15 25 35 45]"), "{}", lines[0]);
        assert!(lines[0].contains("125 frames"), "{}", lines[0]);
        assert!(lines[1].contains("[55 65 75 85 95]"), "{}", lines[1]);
    }
}
