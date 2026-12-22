use std::sync::Mutex;
use std::time::Instant;

use crate::audio::AudioOutputReport;

use crate::metrics::audio_health::AudioHealth;

pub fn clock_stall(
    samples_played: u64,
    position: std::time::Duration,
    device: Option<&str>,
    sink_error: Option<&str>,
) -> Option<String> {
    if samples_played > 0 || position < CLOCK_GRACE {
        return None;
    }
    Some(match (device, sink_error) {
        (_, Some(e)) => format!("audio output failed to open, video on the wall clock: {e}"),
        (None, None) => "no audio output opened, video on the wall clock".to_string(),
        (Some("null"), None) => {
            "audio output is the null sink, video on the wall clock".to_string()
        }
        (Some(d), None) => format!(
            "{d} accepted no samples in {} ms, video on the wall clock",
            position.as_millis()
        ),
    })
}

const CLOCK_GRACE: std::time::Duration = std::time::Duration::from_secs(2);

pub fn health(
    drift_us: Option<i64>,
    video_fps: Option<f32>,
    source_fps: Option<f32>,
    tap: Option<&crate::metrics::stream_tap::TapReading>,
    clock_stall: Option<String>,
    output: Option<&AudioOutputReport>,
) -> AudioHealth {
    let real = output.is_some_and(|l| l.device != "null");
    let mut h = AudioHealth {
        underruns: output.filter(|_| real).map(|l| l.underruns),
        buffer_ms: output.map(|l| l.queued_ms),
        drift_ms: drift_us.map(|d| (d / 1000) as i32),
        video_fps,
        source_fps,
        clock_stall,
        ..Default::default()
    };
    if let Some(t) = tap {
        h.stream_errors_per_min = Some(t.errors_per_min);
        h.max_audio_gap_ms = Some(t.audio_gap_ms);
        h.source_silence_ms = Some(t.silence_ms);
        h.source_burst_kb_s = t.peak_kb_s;
        h.source_mean_kb_s = t.mean_kb_s;
    }
    h
}

static TRACER: Mutex<Option<Tracer>> = Mutex::new(None);

pub fn trace(h: &AudioHealth) {
    TRACER
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get_or_insert_with(Tracer::new)
        .tick(h);
}

pub struct Tracer {
    last: Instant,
    enabled: bool,
}

impl Tracer {
    pub fn new() -> Tracer {
        Tracer {
            last: Instant::now(),
            enabled: std::env::var("TVBENCH_TRACE_LOOP").is_ok(),
        }
    }

    pub fn tick(&mut self, h: &AudioHealth) {
        if self.enabled && self.last.elapsed().as_secs() >= 5 {
            self.last = Instant::now();
            tracing::info!("{}", h.trace_line());
        }
    }
}

impl Default for Tracer {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn a_sink_that_never_starts_gives_a_reason_after_the_grace() {
        let s = Duration::from_secs;
        assert_eq!(clock_stall(0, s(1), Some("default"), None), None);
        assert_eq!(clock_stall(480, s(5), Some("default"), None), None);
        assert!(clock_stall(0, s(5), Some("default"), None)
            .unwrap()
            .contains("default accepted no samples"));
        assert!(clock_stall(0, s(5), Some("null"), Some("busy"))
            .unwrap()
            .contains("busy"));
        assert!(clock_stall(0, s(5), Some("null"), None)
            .unwrap()
            .contains("null sink"));
        assert!(clock_stall(0, s(5), None, None)
            .unwrap()
            .contains("no audio output"));
        let h = health(
            None,
            None,
            None,
            None,
            clock_stall(0, s(5), Some("default"), None),
            None,
        );
        assert!(h.rows().iter().any(|(l, _)| *l == "Audio clock"));
    }

    #[test]
    fn the_null_output_reports_no_underruns_but_a_real_buffer_level() {
        let report = AudioOutputReport {
            device: "null".into(),
            underruns: 4,
            queued_ms: 50,
        };
        let h = health(Some(12_000), None, None, None, None, Some(&report));
        assert_eq!(h.underruns, None);
        assert_eq!(h.buffer_ms, Some(50));
        assert_eq!(h.drift_ms, Some(12));
    }

    #[test]
    fn a_real_output_reports_its_underruns() {
        let report = AudioOutputReport {
            device: "HDMI".into(),
            underruns: 4,
            queued_ms: 50,
        };
        let h = health(None, None, None, None, None, Some(&report));
        assert_eq!(h.underruns, Some(4));
    }
}
