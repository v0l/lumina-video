#[derive(Clone, Debug, Default, PartialEq)]
pub struct AudioHealth {
    pub underruns: Option<u64>,
    pub late_buffers: u64,
    pub discont_buffers: u64,
    pub buffer_ms: Option<u32>,
    pub drift_ms: Option<i32>,
    pub stream_errors_per_min: Option<u32>,
    pub max_audio_gap_ms: Option<u32>,
    pub source_silence_ms: Option<u32>,
    pub source_burst_kb_s: Option<u32>,
    pub source_mean_kb_s: Option<u32>,
    pub runq_ms_per_s: Option<u32>,
    pub video_fps: Option<f32>,
    pub source_fps: Option<f32>,
    pub clock_stall: Option<String>,
}

pub const AUDIO_LEADS_MAX_MS: i32 = 45;
pub const AUDIO_LAGS_MAX_MS: i32 = 125;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Verdict {
    Healthy,
    Starved,
    BurstySource,
    StreamErrors,
    SinkUnderrun,
    Drift,
    VideoPacedSlow,
}

impl Verdict {
    pub fn text(self) -> &'static str {
        match self {
            Verdict::Healthy => "healthy",
            Verdict::Starved => "starved of CPU",
            Verdict::BurstySource => "bursty source",
            Verdict::StreamErrors => "stream errors",
            Verdict::SinkUnderrun => "sink underrun",
            Verdict::Drift => "A/V drift",
            Verdict::VideoPacedSlow => "video slower than the source",
        }
    }
}

impl AudioHealth {
    pub fn verdict(&self) -> Verdict {
        let buffer = self.buffer_ms;
        let beyond_buffer = |ms: Option<u32>| match (ms, buffer) {
            (Some(ms), Some(b)) => ms > b,
            _ => false,
        };
        if self.stream_errors_per_min.is_some_and(|n| n > 0) || beyond_buffer(self.max_audio_gap_ms)
        {
            return Verdict::StreamErrors;
        }
        if beyond_buffer(self.source_silence_ms) {
            return Verdict::BurstySource;
        }
        let underran = self.underruns.is_some_and(|n| n > 0) || self.late_buffers > 0;
        if underran && beyond_buffer(self.runq_ms_per_s) {
            return Verdict::Starved;
        }
        if underran {
            if self.paced_slow() {
                return Verdict::VideoPacedSlow;
            }
            return Verdict::SinkUnderrun;
        }
        if self
            .drift_ms
            .is_some_and(|d| !(-AUDIO_LEADS_MAX_MS..=AUDIO_LAGS_MAX_MS).contains(&d))
        {
            return Verdict::Drift;
        }
        if self.paced_slow() {
            return Verdict::VideoPacedSlow;
        }
        Verdict::Healthy
    }

    pub fn paced_slow(&self) -> bool {
        match (self.video_fps, self.source_fps) {
            (Some(v), Some(s)) => s > 1.0 && v > 1.0 && v < s - 1.0,
            _ => false,
        }
    }

    pub fn rows(&self) -> Vec<(&'static str, String)> {
        let mut rows = Vec::new();
        rows.push((
            "Audio underruns",
            match self.underruns {
                Some(n) => format!("{n}"),
                None => format!("{} late", self.late_buffers),
            },
        ));
        if let Some(ms) = self.buffer_ms {
            rows.push(("Audio buffer", format!("{ms} ms")));
        }
        if let Some(ms) = self.drift_ms {
            rows.push(("A/V drift", format!("{ms} ms")));
        }
        if let Some(n) = self.stream_errors_per_min {
            rows.push(("Stream errors", format!("{n} per minute")));
        }
        if let Some(ms) = self.max_audio_gap_ms {
            rows.push(("Longest audio gap", format!("{ms} ms")));
        }
        if let Some(kb) = self.source_burst_kb_s {
            rows.push(("Source burst", format!("{} kb/s peak", kb)));
        }
        if let Some(why) = &self.clock_stall {
            rows.push(("Audio clock", why.clone()));
        }
        if let Some(ms) = self.runq_ms_per_s {
            rows.push(("CPU wait", format!("{ms} ms per s")));
        }
        rows.push(("Audio health", self.verdict().text().to_string()));
        rows
    }

    pub fn trace_line(&self) -> String {
        format!(
            "audio-health underruns={} late={} discont={} buffer_ms={} drift_ms={} errors_per_min={} gap_ms={} burst_kbs={} mean_kbs={} runq_ms_s={} video_fps={} source_fps={} verdict={}",
            opt(self.underruns),
            self.late_buffers,
            self.discont_buffers,
            opt(self.buffer_ms),
            opt(self.drift_ms),
            opt(self.stream_errors_per_min),
            opt(self.max_audio_gap_ms),
            opt(self.source_burst_kb_s),
            opt(self.source_mean_kb_s),
            opt(self.runq_ms_per_s),
            opt(self.video_fps.map(|f| (f * 10.0).round() / 10.0)),
            opt(self.source_fps.map(|f| (f * 10.0).round() / 10.0)),
            self.verdict().text().replace(' ', "_"),
        )
    }
}

fn opt<T: std::fmt::Display>(v: Option<T>) -> String {
    v.map(|v| v.to_string()).unwrap_or_else(|| "-".into())
}

#[derive(Clone, Debug, Default)]
pub struct TsScan {
    last_cc: std::collections::HashMap<u16, u8>,
    errors: Vec<f64>,
    last_audio_at: Option<f64>,
    gaps: Vec<(f64, f64)>,
    pub audio_pid: Option<u16>,
}

impl TsScan {
    pub fn feed(&mut self, now_s: f64, data: &[u8]) {
        for pkt in data.as_chunks::<188>().0 {
            if pkt[0] != 0x47 {
                continue;
            }
            let pid = (((pkt[1] & 0x1f) as u16) << 8) | pkt[2] as u16;
            if pid == 0x1fff {
                continue;
            }
            let afc = (pkt[3] >> 4) & 3;
            let cc = pkt[3] & 0x0f;
            let has_payload = afc & 1 == 1;
            let discont = afc & 2 == 2 && pkt[4] > 0 && pkt[5] & 0x80 != 0;
            if has_payload {
                let jumped = self
                    .last_cc
                    .get(&pid)
                    .is_some_and(|prev| !discont && cc != *prev && cc != (prev + 1) & 0x0f);
                if jumped {
                    self.errors.push(now_s);
                }
                self.last_cc.insert(pid, cc);
            }
            if Some(pid) == self.audio_pid && pkt[1] & 0x40 != 0 {
                if let Some(last) = self.last_audio_at {
                    self.gaps.push((now_s, (now_s - last) * 1000.0));
                }
                self.last_audio_at = Some(now_s);
            }
        }
    }

    pub fn errors_per_min(&mut self, now_s: f64) -> u32 {
        self.errors.retain(|t| now_s - t <= 60.0);
        self.errors.len() as u32
    }

    pub fn max_gap_ms(&mut self, now_s: f64, window_s: f64) -> u32 {
        self.gaps.retain(|(t, _)| now_s - t <= window_s);
        self.gaps
            .iter()
            .map(|(_, g)| *g)
            .fold(0.0, f64::max)
            .round() as u32
    }
}

#[derive(Clone, Debug, Default)]
pub struct ByteRate {
    buckets: std::collections::VecDeque<(u64, u64)>,
}

impl ByteRate {
    pub fn add(&mut self, second: u64, bytes: u64) {
        match self.buckets.back_mut() {
            Some((s, b)) if *s == second => *b += bytes,
            _ => self.buckets.push_back((second, bytes)),
        }
        while self.buckets.len() > 10 {
            self.buckets.pop_front();
        }
    }

    pub fn peak_kb_s(&self) -> Option<u32> {
        self.buckets
            .iter()
            .map(|(_, b)| *b)
            .max()
            .map(|b| (b / 125) as u32)
    }

    pub fn mean_kb_s(&self) -> Option<u32> {
        if self.buckets.is_empty() {
            return None;
        }
        let first = self.buckets.front()?.0;
        let last = self.buckets.back()?.0;
        let total: u64 = self.buckets.iter().map(|(_, b)| *b).sum();
        Some((total / 125 / (last - first + 1)) as u32)
    }

    pub fn last_second_kb_s(&self, now_second: u64) -> Option<u32> {
        let want = now_second.checked_sub(1)?;
        if self.buckets.front()?.0 > want {
            return None;
        }
        let bytes = self
            .buckets
            .iter()
            .find(|(s, _)| *s == want)
            .map(|(_, b)| *b)
            .unwrap_or(0);
        Some((bytes / 125) as u32)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ts_packet(pid: u16, cc: u8, pusi: bool) -> [u8; 188] {
        let mut p = [0xffu8; 188];
        p[0] = 0x47;
        p[1] = ((pid >> 8) as u8 & 0x1f) | if pusi { 0x40 } else { 0 };
        p[2] = pid as u8;
        p[3] = 0x10 | (cc & 0x0f);
        p
    }

    #[test]
    fn the_last_full_second_is_read_and_a_quiet_second_is_zero() {
        let mut r = ByteRate::default();
        assert_eq!(r.last_second_kb_s(5), None);
        r.add(3, 250_000);
        r.add(4, 125_000);
        assert_eq!(r.last_second_kb_s(5), Some(1000));
        assert_eq!(r.last_second_kb_s(6), Some(0));
        assert_eq!(r.last_second_kb_s(3), None);
    }

    #[test]
    fn a_clean_stream_reports_no_errors() {
        let mut s = TsScan::default();
        for i in 0..40u8 {
            s.feed(i as f64 * 0.01, &ts_packet(0x100, i, false));
        }
        assert_eq!(s.errors_per_min(1.0), 0);
    }

    #[test]
    fn a_skipped_continuity_counter_is_one_error_and_ages_out() {
        let mut s = TsScan::default();
        s.feed(0.0, &ts_packet(0x100, 3, false));
        s.feed(0.1, &ts_packet(0x100, 4, false));
        s.feed(0.2, &ts_packet(0x100, 7, false));
        assert_eq!(s.errors_per_min(1.0), 1);
        assert_eq!(s.errors_per_min(61.0), 0);
    }

    #[test]
    fn the_largest_gap_between_audio_pes_starts_is_kept() {
        let mut s = TsScan {
            audio_pid: Some(0x101),
            ..Default::default()
        };
        s.feed(0.00, &ts_packet(0x101, 0, true));
        s.feed(0.03, &ts_packet(0x101, 1, true));
        s.feed(0.40, &ts_packet(0x101, 2, true));
        assert_eq!(s.max_gap_ms(0.5, 10.0), 370);
        assert_eq!(s.max_gap_ms(20.0, 10.0), 0);
    }

    #[test]
    fn bursts_show_as_a_peak_over_the_mean() {
        let mut r = ByteRate::default();
        for sec in 0..9 {
            r.add(sec, 125_000);
        }
        r.add(9, 1_250_000);
        assert_eq!(r.peak_kb_s(), Some(10_000));
        assert!(r.mean_kb_s().unwrap() < 2_500);
    }

    fn healthy() -> AudioHealth {
        AudioHealth {
            underruns: Some(0),
            buffer_ms: Some(180),
            drift_ms: Some(12),
            stream_errors_per_min: Some(0),
            max_audio_gap_ms: Some(40),
            source_burst_kb_s: Some(1500),
            source_mean_kb_s: Some(1450),
            runq_ms_per_s: Some(5),
            video_fps: Some(50.0),
            source_fps: Some(50.0),
            ..Default::default()
        }
    }

    #[test]
    fn healthy_numbers_give_a_healthy_verdict() {
        assert_eq!(healthy().verdict(), Verdict::Healthy);
    }

    #[test]
    fn underruns_with_cpu_wait_are_starved() {
        let h = AudioHealth {
            underruns: Some(3),
            runq_ms_per_s: Some(400),
            ..healthy()
        };
        assert_eq!(h.verdict(), Verdict::Starved);
    }

    #[test]
    fn underruns_without_cpu_wait_blame_the_sink() {
        let h = AudioHealth {
            underruns: Some(3),
            ..healthy()
        };
        assert_eq!(h.verdict(), Verdict::SinkUnderrun);
    }

    #[test]
    fn underruns_while_video_runs_under_the_source_rate_blame_pacing() {
        let h = AudioHealth {
            underruns: Some(3),
            video_fps: Some(31.0),
            ..healthy()
        };
        assert_eq!(h.verdict(), Verdict::VideoPacedSlow);
    }

    #[test]
    fn continuity_errors_and_audio_gaps_blame_the_stream() {
        let a = AudioHealth {
            stream_errors_per_min: Some(4),
            ..healthy()
        };
        let b = AudioHealth {
            max_audio_gap_ms: Some(900),
            ..healthy()
        };
        assert_eq!(a.verdict(), Verdict::StreamErrors);
        assert_eq!(b.verdict(), Verdict::StreamErrors);
    }

    #[test]
    fn bursts_with_a_thin_buffer_blame_the_source() {
        let h = AudioHealth {
            source_silence_ms: Some(400),
            buffer_ms: Some(180),
            ..healthy()
        };
        assert_eq!(h.verdict(), Verdict::BurstySource);
        let covered = AudioHealth {
            source_silence_ms: Some(120),
            ..healthy()
        };
        assert_eq!(covered.verdict(), Verdict::Healthy);
    }

    #[test]
    fn large_drift_is_reported() {
        let h = AudioHealth {
            drift_ms: Some(-150),
            ..healthy()
        };
        assert_eq!(h.verdict(), Verdict::Drift);
    }

    #[test]
    fn rows_are_plain_words() {
        let rows = healthy().rows();
        assert!(rows.contains(&("Audio underruns", "0".to_string())));
        assert!(rows.contains(&("Audio buffer", "180 ms".to_string())));
        assert!(rows.contains(&("A/V drift", "12 ms".to_string())));
        assert!(rows.contains(&("Stream errors", "0 per minute".to_string())));
    }

    #[test]
    fn the_trace_line_carries_the_verdict() {
        assert!(healthy().trace_line().ends_with("verdict=healthy"));
    }
}
