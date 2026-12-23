use crate::metrics::audio_health::ByteRate;
use crate::player_api::PipelineReading;
use crate::present_meter::{wait_stats, WaitStats};

pub const SAMPLES: usize = 256;
pub const STALL_MS: f32 = 50.0;
const LEARN_STEPS: usize = 8;

#[derive(Clone)]
pub struct Series {
    buf: [f32; SAMPLES],
    len: usize,
    at: usize,
}

impl Default for Series {
    fn default() -> Self {
        Series {
            buf: [0.0; SAMPLES],
            len: 0,
            at: 0,
        }
    }
}

impl Series {
    pub fn push(&mut self, v: f32) {
        self.buf[self.at] = v;
        self.at = (self.at + 1) % SAMPLES;
        self.len = (self.len + 1).min(SAMPLES);
    }

    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    pub fn stats(&self) -> Option<WaitStats> {
        (self.len > 0).then(|| wait_stats(&self.buf[..self.len]))
    }

    pub fn min(&self) -> Option<f32> {
        self.buf[..self.len].iter().copied().reduce(f32::min)
    }

    pub fn recent(&self, n: usize) -> Vec<f32> {
        let n = n.min(self.len);
        (0..n)
            .map(|k| self.buf[(self.at + SAMPLES - n + k) % SAMPLES])
            .collect()
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct FeedReading {
    pub sent: u64,
    pub send_gap_ms: Option<WaitStats>,
    pub feed_gap_ms: Option<WaitStats>,
    pub lead_ms: Option<WaitStats>,
    pub due_jumps: u64,
    pub frame_interval_ms: Option<f32>,
    pub ndl_queue: Option<u32>,
    pub ndl_queue_min: Option<u32>,
    pub ndl_queue_empty: u64,
    pub held_video: usize,
    pub sink_delay_ms: Option<f32>,
    pub last_sent_pts_us: Option<i64>,
    pub displayed_pts_us: Option<i64>,
    pub resample_adjust: Option<f64>,
    pub read_ahead_kb: Option<u64>,
    pub read_ahead_dry: u64,
    pub net_last_second_kb_s: Option<u32>,
    pub position_secs: f64,
    pub recent_send_gaps_ms: Vec<f32>,
    pub recent_send_leads_ms: Vec<f32>,
}

#[derive(Clone, Default)]
pub struct FeedMeter {
    pub sent: u64,
    pub dropped: u64,
    pub late: u64,
    pub due_jumps: u64,
    pub queue_empty: u64,
    send_gap: Series,
    feed_gap: Series,
    lead: Series,
    queue: Series,
    last_send: Option<f64>,
    last_feed: Option<f64>,
    last_due: Option<i64>,
    last_sent_pts_us: Option<i64>,
    due_steps: Series,
    learned: bool,
    frame_us: Option<i64>,
    pub last_queue: Option<u32>,
    pub net: ByteRate,
    net_total: Option<u64>,
}

impl FeedMeter {
    pub fn set_frame_interval_us(&mut self, us: Option<i64>) {
        self.frame_us = us.filter(|v| *v > 0);
        self.learned = false;
    }

    pub fn frame_interval_us(&self) -> Option<i64> {
        self.frame_us
    }

    pub fn feed(&mut self, now: f64) {
        if let Some(t) = self.last_feed {
            self.feed_gap.push(((now - t) * 1000.0) as f32);
        }
        self.last_feed = Some(now);
    }

    pub fn read_total(&mut self, now: f64, total: u64) {
        let delta = self.net_total.map(|t| total.saturating_sub(t)).unwrap_or(0);
        self.net_total = Some(total);
        self.net.add(now.max(0.0) as u64, delta);
    }

    pub fn sent(&mut self, now: f64, due_us: i64, clock_us: Option<i64>) {
        self.sent += 1;
        if let Some(t) = self.last_send {
            self.send_gap.push(((now - t) * 1000.0) as f32);
        }
        self.last_send = Some(now);
        self.last_sent_pts_us = Some(due_us);
        if let Some(c) = clock_us {
            let lead = (due_us - c) as f32 / 1000.0;
            self.lead.push(lead);
            if lead < 0.0 {
                self.late += 1;
            }
        }
        if let Some(prev) = self.last_due {
            let step = due_us - prev;
            if step > 0 {
                self.due_steps.push(step as f32);
            }
            if (self.frame_us.is_none() || self.learned) && self.due_steps.len() >= LEARN_STEPS {
                self.frame_us = self.due_steps.stats().map(|s| s.median_ms as i64);
                self.learned = true;
            }
            if self.frame_us.is_some_and(|frame| step > frame * 3 / 2) {
                self.due_jumps += 1;
            }
        }
        self.last_due = Some(due_us);
    }

    pub fn dropped(&mut self) {
        self.dropped += 1;
    }

    pub fn queue(&mut self, len: Option<u32>) {
        self.last_queue = len;
        if let Some(n) = len {
            self.queue.push(n as f32);
            if n == 0 {
                self.queue_empty += 1;
            }
        }
    }

    pub fn restart(&mut self) {
        let frame_us = self.frame_us;
        let learned = self.learned;
        let net = self.net.clone();
        let net_total = self.net_total;
        *self = FeedMeter::default();
        self.frame_us = frame_us;
        self.learned = learned;
        self.net = net;
        self.net_total = net_total;
    }

    pub fn fill_sends(&self, r: &mut PipelineReading) {
        r.dropped_frames = Some(r.dropped_frames.unwrap_or(0) + self.dropped);
        r.late_frames = Some(r.late_frames.unwrap_or(0) + self.late);
        let f = r.feed.get_or_insert_with(FeedReading::default);
        f.sent += self.sent;
        f.send_gap_ms = self.send_gap.stats().or(f.send_gap_ms);
        f.lead_ms = self.lead.stats().or(f.lead_ms);
        f.recent_send_gaps_ms = self.send_gap.recent(SAMPLES);
        f.recent_send_leads_ms = self.lead.recent(SAMPLES);
        f.due_jumps += self.due_jumps;
        f.last_sent_pts_us = self.last_sent_pts_us;
        f.frame_interval_ms = self
            .frame_us
            .map(|u| u as f32 / 1000.0)
            .or(f.frame_interval_ms);
    }

    pub fn fill_pump(&self, r: &mut PipelineReading, now: f64) {
        let f = r.feed.get_or_insert_with(FeedReading::default);
        f.feed_gap_ms = self.feed_gap.stats();
        f.ndl_queue = self.last_queue;
        f.ndl_queue_min = self.queue.min().map(|v| v as u32);
        f.ndl_queue_empty = self.queue_empty;
        f.net_last_second_kb_s = self.net.last_second_kb_s(now.max(0.0) as u64);
        r.average_bitrate = self.net.mean_kb_s().map(|kb| kb as u64 * 1000);
    }

    pub fn send_gaps(&self) -> &Series {
        &self.send_gap
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::player_api::PipelineReading;

    #[test]
    fn series_stats_come_from_the_last_samples_only() {
        let mut s = Series::default();
        for v in 0..1000 {
            s.push(v as f32);
        }
        assert_eq!(s.len(), SAMPLES);
        assert_eq!(s.min(), Some((1000 - SAMPLES) as f32));
        assert_eq!(s.stats().unwrap().samples, SAMPLES);
        assert_eq!(s.recent(3), vec![997.0, 998.0, 999.0]);
    }

    #[test]
    fn the_network_rate_follows_a_fake_clock_through_the_shared_byte_rate() {
        let mut m = FeedMeter::default();
        let mut total = 0u64;
        for tick in 0..=200 {
            let t = tick as f64 * 0.1;
            total += if t < 10.0 { 300_000 } else { 100_000 };
            m.read_total(t, total);
        }
        let mut r = PipelineReading::default();
        m.fill_pump(&mut r, 20.0);
        assert_eq!(r.feed.as_ref().unwrap().net_last_second_kb_s, Some(8000));
        let ten = r.average_bitrate.unwrap();
        assert!((ten as f64 - 8_000_000.0).abs() < 1_000_000.0, "{ten}");
    }

    #[test]
    fn the_feed_meter_counts_late_sends_jumps_and_gaps() {
        let mut m = FeedMeter::default();
        m.set_frame_interval_us(Some(41_708));
        let mut clock = 0i64;
        for i in 0..10 {
            let due = i * 41_708 + if i == 6 { 41_708 } else { 0 };
            m.sent(i as f64 * 0.041708, due, Some(clock));
            clock = due + if i == 4 { 60_000 } else { -50_000 };
        }
        let mut r = PipelineReading::default();
        m.fill_sends(&mut r);
        let f = r.feed.unwrap();
        assert_eq!(f.sent, 10);
        assert_eq!(f.due_jumps, 1);
        assert_eq!(r.late_frames, Some(1));
        let gap = f.send_gap_ms.unwrap();
        assert!((gap.median_ms - 41.7).abs() < 0.1, "{gap:?}");
    }

    #[test]
    fn the_frame_interval_is_learned_from_display_order_steps() {
        let mut m = FeedMeter::default();
        for i in 0..20 {
            m.sent(
                i as f64 * 0.04,
                i * 41_708 + if i >= 12 { 83_416 } else { 0 },
                None,
            );
        }
        assert_eq!(m.frame_interval_us(), Some(41_708));
        assert_eq!(m.due_jumps, 1);
    }
}
