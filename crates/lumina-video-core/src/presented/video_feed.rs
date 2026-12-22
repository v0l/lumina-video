use std::collections::VecDeque;
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::Duration;

use crate::presented_pacing::{video_gate, DecodePacer, Gate, VIDEO_LEAD_US};
use hwmedia::{Chunk, Event, FlushId, PresentEvent, PresentedVideoDecoder, SubmitError};

use crate::metrics::feed::FeedMeter;

pub type SharedClock = Arc<dyn Fn() -> f64 + Send + Sync>;

pub struct FeedState {
    decoder: Arc<Mutex<Box<PresentedVideoDecoder>>>,
    waiting: VecDeque<Chunk>,
    pacer: DecodePacer,
    anchor: Option<(i64, f64)>,
    free_run: bool,
    in_hand: bool,
    generation: u64,
    frame_us: Option<i64>,
    skipping: bool,
    awaiting_key: bool,
    paused: bool,
    closed: bool,
    events: VecDeque<Event<PresentEvent>>,
    meter: FeedMeter,
    dropped: u64,
    error: Option<String>,
}

impl FeedState {
    pub fn new(decoder: Box<PresentedVideoDecoder>, frame_us: Option<i64>) -> FeedState {
        let mut meter = FeedMeter::default();
        meter.set_frame_interval_us(frame_us);
        FeedState {
            decoder: Arc::new(Mutex::new(decoder)),
            waiting: VecDeque::new(),
            pacer: DecodePacer::default(),
            anchor: None,
            free_run: false,
            in_hand: false,
            generation: 0,
            frame_us,
            skipping: false,
            awaiting_key: true,
            paused: false,
            closed: false,
            events: VecDeque::new(),
            meter,
            dropped: 0,
            error: None,
        }
    }

    pub fn set_free_run(&mut self, on: bool) {
        self.free_run = on;
    }

    fn retry_secs(&self) -> Option<f64> {
        self.free_run
            .then_some(self.frame_us)
            .flatten()
            .map(|us| us as f64 / 1e6)
    }

    pub fn push(&mut self, chunk: Chunk) {
        self.pacer.push(chunk.pts_us);
        self.waiting.push_back(chunk);
    }

    pub fn estimate(&self, now: f64) -> Option<i64> {
        let (c, at) = self.anchor?;
        if c >= i64::MAX / 4 {
            return Some(c);
        }
        Some(c + ((now - at) * 1e6) as i64)
    }

    pub fn set_clock(&mut self, now: f64, sample: Option<i64>) {
        let Some(sample) = sample else {
            self.anchor = None;
            return;
        };
        self.anchor = Some((sample, now));
    }

    fn decoder(&self) -> MutexGuard<'_, Box<PresentedVideoDecoder>> {
        self.decoder.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn poll_decoder(&mut self) {
        let polled: Vec<_> = {
            let mut decoder = self.decoder();
            std::iter::from_fn(|| decoder.poll()).collect()
        };
        self.note_events(polled);
    }

    fn note_events(&mut self, polled: Vec<Event<PresentEvent>>) {
        for e in polled {
            if let Event::Error(err) = &e {
                self.error = Some(err.to_string());
            }
            self.events.push_back(e);
        }
    }

    fn restart(&mut self) {
        self.generation += 1;
        self.waiting.clear();
        self.pacer.clear();
        self.skipping = false;
        self.awaiting_key = true;
        self.anchor = None;
        self.events.clear();
        self.error = None;
        self.meter.restart();
    }

    fn idle_poll_secs(&self) -> Option<f64> {
        if self.paused || self.error.is_some() {
            return None;
        }
        self.retry_secs()
    }

    fn take_free_run_chunk(&mut self) -> Option<Chunk> {
        if !self.free_run || self.paused || self.error.is_some() {
            return None;
        }
        loop {
            let chunk = self.waiting.pop_front()?;
            if self.awaiting_key && !chunk.key {
                self.pacer.release();
                continue;
            }
            self.in_hand = true;
            return Some(chunk);
        }
    }

    fn free_run_result(
        &mut self,
        now: f64,
        pts_us: i64,
        generation: u64,
        result: Result<(), SubmitError<Chunk>>,
        polled: Vec<Event<PresentEvent>>,
    ) -> Option<f64> {
        self.in_hand = false;
        if generation != self.generation {
            return Some(0.0);
        }
        self.note_events(polled);
        match result {
            Ok(()) => {
                self.awaiting_key = false;
                self.meter.sent(now, pts_us, None);
                self.pacer.release();
                Some(0.0)
            }
            Err(SubmitError::Full(chunk)) => {
                self.waiting.push_front(chunk);
                self.retry_secs()
            }
            Err(SubmitError::Failed(e, _)) => {
                self.error = Some(e.to_string());
                None
            }
        }
    }

    pub fn step(&mut self, now: f64) -> Option<f64> {
        self.poll_decoder();
        if self.paused || self.error.is_some() {
            return None;
        }
        loop {
            let front = self.waiting.front()?;
            let clock = self.estimate(now);
            let due = self.pacer.deadline().unwrap_or(front.pts_us);
            let gate = if self.free_run {
                Gate::Submit
            } else {
                video_gate(due, front.key, clock, self.skipping)
            };
            match gate {
                Gate::Wait => {
                    let c = clock?;
                    return Some((due - VIDEO_LEAD_US - c).max(0) as f64 / 1e6);
                }
                Gate::Drop => {
                    self.meter.dropped();
                    self.dropped += 1;
                    self.skipping = true;
                    self.waiting.pop_front();
                    self.pacer.release();
                }
                Gate::Submit => {
                    let chunk = self.waiting.pop_front()?;
                    if self.awaiting_key && !chunk.key {
                        self.pacer.release();
                        continue;
                    }
                    let submitted = self.decoder().submit(chunk);
                    match submitted {
                        Ok(()) => {
                            self.awaiting_key = false;
                            self.meter.sent(now, due, clock.filter(|_| !self.free_run));
                            self.skipping = false;
                            self.pacer.release();
                            self.poll_decoder();
                            if self.free_run {
                                return Some(0.0);
                            }
                        }
                        Err(SubmitError::Full(chunk)) => {
                            self.waiting.push_front(chunk);
                            self.poll_decoder();
                            return self.retry_secs();
                        }
                        Err(SubmitError::Failed(e, _)) => {
                            self.error = Some(e.to_string());
                            return None;
                        }
                    }
                }
            }
        }
    }
}

type Shared = Arc<(Mutex<FeedState>, Condvar)>;

pub struct VideoFeed {
    shared: Shared,
    clock: SharedClock,
    thread: Option<JoinHandle<()>>,
}

fn submit_unlocked(
    decoder: &Arc<Mutex<Box<PresentedVideoDecoder>>>,
    chunk: Chunk,
) -> (Result<(), SubmitError<Chunk>>, Vec<Event<PresentEvent>>) {
    let mut decoder = decoder.lock().unwrap_or_else(|e| e.into_inner());
    let result = decoder.submit(chunk);
    let polled = std::iter::from_fn(|| decoder.poll()).collect();
    (result, polled)
}

fn run(shared: Shared, clock: SharedClock) {
    let (lock, cv) = &*shared;
    let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
    loop {
        if st.closed {
            return;
        }
        let next = if st.free_run {
            match st.take_free_run_chunk() {
                None => {
                    st.poll_decoder();
                    st.idle_poll_secs()
                }
                Some(chunk) => {
                    let decoder = st.decoder.clone();
                    let pts_us = chunk.pts_us;
                    let generation = st.generation;
                    drop(st);
                    let (result, polled) = submit_unlocked(&decoder, chunk);
                    st = lock.lock().unwrap_or_else(|e| e.into_inner());
                    st.free_run_result(clock(), pts_us, generation, result, polled)
                }
            }
        } else {
            st.step(clock())
        };
        st = match next {
            Some(secs) => {
                cv.wait_timeout(st, Duration::from_secs_f64(secs))
                    .unwrap_or_else(|e| e.into_inner())
                    .0
            }
            None => cv.wait(st).unwrap_or_else(|e| e.into_inner()),
        };
    }
}

impl VideoFeed {
    pub fn spawn(
        decoder: Box<PresentedVideoDecoder>,
        frame_us: Option<i64>,
        clock: SharedClock,
        free_run: bool,
    ) -> VideoFeed {
        let mut state = FeedState::new(decoder, frame_us);
        state.set_free_run(free_run);
        let shared: Shared = Arc::new((Mutex::new(state), Condvar::new()));
        let s = shared.clone();
        let c = clock.clone();
        let thread = std::thread::Builder::new()
            .name("video-feed".into())
            .spawn(move || run(s, c))
            .ok();
        VideoFeed {
            shared,
            clock,
            thread,
        }
    }

    fn state(&self) -> MutexGuard<'_, FeedState> {
        self.shared.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn wake(&self) {
        self.shared.1.notify_all();
    }

    pub fn push(&self, chunk: Chunk) {
        let now = (self.clock)();
        let mut st = self.state();
        st.push(chunk);
        if !st.free_run {
            st.step(now);
        }
        drop(st);
        self.wake();
    }

    pub fn waiting(&self) -> usize {
        let st = self.state();
        st.waiting.len() + usize::from(st.in_hand)
    }

    pub fn set_clock(&self, sample: Option<i64>) {
        let now = (self.clock)();
        let mut st = self.state();
        st.set_clock(now, sample);
        if !st.free_run {
            st.step(now);
        }
        drop(st);
        self.wake();
    }

    pub fn set_paused(&self, on: bool) {
        let mut st = self.state();
        st.paused = on;
        let paused = st.decoder().set_paused(on);
        if let Err(e) = paused {
            st.error = Some(e.to_string());
        }
        drop(st);
        self.wake();
    }

    pub fn take_events(&self) -> Vec<Event<PresentEvent>> {
        let mut st = self.state();
        if st.events.is_empty() {
            if let Some(e) = st.error.take() {
                return vec![Event::Error(hwmedia::Error::invalid_state(e))];
            }
        }
        st.events.drain(..).collect()
    }

    pub fn flush(&self) -> Result<FlushId, String> {
        let id = self.state().decoder().flush().map_err(|e| e.to_string());
        self.wake();
        id
    }

    pub fn reset(&self) -> Result<(), String> {
        let decoder = {
            let mut st = self.state();
            st.restart();
            st.decoder.clone()
        };
        let reset = decoder
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .reset()
            .map_err(|e| e.to_string());
        self.wake();
        reset
    }

    pub fn with_decoder<R>(&self, f: impl FnOnce(&mut PresentedVideoDecoder) -> R) -> R {
        let decoder = self.state().decoder.clone();
        let mut decoder = decoder.lock().unwrap_or_else(|e| e.into_inner());
        f(decoder.as_mut())
    }

    pub fn dropped(&self) -> u64 {
        self.state().dropped
    }

    pub fn fill(&self, r: &mut crate::player_api::PipelineReading) {
        let st = self.state();
        st.meter.fill_sends(r);
        let f = r.feed.get_or_insert_with(Default::default);
        f.held_video = st.waiting.len();
        f.displayed_pts_us = st.decoder().displayed_pts_us();
    }

    pub fn close(&mut self) {
        {
            let mut st = self.state();
            st.closed = true;
            st.decoder().close();
        }
        self.wake();
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

impl Drop for VideoFeed {
    fn drop(&mut self) {
        self.close();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hwmedia::{Codec, PresentTarget, PresentedVideoDecoderConfig, VideoDecoderConfig};

    const FRAME_US: i64 = 41_708;

    fn decoder() -> Box<PresentedVideoDecoder> {
        use hwmedia::fake::{FakeBackend, Script};
        use hwmedia::{
            Capabilities, CodecCaps, Direction, Implementation, Media, OutputModes, PresentCaps,
            PresentTargetKind,
        };
        let mut caps = Capabilities::empty("fake tv");
        let mut v = CodecCaps::new(
            Media::Video,
            Direction::Decode,
            Codec::Hevc,
            Implementation::Hardware,
        );
        v.max_width = 3840;
        v.max_height = 2160;
        v.max_instances = 2;
        v.output = OutputModes::present_only(PresentCaps {
            targets: vec![PresentTargetKind::Layer],
            clocks: vec![hwmedia::ClockOwner::Platform],
        });
        caps.entries.push(v);
        FakeBackend::shared(Script::new(caps))
            .open_presented_video_decoder(PresentedVideoDecoderConfig {
                decoder: VideoDecoderConfig {
                    codec: Codec::Hevc,
                    width: 3840,
                    height: 1604,
                    ..Default::default()
                },
                target: PresentTarget::Layer {
                    window: Some("w".into()),
                    x: 0,
                    y: 0,
                    width: 1920,
                    height: 802,
                },
                clock: hwmedia::ClockOwner::Platform,
            })
            .unwrap()
    }

    fn b_frame_order(gops: i64) -> Vec<(i64, bool)> {
        let mut out = Vec::new();
        for g in 0..gops {
            let base = g * 8 * FRAME_US;
            for (k, slot) in [0i64, 4, 2, 1, 3, 7, 6, 5].iter().enumerate() {
                out.push((base + slot * FRAME_US, k == 0));
            }
        }
        out
    }

    #[test]
    fn b_frames_in_decode_order_go_out_one_frame_apart_against_a_steady_clock() {
        let mut st = FeedState::new(decoder(), None);
        for (pts, key) in b_frame_order(6) {
            st.push(Chunk::new(vec![0; 64], pts, key));
        }
        let mut now = 0.0f64;
        let mut clock_us = 0i64;
        while now < 1.8 {
            if (now * 1000.0) as i64 % 33 == 0 {
                st.set_clock(now, Some(clock_us));
            }
            st.step(now);
            now += 0.001;
            clock_us += 1000;
        }
        let mut r = crate::player_api::PipelineReading::default();
        st.meter.fill_sends(&mut r);
        let f = r.feed.clone().unwrap();
        let gap = f.send_gap_ms.unwrap();
        assert_eq!(r.dropped_frames, Some(0), "{r:?}");
        assert!(f.sent >= 40, "{f:?}");
        assert!(
            (gap.median_ms - 41.7).abs() < 1.5 && gap.p99_ms < 45.0,
            "{gap:?}"
        );
        assert_eq!(f.frame_interval_ms.map(|v| v.round()), Some(42.0));
    }

    #[test]
    fn a_live_join_in_the_middle_of_a_gop_waits_for_the_first_key_chunk() {
        let mut st = FeedState::new(decoder(), Some(FRAME_US));
        for (i, pts) in (0..12i64).map(|i| i * FRAME_US).enumerate() {
            st.push(Chunk::new(vec![0; 64], pts, i == 5));
        }
        st.set_clock(0.0, Some(0));
        let mut now = 0.0f64;
        let mut clock_us = 0i64;
        while now < 0.6 {
            st.set_clock(now, Some(clock_us));
            st.step(now);
            now += 0.001;
            clock_us += 1000;
        }
        assert!(st.error.is_none(), "{:?}", st.error);
        let mut r = crate::player_api::PipelineReading::default();
        st.meter.fill_sends(&mut r);
        assert_eq!(r.feed.unwrap().sent, 7);
    }

    #[test]
    fn a_platform_clocked_feed_hands_over_chunks_without_an_app_clock_or_the_state_lock() {
        let sent = |st: &FeedState| {
            let mut r = crate::player_api::PipelineReading::default();
            st.meter.fill_sends(&mut r);
            (r.feed.map(|f| f.sent).unwrap_or(0), r.late_frames)
        };
        let chunks = || (0..5i64).map(|i| Chunk::new(vec![0; 64], i * FRAME_US, i == 0));

        let mut gated = FeedState::new(decoder(), Some(FRAME_US));
        chunks().for_each(|c| gated.push(c));
        assert_eq!(gated.step(0.0), None);
        assert_eq!(sent(&gated).0, 0, "the app paced feed waits for its clock");
        assert!(gated.take_free_run_chunk().is_none());

        let mut free = FeedState::new(decoder(), Some(FRAME_US));
        free.set_free_run(true);
        chunks().for_each(|c| free.push(c));
        for n in 1..=5u64 {
            let chunk = free.take_free_run_chunk().expect("a waiting chunk");
            assert!(free.in_hand, "a chunk on its way still counts as waiting");
            let pts_us = chunk.pts_us;
            let handle = free.decoder.clone();
            let (result, polled) = submit_unlocked(&handle, chunk);
            assert_eq!(
                free.free_run_result(0.0, pts_us, 0, result, polled),
                Some(0.0)
            );
            assert_eq!(sent(&free).0, n);
        }
        assert!(free.take_free_run_chunk().is_none());
        assert_eq!(sent(&free), (5, Some(0)));
    }

    #[test]
    fn a_chunk_that_was_on_its_way_during_a_seek_is_not_put_back_or_counted() {
        let mut free = FeedState::new(decoder(), Some(FRAME_US));
        free.set_free_run(true);
        free.push(Chunk::new(vec![0; 64], 5_000_000, true));
        let stale = free.take_free_run_chunk().unwrap();
        let before_seek = free.generation;
        free.restart();
        free.push(Chunk::new(vec![0; 64], 90_000_000, true));
        let wait = free.free_run_result(
            0.0,
            stale.pts_us,
            before_seek,
            Err(SubmitError::Full(stale)),
            vec![Event::Output(PresentEvent::Ended)],
        );
        assert_eq!(wait, Some(0.0));
        assert_eq!(free.waiting.len(), 1);
        assert_eq!(free.waiting.front().unwrap().pts_us, 90_000_000);
        assert!(
            free.events.is_empty(),
            "an end from before the seek must not end the new play"
        );
        assert!(!free.in_hand);
    }

    #[test]
    fn an_idle_platform_clocked_feed_keeps_polling_so_the_end_of_the_stream_is_seen() {
        let mut free = FeedState::new(decoder(), Some(FRAME_US));
        free.set_free_run(true);
        assert!(free.take_free_run_chunk().is_none());
        assert_eq!(
            free.idle_poll_secs(),
            Some(FRAME_US as f64 / 1e6),
            "with nothing to send the feed still wakes once a frame"
        );
        free.paused = true;
        assert_eq!(free.idle_poll_secs(), None);
    }

    #[test]
    fn a_platform_that_is_full_gets_the_same_chunk_again_one_frame_later() {
        let mut free = FeedState::new(decoder(), Some(FRAME_US));
        free.set_free_run(true);
        free.push(Chunk::new(vec![0; 64], 0, true));
        let chunk = free.take_free_run_chunk().unwrap();
        let wait = free.free_run_result(0.0, 0, 0, Err(SubmitError::Full(chunk)), Vec::new());
        assert_eq!(wait, Some(FRAME_US as f64 / 1e6));
        assert_eq!(free.waiting.len(), 1);
        assert!(!free.in_hand);
        assert!(free.awaiting_key, "the key chunk is still to be sent");
    }

    #[test]
    fn the_clock_is_the_media_clock_sample_extrapolated_by_the_wall_between_polls() {
        let mut st = FeedState::new(decoder(), Some(FRAME_US));
        st.set_clock(0.0, Some(0));
        assert!((st.estimate(0.033).unwrap() - 33_000).abs() <= 1);
        st.set_clock(0.033, Some(20_000));
        assert_eq!(st.estimate(0.033), Some(20_000));
        assert!((st.estimate(0.043).unwrap() - 30_000).abs() <= 1);
        st.set_clock(0.040, Some(500_000));
        assert_eq!(st.estimate(0.040), Some(500_000));
        st.set_clock(0.050, None);
        assert_eq!(st.estimate(0.050), None);
    }
}
