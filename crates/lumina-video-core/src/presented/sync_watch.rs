use std::time::Duration;

pub const SETTLE: Duration = Duration::from_secs(3);
pub const TOLERANCE: Duration = Duration::from_millis(300);
pub const HOLD: Duration = Duration::from_secs(3);
pub const APART: Duration = Duration::from_secs(10);
pub const BURST: u32 = 3;
pub const BURST_WINDOW: Duration = Duration::from_secs(300);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SyncVerdict {
    InSync,
    Learning,
    Off { error_ms: i64 },
    Resync { error_ms: i64 },
    GaveUp { error_ms: i64 },
}

#[derive(Default)]
pub struct SyncWatch {
    learning_since: Option<Duration>,
    learned: Vec<i64>,
    baseline_us: Option<i64>,
    off_since: Option<Duration>,
    resyncs: Vec<Duration>,
    gave_up: bool,
}

impl SyncWatch {
    pub fn relearn(&mut self) {
        self.learning_since = None;
        self.learned.clear();
        self.baseline_us = None;
        self.off_since = None;
    }

    pub fn baseline_ms(&self) -> Option<i64> {
        self.baseline_us.map(|b| b / 1000)
    }

    pub fn observe(
        &mut self,
        now: Duration,
        picture_us: Option<i64>,
        sound_us: i64,
        playing: bool,
    ) -> SyncVerdict {
        let Some(picture_us) = picture_us.filter(|_| playing) else {
            self.off_since = None;
            return SyncVerdict::Learning;
        };
        let gap = picture_us - sound_us;
        let Some(baseline) = self.baseline_us else {
            let since = *self.learning_since.get_or_insert(now);
            self.learned.push(gap);
            if now.saturating_sub(since) >= SETTLE {
                self.learned.sort_unstable();
                self.baseline_us = Some(self.learned[self.learned.len() / 2]);
                self.learned.clear();
            }
            return SyncVerdict::Learning;
        };
        let error_us = gap - baseline;
        let error_ms = error_us / 1000;
        if error_us.unsigned_abs() <= TOLERANCE.as_micros() as u64 {
            self.off_since = None;
            return SyncVerdict::InSync;
        }
        let since = *self.off_since.get_or_insert(now);
        if now.saturating_sub(since) < HOLD {
            return SyncVerdict::Off { error_ms };
        }
        self.resyncs
            .retain(|at| now.saturating_sub(*at) < BURST_WINDOW);
        if self
            .resyncs
            .last()
            .is_some_and(|at| now.saturating_sub(*at) < APART)
        {
            return SyncVerdict::Off { error_ms };
        }
        if self.resyncs.len() as u32 >= BURST {
            let first = !std::mem::replace(&mut self.gave_up, true);
            return if first {
                SyncVerdict::GaveUp { error_ms }
            } else {
                SyncVerdict::Off { error_ms }
            };
        }
        self.gave_up = false;
        self.resyncs.push(now);
        self.relearn();
        SyncVerdict::Resync { error_ms }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TICK: Duration = Duration::from_millis(100);
    const TV_OFFSET_US: i64 = -1_033_000;

    fn run(
        watch: &mut SyncWatch,
        from: Duration,
        secs: u64,
        gap_at: impl Fn(Duration) -> Option<i64>,
        playing: bool,
    ) -> (Vec<(Duration, SyncVerdict)>, Duration) {
        let mut out = Vec::new();
        let mut now = from;
        let end = from + Duration::from_secs(secs);
        while now < end {
            let sound = now.as_micros() as i64;
            let verdict = watch.observe(now, gap_at(now).map(|g| sound + g), sound, playing);
            if !matches!(verdict, SyncVerdict::InSync | SyncVerdict::Learning) {
                out.push((now, verdict));
            }
            now += TICK;
        }
        (out, now)
    }

    fn resyncs(events: &[(Duration, SyncVerdict)]) -> Vec<Duration> {
        events
            .iter()
            .filter(|(_, v)| matches!(v, SyncVerdict::Resync { .. }))
            .map(|(at, _)| *at)
            .collect()
    }

    #[test]
    fn a_steady_offset_however_large_is_the_devices_own_and_is_left_alone() {
        for offset in [TV_OFFSET_US, 0, 2_500_000] {
            let mut watch = SyncWatch::default();
            let jitter = |now: Duration| Some(offset + (now.as_millis() as i64 % 7 - 3) * 20_000);
            let (events, _) = run(&mut watch, Duration::ZERO, 3600, jitter, true);
            assert_eq!(events, vec![], "offset {offset} us");
            let learned = watch.baseline_ms().unwrap();
            assert!((learned - offset / 1000).abs() <= 60, "learned {learned}");
        }
    }

    #[test]
    fn sound_that_slides_away_from_the_picture_is_pulled_back_within_seconds() {
        let mut watch = SyncWatch::default();
        let steady = Duration::from_secs(600);
        let slide = move |now: Duration| {
            let late = now.saturating_sub(steady).as_micros() as i64 / 50;
            Some(TV_OFFSET_US + late)
        };
        let (events, _) = run(&mut watch, Duration::ZERO, 640, slide, true);
        let first = resyncs(&events)[0];
        let noticed = first - steady;
        assert!(
            noticed <= Duration::from_secs(19),
            "a 2 percent slide was corrected {noticed:?} after it began"
        );
        let Some((_, SyncVerdict::Resync { error_ms })) = events
            .iter()
            .find(|(_, v)| matches!(v, SyncVerdict::Resync { .. }))
        else {
            panic!("{events:?}")
        };
        assert!(
            (300..=400).contains(error_ms),
            "corrected at {error_ms} ms, before it is seconds out"
        );
    }

    #[test]
    fn a_short_wobble_a_pause_or_no_picture_reading_never_restarts_playback() {
        let mut watch = SyncWatch::default();
        let (_, at) = run(&mut watch, Duration::ZERO, 10, |_| Some(TV_OFFSET_US), true);
        let wobble = |now: Duration| {
            let secs = now.as_secs();
            Some(TV_OFFSET_US + if secs % 10 < 2 { 900_000 } else { 0 })
        };
        let (events, at) = run(&mut watch, at, 120, wobble, true);
        assert_eq!(
            resyncs(&events),
            Vec::<Duration>::new(),
            "a 2 s wobble is shorter than the hold"
        );
        let (events, at) = run(
            &mut watch,
            at,
            60,
            |_| Some(TV_OFFSET_US + 5_000_000),
            false,
        );
        assert_eq!(events, vec![], "paused");
        let (events, _) = run(&mut watch, at, 60, |_| None, true);
        assert_eq!(events, vec![], "the device gives no picture position");
    }

    #[test]
    fn a_fault_that_comes_straight_back_is_retried_a_few_times_then_reported_not_looped() {
        let mut watch = SyncWatch::default();
        let mut now = Duration::ZERO;
        let mut all = Vec::new();
        for _ in 0..24 {
            let began = now;
            let broken = move |t: Duration| {
                let since = t.saturating_sub(began);
                Some(if since < SETTLE + TICK {
                    TV_OFFSET_US
                } else {
                    TV_OFFSET_US + 2_000_000
                })
            };
            let (events, at) = run(&mut watch, now, 12, broken, true);
            all.extend(events);
            now = at;
        }
        let tried = resyncs(&all);
        let within = |from: Duration| {
            tried
                .iter()
                .filter(|at| **at >= from && **at < from + BURST_WINDOW)
                .count() as u32
        };
        for at in &tried {
            assert!(
                within(*at) <= BURST,
                "more than {BURST} in a window: {tried:?}"
            );
        }
        assert_eq!(within(Duration::ZERO), BURST, "{tried:?}");
        assert!(tried.windows(2).all(|w| w[1] - w[0] >= APART));
        let gave_up = all
            .iter()
            .filter(|(_, v)| matches!(v, SyncVerdict::GaveUp { .. }))
            .count();
        assert_eq!(gave_up, 1, "said once per burst, not every frame: {all:?}");
    }
}
