use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use crate::media_info::Variant;

const BLOCKED_READ: Duration = Duration::from_millis(4);
const EWMA_WEIGHT: f64 = 0.5;
const DOWN_HEADROOM: f64 = 1.15;
const FAST_HEADROOM: f64 = 2.0;
const UP_MARGIN: f64 = 0.5;
const MIN_SAMPLE_BYTES: usize = 8 * 1024;
const MAX_WINDOW: Duration = Duration::from_millis(1500);
const PROBE_SECONDS_BASE: f64 = 4.0;
const PROBE_SECONDS_MAX: f64 = 64.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AbrDecision {
    Stay,
    Switch(usize),
}

#[derive(Debug, Clone)]
pub struct AbrController {
    bitrates: Vec<u64>,
    pixels: Vec<u64>,
    decode_ns_per_pixel: Option<f64>,
    decode_interval: Option<Duration>,
    current: usize,
    estimate_bps: Option<f64>,
    window_bytes: usize,
    window_time: Duration,
    unblocked_bytes: u64,
    probe_seconds: f64,
    probing: bool,
    live: LiveWindow,
    why: String,
}

#[derive(Debug, Clone, Copy, Default)]
struct LiveWindow {
    bytes: usize,
    time: Duration,
    wait_bytes: usize,
    wait: Duration,
    media: Duration,
}

impl LiveWindow {
    fn add(&mut self, bytes: usize, elapsed: Duration, media: Duration) {
        self.media += media;
        self.bytes += bytes;
        self.time += elapsed;
        if elapsed >= self.wait {
            self.wait = elapsed;
            self.wait_bytes = bytes;
        }
    }

    fn transfer(&self) -> (usize, Duration) {
        (
            self.bytes.saturating_sub(self.wait_bytes),
            self.time.saturating_sub(self.wait),
        )
    }
}

#[derive(Debug, Clone, Default)]
pub struct SwitchBackOff {
    held: BTreeMap<usize, (Instant, Duration)>,
}

impl SwitchBackOff {
    pub fn refused(&mut self, target: usize, now: Instant) -> Duration {
        let wait = self
            .held
            .get(&target)
            .map_or(Duration::from_secs_f64(PROBE_SECONDS_BASE), |(_, w)| *w)
            .saturating_mul(2)
            .min(Duration::from_secs_f64(PROBE_SECONDS_MAX));
        self.held.insert(target, (now + wait, wait));
        wait
    }

    pub fn holds(&self, target: usize, now: Instant) -> bool {
        self.held
            .get(&target)
            .is_some_and(|(until, _)| now < *until)
    }

    pub fn accepted(&mut self, target: usize) {
        self.held.remove(&target);
    }
}

impl AbrController {
    pub fn new(variants: &[Variant]) -> Option<Self> {
        if variants.len() < 2 || variants.iter().any(|v| v.bitrate == 0) {
            return None;
        }
        let bitrates: Vec<u64> = variants.iter().map(|v| v.bitrate).collect();
        let pixels: Vec<u64> = variants
            .iter()
            .map(|v| u64::from(v.width.unwrap_or(0)) * u64::from(v.height.unwrap_or(0)))
            .collect();
        let lowest = bitrates
            .iter()
            .enumerate()
            .min_by_key(|(_, b)| **b)
            .map(|(i, _)| i)
            .unwrap_or(0);
        Some(Self {
            bitrates,
            pixels,
            decode_ns_per_pixel: None,
            decode_interval: None,
            current: lowest,
            estimate_bps: None,
            window_bytes: 0,
            window_time: Duration::ZERO,
            unblocked_bytes: 0,
            probe_seconds: PROBE_SECONDS_BASE,
            probing: false,
            live: LiveWindow::default(),
            why: String::new(),
        })
    }

    pub fn why(&self) -> &str {
        &self.why
    }

    pub fn current(&self) -> usize {
        self.current
    }

    pub fn estimate_bps(&self) -> Option<f64> {
        self.estimate_bps
    }

    pub fn probe_seconds(&self) -> f64 {
        self.probe_seconds
    }

    pub fn pin(&mut self, index: usize) {
        if index < self.bitrates.len() {
            self.current = index;
            self.reset_window();
            self.probing = false;
        }
    }

    fn reset_window(&mut self) {
        self.window_bytes = 0;
        self.window_time = Duration::ZERO;
        self.unblocked_bytes = 0;
        self.live = LiveWindow::default();
    }

    fn rate_of(&self, index: usize) -> u64 {
        self.bitrates.get(index).copied().unwrap_or(0)
    }

    fn sustainable(&self, index: usize, interval: Duration) -> bool {
        let pixels = self.pixels.get(index).copied().unwrap_or(0);
        match self.decode_ns_per_pixel {
            Some(per_pixel) if pixels > 0 => {
                per_pixel * pixels as f64 <= interval.as_nanos() as f64
            }
            _ => true,
        }
    }

    pub fn record_decode(&mut self, per_frame: Duration, interval: Duration) -> AbrDecision {
        let pixels = self.pixels.get(self.current).copied().unwrap_or(0);
        if pixels == 0 || interval.is_zero() {
            return AbrDecision::Stay;
        }
        let sample = per_frame.as_nanos() as f64 / pixels as f64;
        self.decode_ns_per_pixel = Some(match self.decode_ns_per_pixel {
            Some(prev) => prev * (1.0 - EWMA_WEIGHT) + sample * EWMA_WEIGHT,
            None => sample,
        });
        self.decode_interval = Some(interval);
        if self.sustainable(self.current, interval) {
            return AbrDecision::Stay;
        }
        let target = self
            .bitrates
            .iter()
            .enumerate()
            .filter(|(i, b)| **b < self.rate_of(self.current) && self.sustainable(*i, interval))
            .max_by_key(|(_, b)| **b)
            .map(|(i, _)| i)
            .or_else(|| {
                self.bitrates
                    .iter()
                    .enumerate()
                    .min_by_key(|(_, b)| **b)
                    .map(|(i, _)| i)
                    .filter(|i| *i != self.current)
            });
        match target {
            Some(target) => {
                self.why = format!(
                    "a frame takes {:.1} ms to decode, it is due every {:.1} ms",
                    per_frame.as_secs_f64() * 1000.0,
                    interval.as_secs_f64() * 1000.0
                );
                self.current = target;
                self.reset_window();
                self.probing = false;
                AbrDecision::Switch(target)
            }
            None => AbrDecision::Stay,
        }
    }

    pub fn record_read(&mut self, bytes: usize, elapsed: Duration) -> AbrDecision {
        if bytes == 0 {
            return AbrDecision::Stay;
        }
        self.window_bytes += bytes;
        self.window_time += elapsed;
        let current_rate = self.rate_of(self.current) as f64;
        let window_target = ((current_rate / 8.0) as usize).max(MIN_SAMPLE_BYTES);
        if self.window_bytes < window_target && self.window_time < MAX_WINDOW {
            return AbrDecision::Stay;
        }
        let window = (self.window_bytes, self.window_time);
        self.window_bytes = 0;
        self.window_time = Duration::ZERO;
        self.judge(window.0, window.1, false)
    }

    pub fn record_live_read(
        &mut self,
        bytes: usize,
        elapsed: Duration,
        media: Duration,
        keyframe: bool,
    ) -> AbrDecision {
        let (transferred, took) = self.live.transfer();
        let decision = if transferred > 0 && (keyframe || took >= MAX_WINDOW) {
            let arrived = std::mem::take(&mut self.live).media;
            let keeps_up = took.mul_f64(DOWN_HEADROOM) < arrived;
            self.judge(transferred, took, keeps_up)
        } else {
            AbrDecision::Stay
        };
        if decision == AbrDecision::Stay {
            self.live.add(bytes, elapsed, media);
        }
        decision
    }

    pub fn record_segment(
        &mut self,
        bytes: usize,
        waited: Duration,
        media: Duration,
    ) -> AbrDecision {
        if bytes == 0 {
            return AbrDecision::Stay;
        }
        let keeps_up = waited.mul_f64(DOWN_HEADROOM) < media;
        self.judge(bytes, waited, keeps_up)
    }

    fn judge(&mut self, window_bytes: usize, window_time: Duration, keeps_up: bool) -> AbrDecision {
        let current_rate = self.rate_of(self.current) as f64;
        let seconds = window_time.as_secs_f64();
        let bps = if seconds < BLOCKED_READ.as_secs_f64() {
            f64::INFINITY
        } else {
            window_bytes as f64 * 8.0 / seconds
        };
        let up_line = self
            .next_higher()
            .map_or(current_rate * FAST_HEADROOM, |i| {
                self.rate_of(i) as f64 * (1.0 + UP_MARGIN)
            });
        if bps >= up_line {
            self.unblocked_bytes += window_bytes as u64;
            return self.maybe_probe_up();
        }
        if keeps_up {
            return AbrDecision::Stay;
        }
        let estimate = match self.estimate_bps {
            None => bps,
            Some(prev) => prev * (1.0 - EWMA_WEIGHT) + bps * EWMA_WEIGHT,
        };
        self.estimate_bps = Some(estimate);
        self.unblocked_bytes = 0;
        if estimate.min(bps) < current_rate * DOWN_HEADROOM {
            let target = self.best_fit(estimate.min(bps));
            if self.rate_of(target) < self.rate_of(self.current) {
                if self.probing {
                    self.probe_seconds = (self.probe_seconds * 2.0).min(PROBE_SECONDS_MAX);
                    self.probing = false;
                }
                self.why = format!(
                    "the link carries {:.0} kbit/s, the variant needs {:.0}",
                    estimate.min(bps) / 1000.0,
                    current_rate / 1000.0
                );
                self.current = target;
                self.reset_window();
                return AbrDecision::Switch(target);
            }
        }
        AbrDecision::Stay
    }

    fn best_fit(&self, bps: f64) -> usize {
        let mut best: Option<usize> = None;
        for (i, b) in self.bitrates.iter().enumerate() {
            if *b as f64 * DOWN_HEADROOM <= bps && best.is_none_or(|j| self.rate_of(j) < *b) {
                best = Some(i);
            }
        }
        best.unwrap_or_else(|| {
            self.bitrates
                .iter()
                .enumerate()
                .min_by_key(|(_, b)| **b)
                .map(|(i, _)| i)
                .unwrap_or(0)
        })
    }

    fn next_higher(&self) -> Option<usize> {
        let current = self.rate_of(self.current);
        self.bitrates
            .iter()
            .enumerate()
            .filter(|(i, b)| {
                **b > current
                    && self
                        .decode_interval
                        .is_none_or(|interval| self.sustainable(*i, interval))
            })
            .min_by_key(|(_, b)| **b)
            .map(|(i, _)| i)
    }

    fn maybe_probe_up(&mut self) -> AbrDecision {
        let needed = self.rate_of(self.current) as f64 / 8.0 * self.probe_seconds;
        if (self.unblocked_bytes as f64) < needed {
            return AbrDecision::Stay;
        }
        if self.probing {
            self.probing = false;
            self.probe_seconds = PROBE_SECONDS_BASE;
        }
        self.estimate_bps = None;
        self.unblocked_bytes = 0;
        match self.next_higher() {
            Some(target) => {
                self.why = format!("the link had room for {:.0} s of video", self.probe_seconds);
                self.current = target;
                self.probing = true;
                AbrDecision::Switch(target)
            }
            None => AbrDecision::Stay,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn variants() -> Vec<Variant> {
        [(1_500_000u64, 360u32), (400_000, 180), (800_000, 270)]
            .iter()
            .enumerate()
            .map(|(i, (bitrate, h))| Variant {
                index: i as u32,
                bitrate: *bitrate,
                width: Some(h * 16 / 9),
                height: Some(*h),
                codecs: None,
                uri: None,
            })
            .collect()
    }

    fn unblocked(c: &mut AbrController, seconds_of_media: f64) -> Vec<AbrDecision> {
        let bytes = (c.bitrates[c.current] as f64 / 8.0 * seconds_of_media) as usize;
        let chunks = 20;
        (0..chunks)
            .map(|_| c.record_read(bytes / chunks, Duration::ZERO))
            .collect()
    }

    fn blocked_at(c: &mut AbrController, bytes_per_sec: usize, seconds: usize) -> Vec<AbrDecision> {
        (0..seconds * 5)
            .map(|_| c.record_read(bytes_per_sec / 5, Duration::from_millis(200)))
            .collect()
    }

    fn decode_variants() -> Vec<Variant> {
        [(8_000_000u64, 1080u32), (4_000_000, 720), (1_500_000, 480)]
            .iter()
            .enumerate()
            .map(|(i, (bitrate, h))| Variant {
                index: i as u32,
                bitrate: *bitrate,
                width: Some(h * 16 / 9),
                height: Some(*h),
                codecs: None,
                uri: None,
            })
            .collect()
    }

    const FRAME: Duration = Duration::from_millis(40);

    #[test]
    fn a_variant_that_decodes_slower_than_the_frame_interval_is_left_for_the_largest_that_fits() {
        let mut c = AbrController::new(&decode_variants()).expect("controller");
        c.pin(0);
        let decision = c.record_decode(Duration::from_millis(60), FRAME);
        assert_eq!(decision, AbrDecision::Switch(1));
        assert_eq!(c.current(), 1);
    }

    #[test]
    fn a_variant_that_decodes_inside_the_frame_interval_stays() {
        let mut c = AbrController::new(&decode_variants()).expect("controller");
        c.pin(0);
        assert_eq!(
            c.record_decode(Duration::from_millis(30), FRAME),
            AbrDecision::Stay
        );
    }

    #[test]
    fn a_decode_cost_too_high_for_every_variant_falls_to_the_cheapest() {
        let mut c = AbrController::new(&decode_variants()).expect("controller");
        c.pin(0);
        assert_eq!(
            c.record_decode(Duration::from_millis(400), FRAME),
            AbrDecision::Switch(2)
        );
    }

    #[test]
    fn a_variant_the_decoder_cannot_sustain_is_not_probed_again_while_the_network_is_fast() {
        let mut c = AbrController::new(&decode_variants()).expect("controller");
        c.pin(0);
        assert_eq!(
            c.record_decode(Duration::from_millis(60), FRAME),
            AbrDecision::Switch(1)
        );
        assert_eq!(
            c.record_decode(Duration::from_millis(30), FRAME),
            AbrDecision::Stay
        );
        for _ in 0..200 {
            let bytes = (c.bitrates[c.current] as f64 / 8.0) as usize / 4;
            assert!(!matches!(
                c.record_read(bytes, Duration::ZERO),
                AbrDecision::Switch(0)
            ));
        }
        assert_eq!(c.current(), 1);
    }

    #[test]
    fn an_unknown_picture_size_or_frame_interval_never_changes_the_variant() {
        let mut c = AbrController::new(&variants()).expect("controller");
        let mut no_size = decode_variants();
        no_size.iter_mut().for_each(|v| v.height = None);
        let mut d = AbrController::new(&no_size).expect("controller");
        assert_eq!(
            d.record_decode(Duration::from_secs(1), FRAME),
            AbrDecision::Stay
        );
        assert_eq!(
            c.record_decode(Duration::from_secs(1), Duration::ZERO),
            AbrDecision::Stay
        );
    }

    #[test]
    fn an_out_of_range_current_index_never_panics() {
        let mut c = AbrController::new(&variants()).expect("controller");
        c.current = 99;
        assert_eq!(c.rate_of(99), 0);
        let decision = c.record_read(1_000_000, Duration::from_millis(200));
        assert!(matches!(
            decision,
            AbrDecision::Stay | AbrDecision::Switch(_)
        ));
        assert_eq!(c.next_higher().map(|i| i < 3), Some(true));
    }

    #[test]
    fn needs_at_least_two_variants_with_bitrates() {
        assert!(AbrController::new(&variants()[..1]).is_none());
        let mut v = variants();
        v[0].bitrate = 0;
        assert!(AbrController::new(&v).is_none());
    }

    #[test]
    fn starts_at_the_lowest_bitrate() {
        let c = AbrController::new(&variants()).unwrap();
        assert_eq!(c.current(), 1);
    }

    #[test]
    fn unblocked_playback_probes_up_one_step_at_a_time() {
        let mut c = AbrController::new(&variants()).unwrap();
        assert!(unblocked(&mut c, 3.0)
            .iter()
            .all(|d| *d == AbrDecision::Stay));
        let d = unblocked(&mut c, 2.5);
        assert!(d.contains(&AbrDecision::Switch(2)));
        assert_eq!(c.current(), 2);
        unblocked(&mut c, 5.5);
        assert_eq!(c.current(), 0);
    }

    #[test]
    fn a_throttled_link_steps_down_to_what_fits() {
        let mut c = AbrController::new(&variants()).unwrap();
        c.pin(0);
        let d = blocked_at(&mut c, 120_000, 3);
        assert!(d.contains(&AbrDecision::Switch(2)));
        assert_eq!(c.current(), 2);
    }

    #[test]
    fn a_very_slow_link_falls_to_the_lowest() {
        let mut c = AbrController::new(&variants()).unwrap();
        c.pin(0);
        blocked_at(&mut c, 30_000, 4);
        assert_eq!(c.current(), 1);
    }

    #[test]
    fn a_failed_probe_doubles_the_wait_before_the_next_one() {
        let mut c = AbrController::new(&variants()).unwrap();
        unblocked(&mut c, 5.5);
        assert_eq!(c.current(), 2);
        assert_eq!(c.probe_seconds(), PROBE_SECONDS_BASE);
        blocked_at(&mut c, 40_000, 3);
        assert_eq!(c.current(), 1);
        assert_eq!(c.probe_seconds(), PROBE_SECONDS_BASE * 2.0);
        unblocked(&mut c, 5.5);
        assert_eq!(c.current(), 1);
        unblocked(&mut c, 4.0);
        assert_eq!(c.current(), 2);
    }

    #[test]
    fn a_probe_that_holds_resets_the_wait() {
        let mut c = AbrController::new(&variants()).unwrap();
        unblocked(&mut c, 5.5);
        blocked_at(&mut c, 40_000, 3);
        assert_eq!(c.probe_seconds(), PROBE_SECONDS_BASE * 2.0);
        unblocked(&mut c, 10.5);
        assert_eq!(c.current(), 2);
        unblocked(&mut c, 8.5);
        assert_eq!(c.probe_seconds(), PROBE_SECONDS_BASE);
    }

    #[test]
    fn short_blocks_on_a_fast_link_are_not_congestion() {
        let mut c = AbrController::new(&variants()).unwrap();
        c.pin(0);
        for _ in 0..200 {
            assert_eq!(
                c.record_read(64_000, Duration::from_millis(1)),
                AbrDecision::Stay
            );
        }
        assert_eq!(c.current(), 0);
        assert!(c.estimate_bps().is_none());
    }

    #[test]
    fn pinning_overrides_the_current_choice() {
        let mut c = AbrController::new(&variants()).unwrap();
        c.pin(0);
        assert_eq!(c.current(), 0);
        c.pin(9);
        assert_eq!(c.current(), 0);
    }

    #[test]
    fn sustained_throughput_that_clears_the_next_variants_margin_steps_up() {
        let close: Vec<Variant> = [(400_000u64, 180u32), (450_000, 200), (1_500_000, 360)]
            .iter()
            .enumerate()
            .map(|(i, (bitrate, h))| Variant {
                index: i as u32,
                bitrate: *bitrate,
                width: Some(h * 16 / 9),
                height: Some(*h),
                codecs: None,
                uri: None,
            })
            .collect();
        let mut c = AbrController::new(&close).unwrap();
        assert_eq!(c.current(), 0);
        let measured_bytes_per_sec = 700_000 / 8;
        let mut switched = false;
        for _ in 0..(40 * 5) {
            if c.record_read(measured_bytes_per_sec / 5, Duration::from_millis(200))
                == AbrDecision::Switch(1)
            {
                switched = true;
                break;
            }
        }
        assert!(
            switched,
            "700 kb/s measured never lifted a 400 kb/s stream to 450 kb/s"
        );
        assert_eq!(c.current(), 1);
    }

    fn live_segments(
        c: &mut AbrController,
        segments: usize,
        publish_wait: Duration,
        bytes_per_sec: Option<f64>,
    ) -> Vec<AbrDecision> {
        let frames = 50;
        let mut out = Vec::new();
        for _ in 0..segments {
            for frame in 0..frames {
                let bytes = c.bitrates[c.current] as usize / 8 * 2 / frames;
                let transfer = bytes_per_sec.map_or(Duration::ZERO, |r| {
                    Duration::from_secs_f64(bytes as f64 / r)
                });
                let wait = if frame == frames - 1 {
                    publish_wait
                } else {
                    Duration::ZERO
                };
                out.push(c.record_live_read(bytes, transfer + wait, FRAME, frame == 0));
            }
        }
        out
    }

    #[test]
    fn waiting_for_the_next_live_segment_is_not_a_slow_link() {
        let mut c = AbrController::new(&variants()).unwrap();
        c.pin(0);
        let decisions = live_segments(&mut c, 20, Duration::from_millis(1950), None);
        assert!(decisions.iter().all(|d| *d == AbrDecision::Stay));
        assert_eq!(c.current(), 0);
    }

    #[test]
    fn small_live_segments_that_arrive_in_time_are_not_a_slow_link() {
        let mut c = AbrController::new(&variants()).unwrap();
        c.pin(0);
        for _ in 0..20 {
            for frame in 0..50 {
                let request = match frame {
                    0 => Duration::from_millis(1100),
                    1 | 2 => Duration::from_millis(300),
                    _ => Duration::ZERO,
                };
                let decision = c.record_live_read(400, request, FRAME, frame == 0);
                assert_eq!(decision, AbrDecision::Stay, "{}", c.why());
            }
        }
    }

    #[test]
    fn a_live_stream_climbs_on_a_fast_link() {
        let mut c = AbrController::new(&variants()).unwrap();
        live_segments(&mut c, 20, Duration::from_millis(1950), None);
        assert_eq!(c.current(), 0);
    }

    #[test]
    fn a_live_stream_steps_down_on_a_slow_link() {
        let mut c = AbrController::new(&variants()).unwrap();
        c.pin(0);
        let decisions = live_segments(&mut c, 4, Duration::ZERO, Some(60_000.0));
        assert!(decisions.contains(&AbrDecision::Switch(1)), "{decisions:?}");
        assert!(c.why().contains("480 kbit/s"), "{}", c.why());
    }

    #[test]
    fn a_refused_target_is_held_longer_each_time_and_forgotten_once_accepted() {
        let mut b = SwitchBackOff::default();
        let t0 = Instant::now();
        let first = b.refused(2, t0);
        assert!(b.holds(2, t0 + first - Duration::from_millis(1)));
        assert!(!b.holds(1, t0));
        assert!(!b.holds(2, t0 + first));
        let second = b.refused(2, t0 + first);
        assert_eq!(second, first * 2);
        let longest = (0..10).map(|_| b.refused(2, t0)).max().unwrap();
        assert_eq!(longest, Duration::from_secs_f64(PROBE_SECONDS_MAX));
        b.accepted(2);
        assert!(!b.holds(2, t0));
        assert_eq!(b.refused(2, t0), first);
    }

    #[test]
    fn empty_reads_change_nothing() {
        let mut c = AbrController::new(&variants()).unwrap();
        assert_eq!(c.record_read(0, Duration::from_secs(1)), AbrDecision::Stay);
    }
}
