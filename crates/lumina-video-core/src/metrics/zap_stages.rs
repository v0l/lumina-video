use std::time::{Duration, Instant};

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct StreamMarks {
    pub first_bytes: Option<Instant>,
    pub pat: Option<Instant>,
    pub pmt: Option<Instant>,
    pub key_frame: Option<Instant>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct ZapStages {
    pub started: Option<Instant>,
    pub resolved: Option<Instant>,
    pub opened: Option<Instant>,
    pub first_frame: Option<Instant>,
    pub marks: StreamMarks,
    pub restarts: u32,
}

#[derive(Clone, Debug, PartialEq)]
pub struct StageRow {
    pub name: &'static str,
    pub ms: u32,
}

fn ms_between(a: Instant, b: Instant) -> u32 {
    b.saturating_duration_since(a).as_millis().min(60_000) as u32
}

impl ZapStages {
    pub fn begin(at: Instant) -> ZapStages {
        ZapStages {
            started: Some(at),
            ..ZapStages::default()
        }
    }

    pub fn note_resolved(&mut self, at: Instant) {
        self.resolved.get_or_insert(at);
    }

    pub fn note_opened(&mut self, at: Instant) {
        self.opened.get_or_insert(at);
    }

    pub fn note_first_frame(&mut self, at: Instant) {
        self.first_frame.get_or_insert(at);
    }

    pub fn note_marks(&mut self, marks: StreamMarks) {
        self.marks = marks;
    }

    pub fn note_restart(&mut self) {
        self.restarts += 1;
    }

    pub fn rows(&self) -> Vec<StageRow> {
        let Some(start) = self.started else {
            return Vec::new();
        };
        let mut marks: Vec<(&'static str, Instant)> = [
            ("Tune and stream lookup", self.resolved),
            ("Tuner lock and first bytes", self.marks.first_bytes),
            ("PAT wait", self.marks.pat),
            ("PMT wait", self.marks.pmt),
            ("First key frame", self.marks.key_frame),
            ("Decoder open", self.opened),
            ("First picture", self.first_frame),
        ]
        .into_iter()
        .filter_map(|(n, t)| t.filter(|t| *t >= start).map(|t| (n, t)))
        .collect();
        marks.sort_by_key(|(_, t)| *t);
        let mut last = start;
        marks
            .into_iter()
            .map(|(name, at)| {
                let row = StageRow {
                    name,
                    ms: ms_between(last, at),
                };
                last = at;
                row
            })
            .collect()
    }

    pub fn total(&self) -> Option<Duration> {
        Some(self.first_frame?.saturating_duration_since(self.started?))
    }

    pub fn total_ms(&self) -> Option<u32> {
        self.total().map(|d| d.as_millis().min(60_000) as u32)
    }

    pub fn summary(&self) -> String {
        let mut parts: Vec<String> = self
            .rows()
            .iter()
            .map(|r| format!("{} {} ms", r.name.to_lowercase(), r.ms))
            .collect();
        if self.restarts > 0 {
            parts.push(format!("decoder restarted {} times", self.restarts));
        }
        parts.join(", ")
    }

    pub fn log_line(&self) -> String {
        format!(
            "zap stages: {} (total {} ms)",
            self.summary(),
            self.total().map(|d| d.as_millis()).unwrap_or(0)
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(t0: Instant, ms: u64) -> Instant {
        t0 + Duration::from_millis(ms)
    }

    #[test]
    fn each_stage_is_the_gap_to_the_one_before() {
        let t0 = Instant::now();
        let mut z = ZapStages::begin(t0);
        z.note_resolved(at(t0, 400));
        z.note_opened(at(t0, 1900));
        z.note_first_frame(at(t0, 2860));
        let ms: Vec<u32> = z.rows().iter().map(|r| r.ms).collect();
        assert_eq!(ms, vec![400, 1500, 960]);
        assert_eq!(z.total(), Some(Duration::from_millis(2860)));
        assert!(
            z.log_line().contains("decoder open 1500 ms"),
            "{}",
            z.log_line()
        );
    }

    #[test]
    fn the_stream_marks_split_the_wait_into_lock_pat_pmt_and_key_frame() {
        let t0 = Instant::now();
        let mut z = ZapStages::begin(t0);
        z.note_resolved(at(t0, 100));
        z.note_marks(StreamMarks {
            first_bytes: Some(at(t0, 600)),
            pat: Some(at(t0, 700)),
            pmt: Some(at(t0, 900)),
            key_frame: Some(at(t0, 1500)),
        });
        z.note_opened(at(t0, 1200));
        z.note_first_frame(at(t0, 1700));
        let rows = z.rows();
        let names: Vec<_> = rows.iter().map(|r| r.name).collect();
        assert_eq!(
            names,
            vec![
                "Tune and stream lookup",
                "Tuner lock and first bytes",
                "PAT wait",
                "PMT wait",
                "Decoder open",
                "First key frame",
                "First picture",
            ]
        );
        let ms: Vec<u32> = rows.iter().map(|r| r.ms).collect();
        assert_eq!(ms, vec![100, 500, 100, 200, 300, 300, 200]);
    }

    #[test]
    fn a_stage_not_reached_yet_is_left_out() {
        let t0 = Instant::now();
        let mut z = ZapStages::begin(t0);
        z.note_resolved(at(t0, 300));
        assert_eq!(z.rows().len(), 1);
        assert_eq!(z.total(), None);
    }

    #[test]
    fn restarts_show_in_the_summary() {
        let t0 = Instant::now();
        let mut z = ZapStages::begin(t0);
        z.note_resolved(t0);
        z.note_restart();
        assert!(z.summary().contains("restarted 1 times"));
    }
}
