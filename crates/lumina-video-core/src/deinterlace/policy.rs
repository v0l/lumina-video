use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::stream_scan::Interlace;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum Mode {
    Off,
    #[default]
    Auto,
    Always,
}

impl Mode {
    pub fn label(self) -> &'static str {
        match self {
            Mode::Off => "Off",
            Mode::Auto => "Auto",
            Mode::Always => "Always",
        }
    }

    pub fn step(self, dir: i32) -> Mode {
        const ALL: [Mode; 3] = [Mode::Off, Mode::Auto, Mode::Always];
        let at = ALL.iter().position(|m| *m == self).unwrap_or(1) as i32;
        ALL[(at + dir).clamp(0, 2) as usize]
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum Quality {
    #[default]
    Automatic,
    MotionAdaptive,
    Bob,
}

impl Quality {
    pub fn label(self) -> &'static str {
        match self {
            Quality::Automatic => "Automatic",
            Quality::MotionAdaptive => "Motion adaptive",
            Quality::Bob => "Bob",
        }
    }

    pub fn step(self, dir: i32) -> Quality {
        const ALL: [Quality; 3] = [Quality::Automatic, Quality::MotionAdaptive, Quality::Bob];
        let at = ALL.iter().position(|m| *m == self).unwrap_or(0) as i32;
        ALL[(at + dir).clamp(0, 2) as usize]
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub mode: Mode,
    pub quality: Quality,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Pass {
    Bob,
    Adaptive,
}

pub fn effective_interlace(stream: Option<Interlace>, decoded: Option<Interlace>) -> Interlace {
    match (stream, decoded) {
        (Some(s), Some(Interlace::None)) if s.is_interlaced() => Interlace::None,
        (Some(s), _) => s,
        (None, Some(d)) => d,
        (None, None) => Interlace::None,
    }
}

pub fn active(mode: Mode, interlace: Interlace) -> bool {
    match mode {
        Mode::Off => false,
        Mode::Auto => interlace.is_interlaced(),
        Mode::Always => true,
    }
}

pub fn bottom_first(interlace: Interlace) -> bool {
    interlace.bottom_first()
}

pub fn playing_text(shown_fps: f32, source_frame_fps: Option<f32>) -> String {
    let trimmed = |f: f32| {
        let s = format!("{f:.2}");
        s.trim_end_matches('0').trim_end_matches('.').to_string()
    };
    match source_frame_fps {
        Some(frames) => format!(
            "{} fps shown, {}i source, deinterlaced",
            trimmed(shown_fps),
            frames.round() as i64
        ),
        None => format!("{} fps", trimmed(shown_fps)),
    }
}

pub fn presented_rate(fields: Option<f32>, frames: Option<f32>) -> Option<f32> {
    fields.or(frames)
}

#[derive(Clone, Debug, Default)]
pub struct RateMeter {
    stamps: std::collections::VecDeque<Instant>,
}

impl RateMeter {
    const WINDOW: Duration = Duration::from_secs(2);

    pub fn record(&mut self, at: Instant) {
        self.stamps.push_back(at);
        while self
            .stamps
            .front()
            .is_some_and(|f| at.saturating_duration_since(*f) > Self::WINDOW)
        {
            self.stamps.pop_front();
        }
    }

    pub fn per_second(&self) -> Option<f32> {
        let (first, last) = (self.stamps.front()?, self.stamps.back()?);
        let span = last.saturating_duration_since(*first).as_secs_f32();
        (self.stamps.len() >= 4 && span > 0.2).then(|| (self.stamps.len() - 1) as f32 / span)
    }

    pub fn clear(&mut self) {
        self.stamps.clear();
    }
}

const BUDGET_SHARE: f32 = 0.5;
const SAMPLES_BEFORE_DECISION: u32 = 6;
const RETRY_AFTER: u32 = 150;

#[derive(Clone, Copy, Debug, Default)]
struct Average {
    value: f32,
    count: u32,
}

impl Average {
    fn add(&mut self, sample: f32) {
        self.count += 1;
        self.value = if self.count == 1 {
            sample
        } else {
            self.value * 0.75 + sample * 0.25
        };
    }

    fn reset(&mut self) {
        *self = Average::default();
    }
}

#[derive(Clone, Debug)]
pub struct CostGovernor {
    quality: Quality,
    adaptive: Average,
    bob: Average,
    on_bob: bool,
    since_fallback: u32,
}

impl CostGovernor {
    pub fn new(quality: Quality) -> CostGovernor {
        CostGovernor {
            quality,
            adaptive: Average::default(),
            bob: Average::default(),
            on_bob: false,
            since_fallback: 0,
        }
    }

    pub fn set_quality(&mut self, quality: Quality) {
        if self.quality != quality {
            *self = CostGovernor::new(quality);
        }
    }

    pub fn next_pass(&self) -> Pass {
        match self.quality {
            Quality::Bob => Pass::Bob,
            Quality::MotionAdaptive => Pass::Adaptive,
            Quality::Automatic if self.on_bob && self.since_fallback < RETRY_AFTER => Pass::Bob,
            Quality::Automatic => Pass::Adaptive,
        }
    }

    pub fn record(&mut self, pass: Pass, cost_ms: f32, budget_ms: f32) {
        if self.quality != Quality::Automatic {
            return;
        }
        match pass {
            Pass::Bob => {
                self.bob.add(cost_ms);
                self.since_fallback += 1;
            }
            Pass::Adaptive => {
                self.adaptive.add(cost_ms);
                if self.adaptive.count >= SAMPLES_BEFORE_DECISION {
                    self.on_bob = self.adaptive.value > budget_ms * BUDGET_SHARE;
                    self.since_fallback = 0;
                    if self.on_bob {
                        self.adaptive.reset();
                    }
                }
            }
        }
    }

    pub fn adaptive_cost_ms(&self) -> Option<f32> {
        (self.adaptive.count > 0).then_some(self.adaptive.value)
    }

    pub fn samples(&self, pass: Pass) -> u32 {
        match pass {
            Pass::Bob => self.bob.count,
            Pass::Adaptive => self.adaptive.count,
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub struct FieldClock {
    arrived: Option<Instant>,
    interval: Duration,
}

impl FieldClock {
    pub fn new(frame_interval: Duration) -> FieldClock {
        FieldClock {
            arrived: None,
            interval: frame_interval,
        }
    }

    pub fn set_interval(&mut self, interval: Duration) {
        if interval > Duration::ZERO {
            self.interval = interval;
        }
    }

    pub fn interval(&self) -> Duration {
        self.interval
    }

    pub fn frame_arrived(&mut self, now: Instant, measured_gap: Option<Duration>) {
        if let Some(gap) = measured_gap
            .filter(|g| *g > Duration::from_millis(8) && *g < Duration::from_millis(200))
        {
            self.interval = self.interval.mul_f32(0.8) + gap.mul_f32(0.2);
        }
        self.arrived = Some(now);
    }

    pub fn second_field(&self, now: Instant) -> bool {
        match self.arrived {
            Some(at) => now.saturating_duration_since(at) * 2 >= self.interval,
            None => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn auto_deinterlaces_only_flagged_streams_always_everything_off_nothing() {
        for i in [
            Interlace::TopFirst,
            Interlace::BottomFirst,
            Interlace::Mixed,
        ] {
            assert!(active(Mode::Auto, i));
            assert!(active(Mode::Always, i));
            assert!(!active(Mode::Off, i));
        }
        assert!(!active(Mode::Auto, Interlace::None));
        assert!(active(Mode::Always, Interlace::None));
        assert!(!active(Mode::Off, Interlace::None));
        assert_eq!(Settings::default().mode, Mode::Auto);
    }

    #[test]
    fn a_decoder_that_already_deinterlaced_is_never_deinterlaced_twice() {
        let stream = Some(Interlace::TopFirst);
        assert_eq!(
            effective_interlace(stream, Some(Interlace::None)),
            Interlace::None
        );
        assert_eq!(
            effective_interlace(stream, Some(Interlace::Mixed)),
            Interlace::TopFirst
        );
        assert_eq!(effective_interlace(stream, None), Interlace::TopFirst);
        assert_eq!(
            effective_interlace(None, Some(Interlace::BottomFirst)),
            Interlace::BottomFirst
        );
        assert_eq!(effective_interlace(None, None), Interlace::None);
        assert_eq!(
            effective_interlace(Some(Interlace::None), Some(Interlace::Mixed)),
            Interlace::None
        );
    }

    #[test]
    fn the_panel_says_50_fps_from_25i() {
        assert_eq!(
            playing_text(50.0, Some(25.0)),
            "50 fps shown, 25i source, deinterlaced"
        );
        assert_eq!(
            playing_text(50.32, Some(25.16)),
            "50.32 fps shown, 25i source, deinterlaced"
        );
        assert_eq!(playing_text(23.976, None), "23.98 fps");
    }

    fn read_after(rate: f64, fields_per_frame: &[u64], secs: u64) -> Option<f32> {
        let t0 = Instant::now();
        let mut frames = RateMeter::default();
        let mut fields = RateMeter::default();
        let interval = 1.0 / rate;
        let total = (rate * secs as f64) as u64;
        for k in 0..total {
            let at = t0 + Duration::from_secs_f64(k as f64 * interval);
            frames.record(at);
            fields.record(at);
            if fields_per_frame[(k as usize) % fields_per_frame.len()] == 2 {
                fields.record(at + Duration::from_secs_f64(interval / 2.0));
            }
        }
        presented_rate(fields.per_second(), frames.per_second())
    }

    #[test]
    fn the_presented_rate_follows_the_source_over_ten_seconds() {
        for rate in [25.0, 50.0, 23.976, 59.94] {
            let got = read_after(rate, &[1], 10).unwrap();
            assert!((got as f64 - rate).abs() <= 1.0, "{rate}: {got}");
        }
    }

    #[test]
    fn a_25i_channel_reads_50_with_both_fields_and_the_real_rate_when_some_are_skipped() {
        let both = read_after(25.0, &[2], 10).unwrap();
        assert!((both - 50.0).abs() <= 1.0, "{both}");
        let some = read_after(25.0, &[2, 1, 1], 10).unwrap();
        assert!((some - 100.0 / 3.0).abs() <= 1.0, "{some}");
    }

    #[test]
    fn the_meter_counts_two_fields_per_frame_and_one_per_progressive_frame() {
        let t0 = Instant::now();
        let mut fields = RateMeter::default();
        let mut frames = RateMeter::default();
        assert_eq!(fields.per_second(), None);
        for k in 0..50u64 {
            let at = t0 + Duration::from_millis(k * 40);
            frames.record(at);
            fields.record(at);
            fields.record(at + Duration::from_millis(20));
        }
        let f = fields.per_second().unwrap();
        let p = frames.per_second().unwrap();
        assert!((f - 50.0).abs() < 1.5, "{f}");
        assert!((p - 25.0).abs() < 1.0, "{p}");
    }

    #[test]
    fn a_slow_gpu_falls_back_to_bob_by_measured_cost_and_retries_later() {
        let mut g = CostGovernor::new(Quality::Automatic);
        let budget = 20.0;
        assert_eq!(g.next_pass(), Pass::Adaptive);
        for _ in 0..SAMPLES_BEFORE_DECISION {
            assert_eq!(g.next_pass(), Pass::Adaptive);
            g.record(Pass::Adaptive, 14.0, budget);
        }
        assert_eq!(g.next_pass(), Pass::Bob);
        for _ in 0..RETRY_AFTER - 1 {
            g.record(Pass::Bob, 3.0, budget);
            assert_eq!(g.next_pass(), Pass::Bob);
        }
        g.record(Pass::Bob, 3.0, budget);
        assert_eq!(g.next_pass(), Pass::Adaptive);
    }

    #[test]
    fn a_fast_gpu_keeps_the_adaptive_pass() {
        let mut g = CostGovernor::new(Quality::Automatic);
        for _ in 0..50 {
            g.record(Pass::Adaptive, 2.0, 20.0);
            assert_eq!(g.next_pass(), Pass::Adaptive);
        }
        assert!(g.adaptive_cost_ms().unwrap() < 3.0);
    }

    #[test]
    fn the_budget_is_the_field_interval_so_a_60_hz_budget_is_tighter() {
        let cost = 9.0;
        let mut at_50 = CostGovernor::new(Quality::Automatic);
        let mut at_100 = CostGovernor::new(Quality::Automatic);
        for _ in 0..SAMPLES_BEFORE_DECISION {
            at_50.record(Pass::Adaptive, cost, 20.0);
            at_100.record(Pass::Adaptive, cost, 10.0);
        }
        assert_eq!(at_50.next_pass(), Pass::Adaptive);
        assert_eq!(at_100.next_pass(), Pass::Bob);
    }

    #[test]
    fn forced_qualities_ignore_cost() {
        let mut bob = CostGovernor::new(Quality::Bob);
        let mut full = CostGovernor::new(Quality::MotionAdaptive);
        for _ in 0..20 {
            bob.record(Pass::Bob, 100.0, 20.0);
            full.record(Pass::Adaptive, 100.0, 20.0);
        }
        assert_eq!(bob.next_pass(), Pass::Bob);
        assert_eq!(full.next_pass(), Pass::Adaptive);
    }

    #[test]
    fn each_field_is_shown_once_at_half_the_frame_interval() {
        let t0 = Instant::now();
        let mut clock = FieldClock::new(Duration::from_millis(40));
        assert!(!clock.second_field(t0));
        clock.frame_arrived(t0, None);
        assert!(!clock.second_field(t0));
        assert!(!clock.second_field(t0 + Duration::from_millis(19)));
        assert!(clock.second_field(t0 + Duration::from_millis(20)));
        assert!(clock.second_field(t0 + Duration::from_millis(39)));
        clock.frame_arrived(
            t0 + Duration::from_millis(40),
            Some(Duration::from_millis(40)),
        );
        assert!(!clock.second_field(t0 + Duration::from_millis(41)));
    }

    #[test]
    fn the_interval_follows_the_measured_gap() {
        let t0 = Instant::now();
        let mut clock = FieldClock::new(Duration::from_millis(40));
        for k in 1..60 {
            clock.frame_arrived(
                t0 + Duration::from_millis(33 * k),
                Some(Duration::from_millis(33)),
            );
        }
        let last = t0 + Duration::from_millis(33 * 59);
        assert!(!clock.second_field(last + Duration::from_millis(15)));
        assert!(clock.second_field(last + Duration::from_millis(17)));
    }

    #[test]
    fn mode_and_quality_step_and_stop_at_the_ends() {
        assert_eq!(Mode::Auto.step(1), Mode::Always);
        assert_eq!(Mode::Always.step(1), Mode::Always);
        assert_eq!(Mode::Auto.step(-1), Mode::Off);
        assert_eq!(Quality::Automatic.step(-1), Quality::Automatic);
        assert_eq!(Quality::Automatic.step(1), Quality::MotionAdaptive);
        assert_eq!(Quality::MotionAdaptive.step(1), Quality::Bob);
    }
}
