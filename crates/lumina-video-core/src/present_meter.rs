#[derive(Clone, Copy, Debug, PartialEq)]
pub struct WaitStats {
    pub median_ms: f32,
    pub p95_ms: f32,
    pub p99_ms: f32,
    pub samples: usize,
}

pub fn wait_stats(waits: &[f32]) -> WaitStats {
    if waits.is_empty() {
        return WaitStats {
            median_ms: 0.0,
            p95_ms: 0.0,
            p99_ms: 0.0,
            samples: 0,
        };
    }
    let mut v = waits.to_vec();
    v.sort_by(|a, b| a.total_cmp(b));
    let at = |q: f32| v[(((v.len() - 1) as f32) * q).round() as usize];
    WaitStats {
        median_ms: at(0.5),
        p95_ms: at(0.95),
        p99_ms: at(0.99),
        samples: v.len(),
    }
}

pub const SHOWN_WINDOW_SECS: f64 = 10.0;

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct ShownReading {
    pub shown_fps: f32,
    pub interval_p50_ms: f32,
    pub interval_p95_ms: f32,
    pub interval_max_ms: f32,
    pub shown: u64,
    pub decoded: u64,
    pub unseen: u64,
    pub held: u64,
    pub source_fps: Option<f32>,
    pub refresh_hz: Option<f32>,
    pub expected_held: u64,
    pub unexpected_held: u64,
    pub startup_hold_ms: Option<f32>,
    pub clock_wait_ms: Option<f32>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct FieldReading {
    pub fields_shown: u64,
    pub fields_missed: u64,
    pub interval_p50_ms: f32,
    pub interval_p95_ms: f32,
    pub interval_max_ms: f32,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct HeldFrame {
    pub pts_s: f64,
    pub shown_at_s: f64,
    pub interval_ms: f32,
    pub late_ms: f64,
}

pub fn expected_held(source_fps: f32, refresh_hz: f32, frames: u64) -> u64 {
    if source_fps <= 1.0 || refresh_hz <= 1.0 {
        return 0;
    }
    let period = 1.0 / source_fps as f64;
    let vsync = 1.0 / refresh_hz as f64;
    let mut previous: Option<f64> = None;
    let mut held = 0;
    for i in 0..frames {
        let due = i as f64 * period;
        let shown = (due / vsync - 1e-6).ceil() * vsync;
        if let Some(prev) = previous {
            if shown - prev > 1.5 * period {
                held += 1;
            }
        }
        previous = Some(shown);
    }
    held
}

#[derive(Clone, Default)]
pub struct VideoPresentMeter {
    last_serial: Option<u64>,
    last_at: Option<f64>,
    intervals: std::collections::VecDeque<(f64, f32)>,
    pub shown: u64,
    pub unseen: u64,
    pub held: u64,
    pub held_frames: Vec<HeldFrame>,
    source_fps: Option<f32>,
    refresh_hz: Option<f32>,
    fields_shown: u64,
    fields_missed: u64,
    second_field_of: Option<u64>,
    last_field_at: Option<f64>,
    field_intervals: std::collections::VecDeque<(f64, f32)>,
    clock_held: bool,
    still_at: Option<f64>,
    last_field_was_still: bool,
    startup_hold_ms: Option<f32>,
    clock_wait_ms: Option<f32>,
}

impl VideoPresentMeter {
    pub fn set_source_fps(&mut self, fps: Option<f32>) {
        self.source_fps = fps.filter(|f| *f > 1.0);
    }

    pub fn set_refresh_hz(&mut self, hz: f32) {
        self.refresh_hz = Some(hz).filter(|h| *h > 1.0);
    }

    pub fn reset(&mut self) {
        let (source_fps, refresh_hz) = (self.source_fps, self.refresh_hz);
        *self = VideoPresentMeter {
            source_fps,
            refresh_hz,
            ..Default::default()
        };
    }

    pub fn clock_held(&mut self, held: bool, now: f64) {
        if let Some(at) = self.still_at.filter(|_| self.clock_held && !held) {
            self.clock_wait_ms = Some(((now - at) * 1000.0) as f32);
        }
        self.clock_held = held;
    }

    pub fn drawn(&mut self, serial: u64, now: f64) {
        self.drawn_frame(serial, now, None);
    }

    pub fn drawn_field(&mut self, serial: u64, second: bool, now: f64, due: Option<(f64, f64)>) {
        if second {
            if self.last_serial != Some(serial) || self.second_field_of == Some(serial) {
                return;
            }
            self.second_field_of = Some(serial);
        } else {
            if self.last_serial == Some(serial) {
                return;
            }
            if self.last_serial.is_some() && self.second_field_of != self.last_serial {
                self.fields_missed += 1;
            }
            self.drawn_frame(serial, now, due);
        }
        self.fields_shown += 1;
        if let Some(t) = self.last_field_at.filter(|_| !self.last_field_was_still) {
            self.field_intervals
                .push_back((now, ((now - t) * 1000.0) as f32));
        }
        while self
            .field_intervals
            .front()
            .is_some_and(|(t, _)| now - t > SHOWN_WINDOW_SECS)
        {
            self.field_intervals.pop_front();
        }
        self.last_field_at = Some(now);
        self.last_field_was_still = self.clock_held;
    }

    pub fn drawn_frame(&mut self, serial: u64, now: f64, due: Option<(f64, f64)>) {
        if self.last_serial == Some(serial) {
            return;
        }
        if let Some(prev) = self.last_serial {
            self.unseen += serial.saturating_sub(prev).saturating_sub(1);
        }
        if let Some(at) = self.still_at.take() {
            self.startup_hold_ms = Some(((now - at) * 1000.0) as f32);
        } else if let Some(t) = self.last_at {
            let ms = ((now - t) * 1000.0) as f32;
            if self.source_fps.is_some_and(|src| ms > 1500.0 / src) {
                self.held += 1;
                if let Some((pts_s, clock_s)) = due {
                    self.held_frames.push(HeldFrame {
                        pts_s,
                        shown_at_s: now,
                        interval_ms: ms,
                        late_ms: (clock_s - pts_s) * 1000.0,
                    });
                }
            }
            self.intervals.push_back((now, ms));
        }
        while self
            .intervals
            .front()
            .is_some_and(|(t, _)| now - t > SHOWN_WINDOW_SECS)
        {
            self.intervals.pop_front();
        }
        self.shown += 1;
        self.last_serial = Some(serial);
        self.last_at = Some(now);
        self.still_at = self.clock_held.then_some(now);
    }

    pub fn field_reading(&self) -> Option<FieldReading> {
        if self.fields_shown == 0 {
            return None;
        }
        let ms: Vec<f32> = self.field_intervals.iter().map(|(_, v)| *v).collect();
        let stats = (!ms.is_empty()).then(|| wait_stats(&ms));
        Some(FieldReading {
            fields_shown: self.fields_shown,
            fields_missed: self.fields_missed,
            interval_p50_ms: stats.map(|s| s.median_ms).unwrap_or(0.0),
            interval_p95_ms: stats.map(|s| s.p95_ms).unwrap_or(0.0),
            interval_max_ms: ms.iter().copied().fold(0.0, f32::max),
        })
    }

    pub fn reading(&self, decoded: u64) -> Option<ShownReading> {
        if self.shown == 0 {
            return None;
        }
        let ms: Vec<f32> = self.intervals.iter().map(|(_, v)| *v).collect();
        let stats = (!ms.is_empty()).then(|| wait_stats(&ms));
        let expected = match (self.source_fps, self.refresh_hz) {
            (Some(src), Some(hz)) => expected_held(src, hz, self.shown),
            _ => 0,
        };
        let span: f64 = ms.iter().map(|v| *v as f64).sum::<f64>() / 1000.0;
        Some(ShownReading {
            shown_fps: if span > 0.0 {
                ms.len() as f32 / span as f32
            } else {
                0.0
            },
            interval_p50_ms: stats.map(|s| s.median_ms).unwrap_or(0.0),
            interval_p95_ms: stats.map(|s| s.p95_ms).unwrap_or(0.0),
            interval_max_ms: ms.iter().copied().fold(0.0, f32::max),
            shown: self.shown,
            decoded,
            unseen: self.unseen,
            held: self.held,
            source_fps: self.source_fps,
            refresh_hz: self.refresh_hz,
            expected_held: expected.min(self.held),
            unexpected_held: self.held.saturating_sub(expected),
            startup_hold_ms: self.startup_hold_ms,
            clock_wait_ms: self.clock_wait_ms,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_present_meter_counts_unseen_and_held_frames_exactly() {
        let mut m = VideoPresentMeter::default();
        m.set_source_fps(Some(25.0));
        m.set_refresh_hz(120.0);
        let mut t = 0.0;
        let steps = [
            (1u64, 0.040),
            (2, 0.040),
            (3, 0.040),
            (5, 0.040),
            (6, 0.080),
            (7, 0.040),
        ];
        for (serial, dt) in steps {
            t += dt;
            m.drawn(serial, t);
            m.drawn(serial, t + 0.008);
        }
        let r = m.reading(7).unwrap();
        assert_eq!(r.shown, 6);
        assert_eq!(r.unseen, 1);
        assert_eq!(r.held, 1);
        assert_eq!(r.decoded, 7);
        assert!((r.interval_max_ms - 80.0).abs() < 0.5, "{r:?}");
        assert!((r.interval_p50_ms - 40.0).abs() < 0.5, "{r:?}");
        assert_eq!(r.source_fps, Some(25.0));
        assert_eq!(r.refresh_hz, Some(120.0));
    }

    #[test]
    fn the_still_shown_while_the_clock_waits_for_audio_is_not_part_of_the_cadence() {
        let mut m = VideoPresentMeter::default();
        m.set_source_fps(Some(25.0));
        m.clock_held(true, 0.0);
        m.drawn_field(1, false, 0.0, None);
        m.drawn_field(1, true, 0.02, None);
        m.clock_held(false, 0.2);
        for i in 0..10u64 {
            let at = 0.27 + i as f64 * 0.04;
            m.drawn_field(i + 2, false, at, None);
            m.drawn_field(i + 2, true, at + 0.02, None);
        }
        let r = m.reading(11).unwrap();
        assert_eq!((r.shown, r.held), (11, 0), "{r:?}");
        assert!((r.shown_fps - 25.0).abs() < 0.01, "{r:?}");
        assert!((r.interval_max_ms - 40.0).abs() < 0.01, "{r:?}");
        assert!((r.startup_hold_ms.unwrap() - 270.0).abs() < 0.01, "{r:?}");
        assert!((r.clock_wait_ms.unwrap() - 200.0).abs() < 0.01, "{r:?}");
        let f = m.field_reading().unwrap();
        assert!(f.interval_max_ms < 20.1, "{f:?}");
    }

    #[test]
    fn a_perfectly_timed_23_976_stream_on_a_60_hz_sink_has_no_unexpected_held_frames() {
        let (fps, hz) = (24000.0f32 / 1001.0, 60.0f32);
        let mut m = VideoPresentMeter::default();
        m.set_source_fps(Some(fps));
        m.set_refresh_hz(hz);
        let (period, vsync) = (1001.0 / 24000.0, 1.0 / 60.0);
        for i in 0..1440u64 {
            let due = i as f64 * period;
            let shown = (due / vsync - 1e-6).ceil() * vsync;
            m.drawn_frame(i + 1, shown, Some((due, shown)));
        }
        let r = m.reading(1440).unwrap();
        assert_eq!(r.unexpected_held, 0, "{r:?}");
        assert_eq!(r.held, r.expected_held, "{r:?}");
    }

    #[test]
    fn a_stream_slower_than_the_refresh_allows_holds_the_meter_expects() {
        let (fps, hz) = (24000.0f32 / 1001.0, 30.0f32);
        let mut m = VideoPresentMeter::default();
        m.set_source_fps(Some(fps));
        m.set_refresh_hz(hz);
        let (period, vsync) = (1001.0 / 24000.0, 1.0 / 30.0);
        for i in 0..480u64 {
            let due = i as f64 * period;
            let shown = (due / vsync - 1e-6).ceil() * vsync;
            m.drawn_frame(i + 1, shown, Some((due, shown)));
        }
        let r = m.reading(480).unwrap();
        assert!(r.expected_held > 0, "{r:?}");
        assert_eq!(r.unexpected_held, 0, "{r:?}");
    }

    #[test]
    fn a_late_frame_is_unexpected_and_reports_how_late_it_was() {
        let mut m = VideoPresentMeter::default();
        m.set_source_fps(Some(25.0));
        m.set_refresh_hz(50.0);
        for i in 0..10u64 {
            m.drawn_frame(
                i + 1,
                i as f64 * 0.04,
                Some((i as f64 * 0.04, i as f64 * 0.04)),
            );
        }
        m.drawn_frame(11, 0.4 + 0.1, Some((0.4, 0.5)));
        let r = m.reading(11).unwrap();
        assert_eq!((r.held, r.unexpected_held), (1, 1), "{r:?}");
        let h = m.held_frames[0];
        assert!(
            (h.late_ms - 100.0).abs() < 0.1 && (h.pts_s - 0.4).abs() < 1e-9,
            "{h:?}"
        );
    }

    #[test]
    fn a_field_paced_source_counts_each_frame_once_and_both_fields() {
        let mut m = VideoPresentMeter::default();
        m.set_source_fps(Some(25.0));
        for serial in 1..=50u64 {
            let at = serial as f64 * 0.040;
            m.drawn_field(serial, false, at, None);
            m.drawn_field(serial, true, at + 0.020, None);
        }
        let r = m.reading(50).unwrap();
        let f = m.field_reading().unwrap();
        assert_eq!(
            (r.shown, f.fields_shown, r.unseen, r.held),
            (50, 100, 0, 0),
            "{r:?}"
        );
        assert!((r.interval_p95_ms - 40.0).abs() < 0.5, "{r:?}");
        assert!((f.interval_p95_ms - 20.0).abs() < 0.5, "{f:?}");
    }

    #[test]
    fn a_missed_second_field_is_counted_and_the_frame_still_once() {
        let mut m = VideoPresentMeter::default();
        m.set_source_fps(Some(25.0));
        m.drawn_field(1, false, 0.0, None);
        m.drawn_field(1, true, 0.020, None);
        m.drawn_field(2, false, 0.040, None);
        m.drawn_field(3, false, 0.080, None);
        m.drawn_field(3, true, 0.100, None);
        let r = m.reading(3).unwrap();
        let f = m.field_reading().unwrap();
        assert_eq!(
            (r.shown, f.fields_shown, f.fields_missed),
            (3, 5, 1),
            "{f:?}"
        );
    }

    #[test]
    fn the_present_meter_forgets_intervals_older_than_ten_seconds() {
        let mut m = VideoPresentMeter::default();
        m.drawn(1, 0.0);
        m.drawn(2, 5.0);
        for i in 3..300u64 {
            m.drawn(i, 5.0 + (i - 2) as f64 * 0.04);
        }
        let r = m.reading(300).unwrap();
        assert!(r.interval_max_ms < 50.0, "{r:?}");
    }
}
