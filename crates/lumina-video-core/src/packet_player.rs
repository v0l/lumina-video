use std::collections::VecDeque;
use std::time::Duration;

use crate::media_backend::{ContainerInfo, Demuxer, Packet};
use crate::media_clock::{DeviceReading, MediaClock};
use crate::packet_audio::PacketAudio;
pub use crate::read_ahead::PACKETS_PER_POLL;
use crate::read_ahead::{ReadAhead, ReadAheadFill};

pub const SINK_BACKLOG_WINDOW: Duration = Duration::from_secs(1);
pub const SINK_BACKLOG_FLOOR: usize = 32;

pub fn sink_backlog_limit(frame_rate: Option<f32>) -> usize {
    let fps = frame_rate
        .filter(|f| f.is_finite() && *f > 0.0)
        .unwrap_or(60.0);
    ((fps * SINK_BACKLOG_WINDOW.as_secs_f32()).ceil() as usize).max(SINK_BACKLOG_FLOOR)
}
pub const DRAINED_US: i64 = i64::MAX / 2;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Offer {
    Taken { pts_us: i64 },
    Busy,
    Skipped,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SinkEvent {
    Started,
    FirstPresented { pts_us: i64 },
    Ended,
}

#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct PollCost {
    pub total: Duration,
    pub pump: Duration,
    pub audio_decode: Duration,
    pub audio_packets: u32,
    pub video_packets: u32,
}

pub trait PacketSink {
    fn stream(&self) -> usize;
    fn offer(&mut self, packet: &Packet) -> Result<Offer, String>;
    fn backlog(&self) -> usize {
        0
    }
    fn set_clock(&mut self, clock_us: Option<i64>);
    fn set_paused(&mut self, paused: bool);
    fn finish(&mut self) -> Result<(), String>;
    fn reset(&mut self) -> Result<(), String>;
    fn poll(&mut self) -> Result<Vec<SinkEvent>, String>;
    fn close(&mut self);
}

#[derive(Debug, Clone, PartialEq)]
pub enum PacketEvent {
    Position(f64),
    Note(String),
    Buffering(bool),
    Refilling(u8),
    Ended,
}

pub const PLAYLIST_PUBLISH_LATEST_TARGETS: f64 = 1.5;
pub const PLAYLIST_RELOAD_WAIT_TARGETS: f64 = 1.0;

pub fn stall_bound(target_duration_secs: Option<f64>) -> Option<Duration> {
    target_duration_secs
        .filter(|t| t.is_finite() && *t > 0.0)
        .map(|t| {
            Duration::from_secs_f64(
                t * (PLAYLIST_PUBLISH_LATEST_TARGETS + PLAYLIST_RELOAD_WAIT_TARGETS),
            )
        })
}

#[derive(Debug, PartialEq)]
pub enum StallVerdict {
    Flowing,
    Waiting,
    Buffering(String),
    Failed(String),
}

#[derive(Debug)]
pub struct StallWatch {
    spec_bound: Option<Duration>,
    last_packet: Duration,
    last_pts_us: Option<i64>,
    packets: u64,
    frame: Duration,
    buffering: bool,
    changed: Option<Duration>,
    resumed: bool,
}

impl StallWatch {
    pub fn new(now: Duration) -> StallWatch {
        StallWatch {
            spec_bound: None,
            last_packet: now,
            last_pts_us: None,
            packets: 0,
            frame: Duration::ZERO,
            buffering: false,
            changed: None,
            resumed: false,
        }
    }

    pub fn set_target_duration(&mut self, target_duration_secs: Option<f64>) {
        self.spec_bound = stall_bound(target_duration_secs);
    }

    pub fn set_frame_interval(&mut self, frame: Duration) {
        self.frame = frame;
    }

    fn settled(&self, now: Duration) -> bool {
        self.changed
            .is_none_or(|at| now.saturating_sub(at) >= self.frame)
    }

    pub fn bound(&self) -> Option<Duration> {
        self.spec_bound
    }

    pub fn hold(&mut self, now: Duration) {
        self.last_packet = now;
    }

    pub fn restart(&mut self, now: Duration) {
        *self = StallWatch {
            spec_bound: self.spec_bound,
            frame: self.frame,
            buffering: self.buffering,
            changed: self.changed,
            ..StallWatch::new(now)
        };
    }

    pub fn packet(&mut self, now: Duration, pts_us: Option<i64>) -> bool {
        self.last_packet = now;
        self.last_pts_us = pts_us.or(self.last_pts_us);
        self.packets += 1;
        self.resumed = self.buffering;
        self.recovered(now)
    }

    pub fn recovered(&mut self, now: Duration) -> bool {
        if now.saturating_sub(self.last_packet) > self.frame {
            self.resumed = false;
        }
        if !self.resumed || !self.settled(now) {
            return false;
        }
        self.resumed = false;
        self.buffering = false;
        self.changed = Some(now);
        true
    }

    fn describe(&self, now: Duration, position_secs: f64, buffered_ms: u64) -> String {
        let last = self
            .last_pts_us
            .map(|us| format!("{:.1} s", secs_of(us)))
            .unwrap_or_else(|| "unknown".into());
        let bound = self
            .bound()
            .map(|b| format!("{:.1} s", b.as_secs_f64()))
            .unwrap_or_else(|| "none, the reader's own timeout ends a dead source".into());
        format!(
            "no packet from the container for {} ms ({} read so far, last packet at media time {last}, position {:.1} s, {buffered_ms} ms still buffered, bound {bound})",
            now.saturating_sub(self.last_packet).as_millis(),
            self.packets,
            position_secs,
        )
    }

    pub fn starved(&mut self, now: Duration, position_secs: f64, buffered_ms: u64) -> StallVerdict {
        if self.packets == 0 {
            return StallVerdict::Flowing;
        }
        let idle = now.saturating_sub(self.last_packet);
        if self.buffering && self.bound().is_some_and(|b| idle >= b) {
            return StallVerdict::Failed(format!(
                "the stream stalled: {}",
                self.describe(now, position_secs, buffered_ms)
            ));
        }
        if self.buffering {
            return StallVerdict::Waiting;
        }
        if buffered_ms == 0 && idle > self.frame && self.settled(now) {
            self.buffering = true;
            self.changed = Some(now);
            return StallVerdict::Buffering(self.describe(now, position_secs, buffered_ms));
        }
        StallVerdict::Flowing
    }
}

pub const SILENCE_AFTER: Duration = Duration::from_secs(1);

#[derive(Debug, Clone, Copy, Default)]
pub struct SilenceReading {
    pub fill: usize,
    pub packets_pushed: u64,
    pub written: u64,
    pub read: u64,
}

#[derive(Debug, Default)]
pub struct SilenceWatch {
    since: Option<(Duration, SilenceReading)>,
    reported: bool,
}

impl SilenceWatch {
    pub fn observe(&mut self, now: Duration, r: SilenceReading) -> Option<String> {
        if r.fill > 0 {
            self.since = None;
            self.reported = false;
            return None;
        }
        let (start, at_start) = *self.since.get_or_insert((now, r));
        if self.reported || now.saturating_sub(start) < SILENCE_AFTER {
            return None;
        }
        self.reported = true;
        let reason = if r.packets_pushed == at_start.packets_pushed {
            "no audio packets were read from the container"
        } else if r.written == at_start.written {
            "the audio decoder produced no samples from the packets it was given"
        } else {
            "the sink drained everything the decoder wrote"
        };
        Some(format!(
            "audio ring empty for {} ms while the sink is open: {reason}",
            now.saturating_sub(start).as_millis()
        ))
    }
}

pub struct PacketPlayer<S: PacketSink> {
    demux: ReadAhead,
    info: ContainerInfo,
    origin: Duration,
    sink: Option<S>,
    audio: Option<PacketAudio>,
    audio_stream: Option<usize>,
    audio_time_base: (i32, i32),
    audio_started: bool,
    held: Option<Packet>,
    video_queue: VecDeque<Packet>,
    backlog_limit: usize,
    clock_noted: bool,
    silence: SilenceWatch,
    stall: StallWatch,
    audio_packets: u64,
    arrivals_seen: u64,
    refill_percent: u8,
    last_audio_us: Option<i64>,
    started_at: std::time::Instant,
    demux_done: bool,
    first_presented: bool,
    video_ended: bool,
    audio_ended: bool,
    position_us: i64,
    clock: MediaClock,
    poll_cost: PollCost,
    wall0: std::time::Instant,
    paused: bool,
    finished: bool,
    events: VecDeque<PacketEvent>,
}

fn secs_of(us: i64) -> f64 {
    us as f64 / 1_000_000.0
}

fn active_streams(
    info: &ContainerInfo,
    can_seek: bool,
    video: Option<usize>,
    audio: Option<usize>,
) -> Vec<usize> {
    let mut active: Vec<usize> = video.into_iter().chain(audio).collect();
    if !can_seek && audio.is_some() {
        let others = info
            .streams_of(crate::media_backend::StreamKind::Audio)
            .map(|s| s.index)
            .filter(|i| Some(*i) != audio);
        active.extend(others);
    }
    active
}

fn packet_us(packet: &Packet, time_base: (i32, i32), origin: Duration) -> Option<i64> {
    let ticks = packet.pts.or(packet.dts)?;
    crate::media_backend::ticks_to_us(ticks, time_base).map(|us| us - origin.as_micros() as i64)
}

impl<S: PacketSink> PacketPlayer<S> {
    pub fn new(
        mut inner: Box<dyn Demuxer>,
        start_secs: u32,
        sink: Option<S>,
        audio: Option<(usize, PacketAudio)>,
    ) -> PacketPlayer<S> {
        let info = inner.info().clone();
        let origin = info.origin();
        let audio_stream = audio.as_ref().map(|a| a.0);
        let active = active_streams(
            &info,
            inner.can_seek(),
            sink.as_ref().map(|s| s.stream()),
            audio_stream,
        );
        let _ = inner.set_active_streams(&active);
        let mut audio = audio;
        let mut start_us = 0;
        let mut events = VecDeque::new();
        if start_secs > 0 {
            match inner.seek(origin + Duration::from_secs(u64::from(start_secs))) {
                Ok(()) => start_us = i64::from(start_secs) * 1_000_000,
                Err(e) => events.push_back(PacketEvent::Note(format!(
                    "start at {start_secs} s refused, playing from 0: {e}"
                ))),
            }
        }
        if let Some((_, a)) = audio.as_mut() {
            a.set_origin(origin);
            a.expect_start(Some(origin + Duration::from_micros(start_us as u64)));
        }
        let audio_time_base = audio_stream
            .and_then(|i| info.streams.get(i))
            .map(|s| s.time_base)
            .unwrap_or((1, 1));
        let backlog_limit = sink_backlog_limit(
            info.best(crate::media_backend::StreamKind::Video)
                .and_then(|v| v.frame_rate),
        );
        let mut stall = StallWatch::new(Duration::ZERO);
        if let Some(fps) = info
            .best(crate::media_backend::StreamKind::Video)
            .and_then(|v| v.frame_rate)
            .filter(|f| f.is_finite() && *f > 0.0)
        {
            stall.set_frame_interval(Duration::from_secs_f32(1.0 / fps));
        }
        PacketPlayer {
            demux: ReadAhead::spawn(inner),
            info,
            origin,
            video_ended: sink.is_none(),
            first_presented: sink.is_none(),
            audio_ended: audio.is_none(),
            sink,
            audio: audio.map(|a| a.1),
            audio_stream,
            audio_time_base,
            audio_started: false,
            held: None,
            video_queue: VecDeque::new(),
            backlog_limit,
            clock_noted: false,
            silence: SilenceWatch::default(),
            stall,
            audio_packets: 0,
            arrivals_seen: 0,
            refill_percent: 0,
            last_audio_us: None,
            started_at: std::time::Instant::now(),
            demux_done: false,
            position_us: start_us,
            clock: MediaClock::new(),
            poll_cost: PollCost::default(),
            wall0: std::time::Instant::now(),
            paused: false,
            finished: false,
            events,
        }
    }

    #[cfg(all(
        test,
        any(
            target_os = "macos",
            target_os = "android",
            target_os = "windows",
            all(target_os = "linux", feature = "device-audio")
        )
    ))]
    fn wait_for_audio_decode(&self) {
        let until = std::time::Instant::now() + Duration::from_secs(5);
        while self.audio.as_ref().is_some_and(|a| !a.is_idle()) {
            assert!(std::time::Instant::now() < until, "audio decode stalled");
            std::thread::yield_now();
        }
    }

    pub fn set_stall_target_duration(&mut self, target_duration_secs: Option<f64>) {
        self.stall.set_target_duration(target_duration_secs);
    }

    pub fn last_poll_cost(&self) -> PollCost {
        self.poll_cost
    }

    pub fn info(&self) -> &ContainerInfo {
        &self.info
    }

    pub fn sink(&self) -> Option<&S> {
        self.sink.as_ref()
    }

    pub fn sink_mut(&mut self) -> Option<&mut S> {
        self.sink.as_mut()
    }

    pub fn audio(&self) -> Option<&PacketAudio> {
        self.audio.as_ref()
    }

    pub fn fill(&self) -> ReadAheadFill {
        self.demux.fill()
    }

    pub fn is_finished(&self) -> bool {
        self.finished
    }

    pub fn is_paused(&self) -> bool {
        self.paused
    }

    pub fn position_secs(&self) -> f64 {
        secs_of(self.position_us)
    }

    pub fn duration_secs(&self) -> f64 {
        self.info.duration.map(|d| d.as_secs_f64()).unwrap_or(0.0)
    }

    fn device_reading(&self) -> Option<DeviceReading> {
        let audio = self.audio.as_ref()?;
        if !audio.clock_ready() {
            return None;
        }
        let reading = audio.handle().consumed_reading()?;
        Some(DeviceReading {
            position: reading.position.saturating_sub(self.origin),
            drained: false,
        })
    }

    pub fn media_clock_us(&mut self) -> Option<i64> {
        if self.audio.as_ref().is_some_and(|a| a.is_drained()) {
            return Some(DRAINED_US);
        }
        let wall = self.wall0.elapsed();
        let device = self.device_reading();
        self.clock.observe(wall, device);
        self.clock.now(wall, device).map(|t| t.as_micros() as i64)
    }

    fn share_clock(&mut self) {
        let clock = self.media_clock_us();
        if !self.clock_noted {
            if let Some(c) = clock.filter(|c| *c < DRAINED_US) {
                self.clock_noted = true;
                let base = self
                    .audio
                    .as_ref()
                    .and_then(|a| a.handle().audio_base_pts());
                self.events.push_back(PacketEvent::Note(format!(
                    "audio clock ready at {c} us: origin {} us, audio base {:?}, last video position {} us",
                    self.origin.as_micros(),
                    base,
                    self.position_us
                )));
            }
        }
        if let Some(sink) = self.sink.as_mut() {
            sink.set_clock(clock);
        }
        if let Some(c) = clock.filter(|c| *c < DRAINED_US) {
            self.position_us = c;
        }
    }

    fn video_taken(&mut self, pts_us: i64) {
        if self.audio.is_some() {
            return;
        }
        self.clock.anchor_at_first_frame(
            self.wall0.elapsed(),
            Duration::from_micros(pts_us.max(0) as u64),
        );
        self.position_us = pts_us;
    }

    fn route(&mut self, packet: Packet) -> Result<Option<Packet>, String> {
        if Some(packet.stream) == self.audio_stream {
            let Some(audio) = self.audio.as_mut() else {
                return Ok(None);
            };
            if !audio.has_room() {
                return Ok(Some(packet));
            }
            let began = std::time::Instant::now();
            let at = packet_us(&packet, self.audio_time_base, self.origin);
            audio.push(packet).map_err(|e| e.to_string())?;
            self.poll_cost.audio_decode += began.elapsed();
            self.poll_cost.audio_packets += 1;
            self.audio_packets += 1;
            if !self.audio_started {
                self.audio_started = true;
                audio.start();
            }
            if self.device_reading().is_some() {
                self.last_audio_us = at.or(self.last_audio_us);
            } else if self.sink.is_none() {
                if let Some(p) = at {
                    self.position_us = p;
                }
            }
            return Ok(None);
        }
        let Some(sink) = self.sink.as_mut() else {
            return Ok(None);
        };
        if packet.stream != sink.stream() {
            return Ok(None);
        }
        if !self.video_queue.is_empty() || sink.backlog() > self.backlog_limit {
            self.video_queue.push_back(packet);
            return Ok(None);
        }
        match sink.offer(&packet)? {
            Offer::Taken { pts_us } => {
                self.poll_cost.video_packets += 1;
                self.video_taken(pts_us);
                Ok(None)
            }
            Offer::Busy => Ok(Some(packet)),
            Offer::Skipped => Ok(None),
        }
    }

    fn end_of_stream(&mut self) -> Result<(), String> {
        self.demux_done = true;
        if self.stall.buffering {
            self.stall.buffering = false;
            self.note_flowing();
        }
        if let Some(sink) = self.sink.as_mut() {
            sink.finish()?;
        }
        if let Some(audio) = self.audio.as_mut() {
            audio.finish().map_err(|e| e.to_string())?;
        }
        Ok(())
    }

    fn flush_video_queue(&mut self) -> Result<(), String> {
        while let Some(packet) = self.video_queue.front() {
            let Some(sink) = self.sink.as_mut() else {
                break;
            };
            if sink.backlog() > self.backlog_limit {
                break;
            }
            match sink.offer(packet)? {
                Offer::Taken { pts_us } => {
                    self.video_taken(pts_us);
                    self.video_queue.pop_front();
                }
                Offer::Skipped => {
                    self.video_queue.pop_front();
                }
                Offer::Busy => break,
            }
        }
        Ok(())
    }

    fn pump(&mut self) -> Result<(), String> {
        if self.paused {
            self.stall.hold(self.started_at.elapsed());
            return Ok(());
        }
        if self.stall.recovered(self.started_at.elapsed()) {
            self.note_flowing();
        }
        self.share_clock();
        self.flush_video_queue()?;
        if let Some(a) = self.audio.as_mut() {
            a.service();
        }
        if self.refill()? {
            return Ok(());
        }
        for _ in 0..PACKETS_PER_POLL {
            if self.demux_done || self.video_queue.len() > self.backlog_limit {
                self.stall.hold(self.started_at.elapsed());
                break;
            }
            let next = match self.held.take() {
                Some(p) => p,
                None => match self.demux.try_read() {
                    None => {
                        self.watch_stall()?;
                        break;
                    }
                    Some(Err(e)) => return Err(e.to_string()),
                    Some(Ok(None)) => {
                        self.end_of_stream()?;
                        break;
                    }
                    Some(Ok(Some(p))) => {
                        self.stall_packet(&p);
                        p
                    }
                },
            };
            if let Some(back) = self.route(next)? {
                self.stall.hold(self.started_at.elapsed());
                self.held = Some(back);
                break;
            }
        }
        self.share_clock();
        Ok(())
    }

    fn refill(&mut self) -> Result<bool, String> {
        let Some(percent) = self.demux.refill() else {
            self.refill_percent = 0;
            return Ok(false);
        };
        if percent > self.refill_percent {
            self.refill_percent = percent;
            self.events.push_back(PacketEvent::Refilling(percent));
        }
        let arrivals = self.demux.arrivals();
        if arrivals != self.arrivals_seen {
            self.arrivals_seen = arrivals;
            self.stall.hold(self.started_at.elapsed());
        } else {
            self.watch_stall()?;
        }
        Ok(true)
    }

    fn stall_packet(&mut self, packet: &Packet) {
        let at = packet_us(packet, self.packet_time_base(packet.stream), self.origin);
        if self.stall.frame.is_zero() {
            let us = crate::media_backend::ticks_to_us(
                packet.duration,
                self.packet_time_base(packet.stream),
            );
            self.stall
                .set_frame_interval(Duration::from_micros(us.unwrap_or(0).max(0) as u64));
        }
        if self.stall.packet(self.started_at.elapsed(), at) {
            self.note_flowing();
        }
    }

    fn note_flowing(&mut self) {
        self.events.push_back(PacketEvent::Buffering(false));
        self.events
            .push_back(PacketEvent::Note("stream data is flowing again".into()));
    }

    fn buffered_ms(&self) -> u64 {
        let video_empty = self.video_queue.is_empty()
            && self.held.is_none()
            && self.sink.as_ref().is_none_or(|s| s.backlog() == 0);
        let audio_samples = self.audio.as_ref().map_or(0, |a| a.fill_level());
        let audio_ms = audio_samples as u64 * 1000
            / (u64::from(crate::packet_audio::OUTPUT_RATE)
                * u64::from(crate::packet_audio::OUTPUT_CHANNELS));
        let audio_ms = audio_ms
            + self
                .audio
                .as_ref()
                .map_or(0, |a| a.queued().as_millis() as u64);
        if audio_ms > 0 {
            return audio_ms;
        }
        if self.audio.is_some() || video_empty {
            0
        } else {
            let fps = self
                .info
                .best(crate::media_backend::StreamKind::Video)
                .and_then(|v| v.frame_rate)
                .filter(|f| f.is_finite() && *f > 0.0);
            let frames = self.video_queue.len() + self.sink.as_ref().map_or(0, |s| s.backlog());
            fps.map_or(1, |f| ((frames as f32 / f) * 1000.0).ceil() as u64)
                .max(1)
        }
    }

    fn packet_time_base(&self, stream: usize) -> (i32, i32) {
        self.info
            .streams
            .get(stream)
            .map(|s| s.time_base)
            .unwrap_or((1, 1))
    }

    fn watch_stall(&mut self) -> Result<(), String> {
        let position = secs_of(self.position_us);
        let buffered = self.buffered_ms();
        match self
            .stall
            .starved(self.started_at.elapsed(), position, buffered)
        {
            StallVerdict::Flowing | StallVerdict::Waiting => Ok(()),
            StallVerdict::Buffering(why) => {
                self.demux.rebuffer();
                self.arrivals_seen = self.demux.arrivals();
                self.events.push_back(PacketEvent::Buffering(true));
                self.events
                    .push_back(PacketEvent::Note(format!("buffering: {why}")));
                Ok(())
            }
            StallVerdict::Failed(why) => Err(why),
        }
    }

    fn drain_sink(&mut self) -> Result<(), String> {
        let Some(sink) = self.sink.as_mut() else {
            return Ok(());
        };
        for e in sink.poll()? {
            match e {
                SinkEvent::Started => self
                    .events
                    .push_back(PacketEvent::Note("video started".into())),
                SinkEvent::FirstPresented { pts_us } => {
                    self.events.push_back(PacketEvent::Note(format!(
                        "video first presented at {pts_us} us"
                    )));
                    if !self.first_presented {
                        self.first_presented = true;
                        self.events
                            .push_back(PacketEvent::Position(secs_of(pts_us)));
                    }
                }
                SinkEvent::Ended => {
                    self.video_ended = true;
                    self.events
                        .push_back(PacketEvent::Note("video ended".into()));
                }
            }
        }
        Ok(())
    }

    fn watch_silence(&mut self) {
        if self.paused || !self.audio_started {
            return;
        }
        let Some(audio) = self.audio.as_ref() else {
            return;
        };
        if audio.is_drained() {
            return;
        }
        let m = audio.metrics();
        let reading = SilenceReading {
            fill: m.fill_samples,
            packets_pushed: self.audio_packets,
            written: m.total_written,
            read: m.total_read,
        };
        if let Some(note) = self.silence.observe(self.started_at.elapsed(), reading) {
            self.events.push_back(PacketEvent::Note(note));
        }
    }

    pub fn poll(&mut self) -> Result<Vec<PacketEvent>, String> {
        if self.finished {
            return Ok(self.events.drain(..).collect());
        }
        let began = std::time::Instant::now();
        self.poll_cost = PollCost::default();
        self.pump()?;
        self.poll_cost.pump = began.elapsed();
        self.drain_sink()?;
        self.poll_cost.total = began.elapsed();
        self.watch_silence();
        if let Some(audio) = self.audio.as_mut() {
            audio.tune();
        }
        if self.first_presented && !self.paused {
            self.events
                .push_back(PacketEvent::Position(secs_of(self.position_us)));
        }
        if self.demux_done
            && !self.audio_ended
            && self.audio.as_ref().is_some_and(|a| a.is_drained())
        {
            self.audio_ended = true;
            self.events
                .push_back(PacketEvent::Note("audio ended".into()));
        }
        if self.demux_done && self.video_ended && self.audio_ended {
            self.finished = true;
            self.events.push_back(PacketEvent::Ended);
        }
        Ok(self.events.drain(..).collect())
    }

    pub fn set_paused(&mut self, paused: bool) {
        self.paused = paused;
        if let Some(a) = self.audio.as_mut().filter(|_| self.audio_started) {
            if paused {
                a.pause();
            } else {
                a.play();
            }
        }
        if let Some(s) = self.sink.as_mut() {
            s.set_paused(paused);
        }
    }

    pub fn seek(&mut self, secs: f64) -> Result<(), String> {
        if !self.demux.can_seek() {
            self.events.push_back(PacketEvent::Note(format!(
                "seek to {secs:.1} s refused: {}",
                crate::read_ahead::live_seek_refused()
            )));
            return Ok(());
        }
        let secs = match self.duration_secs() {
            d if d > 0.0 => secs.clamp(0.0, d),
            _ => secs.max(0.0),
        };
        let _ = self.demux.seek(Duration::from_secs_f64(secs) + self.origin);
        if let Some(sink) = self.sink.as_mut() {
            sink.reset()?;
        }
        if let Some(a) = self.audio.as_mut() {
            a.flush();
        }
        self.held = None;
        self.last_audio_us = None;
        self.clock.clear();
        self.video_queue.clear();
        self.clock_noted = false;
        self.demux_done = false;
        self.finished = false;
        self.video_ended = self.sink.is_none();
        self.audio_ended = self.audio.is_none();
        self.first_presented = self.sink.is_none();
        self.position_us = (secs * 1_000_000.0) as i64;
        self.stall.restart(self.started_at.elapsed());
        self.events.push_back(PacketEvent::Position(secs));
        self.events.push_back(PacketEvent::Note(format!(
            "seek to {secs:.1} s, decoders reset"
        )));
        Ok(())
    }

    pub fn audio_stream(&self) -> Option<usize> {
        self.audio_stream
    }

    pub fn release_outputs(&mut self, with_sink: bool) {
        self.retire_audio();
        if with_sink {
            if let Some(mut s) = self.sink.take() {
                s.close();
            }
        }
    }

    fn retire_audio(&mut self) {
        let Some(old) = self.audio.take() else {
            return;
        };
        let read = self.last_audio_us.take();
        let Some(read) = read.filter(|_| self.demux.is_live()) else {
            return;
        };
        let samples = old.backlog_samples() + old.capacity();
        let reach = samples as u64 * 1_000_000
            / (u64::from(crate::packet_audio::OUTPUT_RATE)
                * u64::from(crate::packet_audio::OUTPUT_CHANNELS));
        if (read - self.position_us).unsigned_abs() > reach {
            self.position_us = read;
        }
    }

    pub fn switch_audio(
        &mut self,
        stream: usize,
        mut audio: PacketAudio,
        sink: Option<S>,
    ) -> Result<(), String> {
        self.retire_audio();
        audio.set_origin(self.origin);
        if let Some(mut s) = sink {
            s.set_paused(self.paused);
            self.sink = Some(s);
            self.video_ended = false;
        }
        let active = active_streams(
            &self.info,
            self.demux.can_seek(),
            self.sink.as_ref().map(|s| s.stream()),
            Some(stream),
        );
        let _ = self.demux.set_active_streams(&active);
        self.audio = Some(audio);
        self.audio_started = false;
        self.audio_stream = Some(stream);
        self.audio_time_base = self
            .info
            .streams
            .get(stream)
            .map(|s| s.time_base)
            .unwrap_or((1, 1));
        if self.demux.is_live() {
            self.clock.clear();
            self.clock_noted = false;
            self.audio_ended = false;
            let start = self.origin + Duration::from_micros(self.position_us.max(0) as u64);
            if let Some(a) = self.audio.as_mut() {
                a.expect_start(Some(start));
            }
            if self.demux_done {
                self.end_of_stream()?;
            }
            return Ok(());
        }
        let at = self.position_secs();
        self.seek(at)
    }

    pub fn close(&mut self) {
        if let Some(s) = self.sink.as_mut() {
            s.close();
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::audio::{AudioHandle, AudioSamples};
    use crate::media_backend::{
        AudioDecode, ContainerInfo, MediaError, NativeHandle, PacketPayload, Receive, StreamInfo,
        StreamKind,
    };
    use std::sync::{Arc, Mutex};

    struct Bytes;

    impl PacketPayload for Bytes {
        fn bytes(&self) -> &[u8] {
            &[1, 2, 3]
        }
        fn as_any(&self) -> &dyn std::any::Any {
            self
        }
        fn as_any_mut(&mut self) -> &mut dyn std::any::Any {
            self
        }
    }

    fn stream(index: usize, kind: StreamKind) -> StreamInfo {
        StreamInfo {
            index,
            kind,
            codec: "x".into(),
            extradata: Vec::new(),
            native: NativeHandle::default(),
            profile: None,
            bit_depth: None,
            language: None,
            title: None,
            default: true,
            forced: false,
            hearing_impaired: false,
            bitmap_subtitle: false,
            width: 0,
            height: 0,
            frame_rate: None,
            pixel_aspect_ratio: None,
            channels: 2,
            sample_rate: 48_000,
            bit_rate: 0,
            time_base: (1, 1_000_000),
            start_time: Some(Duration::ZERO),
        }
    }

    fn packet(stream: usize, pts: i64, key: bool) -> Packet {
        Packet {
            stream,
            pts: Some(pts),
            dts: Some(pts),
            duration: 0,
            keyframe: key,
            payload: Box::new(Bytes),
        }
    }

    struct Source {
        info: ContainerInfo,
        queue: VecDeque<(usize, i64, bool)>,
        count: usize,
        seeks: Arc<Mutex<Vec<Duration>>>,
        refuse_seek: bool,
        live: bool,
    }

    fn script(start: i64, count: usize) -> VecDeque<(usize, i64, bool)> {
        (0..count)
            .flat_map(|i| {
                let pts = start + i as i64 * 40_000;
                [(0, pts, i == 0), (1, pts, true)]
            })
            .collect()
    }

    impl Demuxer for Source {
        fn can_seek(&self) -> bool {
            !self.live
        }
        fn info(&self) -> &ContainerInfo {
            &self.info
        }
        fn read(&mut self) -> Result<Option<Packet>, MediaError> {
            Ok(self.queue.pop_front().map(|(s, p, k)| packet(s, p, k)))
        }
        fn seek(&mut self, position: Duration) -> Result<(), MediaError> {
            if self.refuse_seek {
                return Err(MediaError::Unsupported("no seeking".into()));
            }
            self.seeks.lock().unwrap().push(position);
            self.queue = script(position.as_micros() as i64, self.count.min(5));
            Ok(())
        }
        fn set_active_streams(&mut self, _streams: &[usize]) -> Result<(), MediaError> {
            Ok(())
        }
    }

    fn source(count: usize) -> (Box<dyn Demuxer>, Arc<Mutex<Vec<Duration>>>) {
        source_of(count, false)
    }

    fn source_of(count: usize, live: bool) -> (Box<dyn Demuxer>, Arc<Mutex<Vec<Duration>>>) {
        let seeks = Arc::new(Mutex::new(Vec::new()));
        let info = ContainerInfo {
            duration: Some(Duration::from_secs(600)),
            streams: vec![stream(0, StreamKind::Video), stream(1, StreamKind::Audio)],
            ..ContainerInfo::default()
        };
        (
            Box::new(Source {
                info,
                queue: script(0, count),
                count,
                seeks: seeks.clone(),
                refuse_seek: false,
                live,
            }),
            seeks,
        )
    }

    #[derive(Default)]
    struct SinkLog {
        offered: Vec<i64>,
        clocks: Vec<Option<i64>>,
        resets: u32,
        finished: bool,
        paused: Vec<bool>,
        busy: bool,
        backlog: usize,
        closed: bool,
        started: bool,
    }

    struct FakeSink(Arc<Mutex<SinkLog>>);

    impl PacketSink for FakeSink {
        fn stream(&self) -> usize {
            0
        }
        fn backlog(&self) -> usize {
            self.0.lock().unwrap().backlog
        }
        fn offer(&mut self, packet: &Packet) -> Result<Offer, String> {
            let mut l = self.0.lock().unwrap();
            if l.busy {
                return Ok(Offer::Busy);
            }
            let pts = packet.pts.unwrap();
            l.offered.push(pts);
            Ok(Offer::Taken { pts_us: pts })
        }
        fn set_clock(&mut self, clock_us: Option<i64>) {
            self.0.lock().unwrap().clocks.push(clock_us);
        }
        fn set_paused(&mut self, paused: bool) {
            self.0.lock().unwrap().paused.push(paused);
        }
        fn finish(&mut self) -> Result<(), String> {
            self.0.lock().unwrap().finished = true;
            Ok(())
        }
        fn reset(&mut self) -> Result<(), String> {
            let mut l = self.0.lock().unwrap();
            l.resets += 1;
            l.started = false;
            Ok(())
        }
        fn poll(&mut self) -> Result<Vec<SinkEvent>, String> {
            let mut l = self.0.lock().unwrap();
            let mut out = Vec::new();
            if !l.offered.is_empty() && !l.started {
                l.started = true;
                out.push(SinkEvent::Started);
                out.push(SinkEvent::FirstPresented {
                    pts_us: l.offered[0],
                });
            }
            if l.finished {
                out.push(SinkEvent::Ended);
                l.finished = false;
            }
            Ok(out)
        }
        fn close(&mut self) {
            self.0.lock().unwrap().closed = true;
        }
    }

    struct Tone;

    impl AudioDecode for Tone {
        fn send(&mut self, _p: &Packet) -> Result<(), MediaError> {
            Ok(())
        }
        fn drain(&mut self) {}
        fn receive(&mut self) -> Result<Receive<AudioSamples>, MediaError> {
            Ok(Receive::NeedInput)
        }
        fn flush(&mut self) {}
        fn set_output_rate(&mut self, _r: u32) {}
        fn set_output_channels(&mut self, _c: u16) {}
    }

    fn audio() -> PacketAudio {
        let (producer, _consumer) =
            crate::audio_ring_buffer::audio_ring_buffer(PacketAudio::ring_config());
        struct Null;
        impl crate::packet_audio::Transport for Null {
            fn play(&mut self) {}
            fn pause(&mut self) {}
        }
        PacketAudio::new(Box::new(Tone), producer, AudioHandle::new(), Box::new(Null))
    }

    fn run(p: &mut PacketPlayer<FakeSink>) -> Vec<PacketEvent> {
        let mut all = Vec::new();
        let until = std::time::Instant::now() + Duration::from_secs(5);
        while std::time::Instant::now() < until && !p.is_finished() {
            all.extend(p.poll().unwrap());
            std::thread::sleep(Duration::from_millis(2));
        }
        all
    }

    #[test]
    fn video_packets_reach_the_sink_in_order_and_the_player_ends_once_everything_ended() {
        let (d, _) = source(10);
        let log = Arc::new(Mutex::new(SinkLog::default()));
        let mut p = PacketPlayer::new(d, 0, Some(FakeSink(log.clone())), Some((1, audio())));
        let events = run(&mut p);
        let l = log.lock().unwrap();
        assert_eq!(l.offered.len(), 10);
        assert!(l.offered.windows(2).all(|w| w[0] < w[1]));
        assert!(
            matches!(events.last(), Some(PacketEvent::Ended)),
            "{events:?}"
        );
        assert_eq!(
            events
                .iter()
                .filter(|e| matches!(e, PacketEvent::Ended))
                .count(),
            1
        );
    }

    #[test]
    fn audio_keeps_being_read_while_the_video_backlog_is_full() {
        struct Steady(usize);
        impl AudioDecode for Steady {
            fn send(&mut self, _p: &Packet) -> Result<(), MediaError> {
                self.0 += 1;
                Ok(())
            }
            fn drain(&mut self) {}
            fn receive(&mut self) -> Result<Receive<AudioSamples>, MediaError> {
                if self.0 == 0 {
                    return Ok(Receive::NeedInput);
                }
                self.0 -= 1;
                Ok(Receive::Item(AudioSamples {
                    data: vec![0.1; 1_536 * 2],
                    sample_rate: 48_000,
                    channels: 2,
                    pts: Duration::ZERO,
                }))
            }
            fn flush(&mut self) {}
            fn set_output_rate(&mut self, _r: u32) {}
            fn set_output_channels(&mut self, _c: u16) {}
        }
        struct Null;
        impl crate::packet_audio::Transport for Null {
            fn play(&mut self) {}
            fn pause(&mut self) {}
        }
        let (producer, _consumer) =
            crate::audio_ring_buffer::audio_ring_buffer(PacketAudio::ring_config());
        let audio = PacketAudio::new(
            Box::new(Steady(0)),
            producer,
            AudioHandle::new(),
            Box::new(Null),
        );
        let (d, _) = source(60);
        let log = Arc::new(Mutex::new(SinkLog {
            backlog: sink_backlog_limit(None) + 1,
            ..SinkLog::default()
        }));
        let mut p = PacketPlayer::new(d, 0, Some(FakeSink(log)), Some((1, audio)));
        let until = std::time::Instant::now() + Duration::from_secs(5);
        while std::time::Instant::now() < until && p.audio().unwrap().fill_level() == 0 {
            let _ = p.poll();
            std::thread::sleep(Duration::from_millis(2));
        }
        let audio = p.audio().unwrap();
        assert!(
            audio.fill_level() > 0,
            "the audio ring holds {} of {} samples while the video backlog is full",
            audio.fill_level(),
            audio.capacity()
        );
    }

    #[test]
    fn the_sink_backlog_is_one_second_of_the_streams_own_frame_rate() {
        assert_eq!(sink_backlog_limit(Some(24.0)), 32);
        assert_eq!(sink_backlog_limit(Some(25.0)), 32);
        assert_eq!(sink_backlog_limit(Some(59.94)), 60);
        assert_eq!(sink_backlog_limit(Some(120.0)), 120);
        assert_eq!(sink_backlog_limit(None), 60);
        assert_eq!(sink_backlog_limit(Some(f32::NAN)), 60);
    }

    #[test]
    fn silence_is_reported_once_per_episode_with_its_reason() {
        let ms = Duration::from_millis;
        let empty = |pushed, written, read| SilenceReading {
            fill: 0,
            packets_pushed: pushed,
            written,
            read,
        };
        let mut w = SilenceWatch::default();
        assert!(w.observe(ms(0), empty(0, 0, 0)).is_none());
        assert!(w.observe(ms(900), empty(0, 0, 0)).is_none());
        let note = w.observe(ms(1_100), empty(0, 0, 0)).unwrap();
        assert!(note.contains("no audio packets were read"), "{note}");
        assert!(w.observe(ms(5_000), empty(0, 0, 0)).is_none());
        let live = SilenceReading {
            fill: 10,
            ..SilenceReading::default()
        };
        assert!(w.observe(ms(5_100), live).is_none());
        assert!(w.observe(ms(5_200), empty(5, 100, 100)).is_none());
        let note = w.observe(ms(6_300), empty(9, 100, 100)).unwrap();
        assert!(note.contains("decoder produced no samples"), "{note}");
        assert!(w.observe(ms(6_400), live).is_none());
        assert!(w.observe(ms(6_500), empty(9, 100, 100)).is_none());
        let note = w.observe(ms(7_700), empty(12, 400, 400)).unwrap();
        assert!(note.contains("sink drained everything"), "{note}");
    }

    #[test]
    fn a_busy_sink_holds_one_packet_and_loses_none() {
        let (d, _) = source(6);
        let log = Arc::new(Mutex::new(SinkLog {
            busy: true,
            ..SinkLog::default()
        }));
        let mut p = PacketPlayer::new(d, 0, Some(FakeSink(log.clone())), None);
        for _ in 0..50 {
            let _ = p.poll();
            std::thread::sleep(Duration::from_millis(2));
        }
        assert!(log.lock().unwrap().offered.is_empty());
        log.lock().unwrap().busy = false;
        let _ = run(&mut p);
        assert_eq!(log.lock().unwrap().offered.len(), 6);
    }

    #[test]
    fn a_seek_flushes_the_sink_and_the_demuxer_and_starts_the_picture_again() {
        let (d, seeks) = source(100);
        let log = Arc::new(Mutex::new(SinkLog::default()));
        let mut p = PacketPlayer::new(d, 0, Some(FakeSink(log.clone())), None);
        for _ in 0..20 {
            let _ = p.poll();
            std::thread::sleep(Duration::from_millis(2));
        }
        p.seek(120.0).unwrap();
        let events = run(&mut p);
        assert_eq!(
            seeks.lock().unwrap().as_slice(),
            &[Duration::from_secs(120)]
        );
        assert_eq!(log.lock().unwrap().resets, 1);
        let notes: Vec<_> = events
            .iter()
            .filter_map(|e| match e {
                PacketEvent::Note(n) => Some(n.as_str()),
                _ => None,
            })
            .collect();
        assert!(
            notes.contains(&"seek to 120.0 s, decoders reset"),
            "{notes:?}"
        );
        assert!(events
            .iter()
            .any(|e| matches!(e, PacketEvent::Position(s) if *s >= 120.0)));
    }

    #[test]
    fn pause_stops_the_pump_and_tells_the_sink_and_the_audio() {
        let (d, _) = source(50);
        let log = Arc::new(Mutex::new(SinkLog::default()));
        let mut p = PacketPlayer::new(d, 0, Some(FakeSink(log.clone())), Some((1, audio())));
        for _ in 0..5 {
            let _ = p.poll();
            std::thread::sleep(Duration::from_millis(2));
        }
        p.set_paused(true);
        let before = log.lock().unwrap().offered.len();
        for _ in 0..10 {
            let _ = p.poll();
            std::thread::sleep(Duration::from_millis(2));
        }
        assert_eq!(log.lock().unwrap().offered.len(), before);
        assert_eq!(log.lock().unwrap().paused, vec![true]);
        assert!(p.is_paused());
    }

    #[test]
    fn audio_only_playback_has_no_sink_and_reports_a_position_from_the_audio_packets() {
        let (d, _) = source(10);
        let mut p: PacketPlayer<FakeSink> = PacketPlayer::new(d, 0, None, Some((1, audio())));
        let events = run(&mut p);
        assert!(events.iter().any(|e| matches!(e, PacketEvent::Position(_))));
        assert!(
            matches!(events.last(), Some(PacketEvent::Ended)),
            "{events:?}"
        );
    }

    #[test]
    fn a_start_offset_seeks_the_container_before_the_first_read() {
        let (d, seeks) = source(10);
        let log = Arc::new(Mutex::new(SinkLog::default()));
        let _p = PacketPlayer::new(d, 30, Some(FakeSink(log)), None);
        assert_eq!(seeks.lock().unwrap().as_slice(), &[Duration::from_secs(30)]);
    }

    #[test]
    fn a_start_offset_the_container_refuses_starts_at_zero_and_says_so() {
        let seeks = Arc::new(Mutex::new(Vec::new()));
        let d = Box::new(Source {
            info: ContainerInfo {
                duration: Some(Duration::from_secs(600)),
                streams: vec![stream(0, StreamKind::Video), stream(1, StreamKind::Audio)],
                ..ContainerInfo::default()
            },
            queue: script(0, 2),
            count: 2,
            seeks,
            refuse_seek: true,
            live: false,
        });
        let log = Arc::new(Mutex::new(SinkLog::default()));
        let mut p = PacketPlayer::new(d, 30, Some(FakeSink(log)), None);
        assert_eq!(p.position_secs(), 0.0);
        let events = p.poll().unwrap();
        assert!(
            events
                .iter()
                .any(|e| matches!(e, PacketEvent::Note(n) if n.contains("start at 30 s refused"))),
            "{events:?}"
        );
    }

    #[cfg(any(
        target_os = "macos",
        target_os = "android",
        target_os = "windows",
        all(target_os = "linux", feature = "device-audio")
    ))]
    #[test]
    fn a_live_stream_keeps_its_pictures_through_an_audio_track_change() {
        let (d, seeks) = source_of(3, true);
        let log = Arc::new(Mutex::new(SinkLog::default()));
        let mut p = PacketPlayer::new(d, 0, Some(FakeSink(log.clone())), Some((1, audio())));
        p.switch_audio(1, audio(), None).unwrap();
        let started = std::time::Instant::now();
        while log.lock().unwrap().offered.len() < 3 && started.elapsed() < Duration::from_secs(5) {
            p.poll().unwrap();
        }
        assert_eq!(log.lock().unwrap().offered, vec![0, 40_000, 80_000]);
        assert_eq!(log.lock().unwrap().resets, 0);
        assert!(seeks.lock().unwrap().is_empty());
    }

    #[test]
    fn a_stream_that_cannot_seek_keeps_reading_every_audio_track() {
        let info = ContainerInfo {
            streams: vec![
                stream(0, StreamKind::Video),
                stream(1, StreamKind::Audio),
                stream(2, StreamKind::Audio),
            ],
            ..ContainerInfo::default()
        };
        assert_eq!(active_streams(&info, true, Some(0), Some(2)), [0, 2]);
        assert_eq!(active_streams(&info, false, Some(0), Some(2)), [0, 2, 1]);
        assert_eq!(active_streams(&info, false, Some(0), None), [0]);
    }

    #[test]
    fn a_live_track_change_starts_at_the_playhead_unless_the_timeline_jumped() {
        let second = 1_000_000;
        for (read, expected) in [
            (None, 15 * second),
            (Some(15 * second + 200_000), 15 * second),
            (Some(900 * second), 900 * second),
            (Some(2 * second), 2 * second),
        ] {
            let (d, _) = source_of(3, true);
            let mut p = PacketPlayer::<FakeSink>::new(d, 0, None, Some((1, audio())));
            p.position_us = 15 * second;
            p.last_audio_us = read;
            p.switch_audio(1, audio(), None).unwrap();
            assert_eq!(p.position_us, expected, "last audio read at {read:?}");
            assert_eq!(p.last_audio_us, None);
        }
    }

    #[test]
    fn a_live_stream_plays_on_when_it_is_asked_to_seek() {
        let (d, seeks) = source_of(3, true);
        let log = Arc::new(Mutex::new(SinkLog::default()));
        let mut p = PacketPlayer::new(d, 0, Some(FakeSink(log.clone())), None);
        p.seek(50.0).unwrap();
        let started = std::time::Instant::now();
        let mut events = Vec::new();
        while log.lock().unwrap().offered.len() < 3 && started.elapsed() < Duration::from_secs(5) {
            events.extend(p.poll().unwrap());
        }
        assert_eq!(log.lock().unwrap().offered.len(), 3);
        assert!(seeks.lock().unwrap().is_empty());
        assert!(
            events
                .iter()
                .any(|e| matches!(e, PacketEvent::Note(n) if n.contains("refused"))),
            "{events:?}"
        );
    }

    #[cfg(any(
        target_os = "macos",
        target_os = "android",
        target_os = "windows",
        all(target_os = "linux", feature = "device-audio")
    ))]
    #[test]
    fn the_audio_clock_is_withheld_until_the_output_has_applied_a_seek() {
        let (producer, consumer) =
            crate::audio_ring_buffer::audio_ring_buffer(PacketAudio::ring_config());
        struct Null;
        impl crate::packet_audio::Transport for Null {
            fn play(&mut self) {}
            fn pause(&mut self) {}
        }
        struct Blocks(Arc<Mutex<VecDeque<i64>>>);
        impl AudioDecode for Blocks {
            fn send(&mut self, _p: &Packet) -> Result<(), MediaError> {
                Ok(())
            }
            fn drain(&mut self) {}
            fn receive(&mut self) -> Result<Receive<AudioSamples>, MediaError> {
                Ok(match self.0.lock().unwrap().pop_front() {
                    Some(secs) => Receive::Item(AudioSamples {
                        data: vec![0.1; 12_000 * 2],
                        sample_rate: 48_000,
                        channels: 2,
                        pts: Duration::from_secs(secs as u64),
                    }),
                    None => Receive::NeedInput,
                })
            }
            fn flush(&mut self) {}
            fn set_output_rate(&mut self, _r: u32) {}
            fn set_output_channels(&mut self, _c: u16) {}
        }
        let blocks = Arc::new(Mutex::new(VecDeque::from([0])));
        let handle = AudioHandle::new();
        let audio = PacketAudio::new(
            Box::new(Blocks(blocks.clone())),
            producer,
            handle.clone(),
            Box::new(Null),
        );
        let mut pump = crate::audio_pump::OutputPump::new(consumer, handle.clone(), 2);
        let (d, _) = source(0);
        let mut p: PacketPlayer<FakeSink> = PacketPlayer::new(d, 0, None, Some((1, audio)));
        p.route(packet(1, 0, true)).unwrap();
        p.wait_for_audio_decode();
        pump.fill_with(&mut vec![0.0f32; 6_000 * 2], true, |s| s);
        assert_eq!(p.media_clock_us(), Some(125_000));
        p.seek(100.0).unwrap();
        blocks.lock().unwrap().push_back(100);
        assert!(p.route(packet(1, 100_000_000, true)).unwrap().is_none());
        p.wait_for_audio_decode();
        assert_eq!(p.media_clock_us(), None);
        pump.fill_with(&mut [0.0f32; 480], true, |s| s);
        let clock = p.media_clock_us().unwrap();
        assert!((100_000_000..100_100_000).contains(&clock), "{clock}");
    }

    #[cfg(any(
        target_os = "macos",
        target_os = "android",
        target_os = "windows",
        all(target_os = "linux", feature = "device-audio")
    ))]
    #[test]
    fn with_audio_the_sink_gets_no_clock_until_the_audio_clock_is_ready() {
        let (producer, consumer) =
            crate::audio_ring_buffer::audio_ring_buffer(PacketAudio::ring_config());
        struct Null;
        impl crate::packet_audio::Transport for Null {
            fn play(&mut self) {}
            fn pause(&mut self) {}
        }
        let gate = Arc::new(std::sync::atomic::AtomicBool::new(true));
        struct Held(Arc<std::sync::atomic::AtomicBool>, Option<Duration>);
        impl AudioDecode for Held {
            fn send(&mut self, p: &Packet) -> Result<(), MediaError> {
                while self.0.load(std::sync::atomic::Ordering::Acquire) {
                    std::thread::yield_now();
                }
                self.1 = p.pts.map(|t| Duration::from_micros(t as u64));
                Ok(())
            }
            fn drain(&mut self) {}
            fn receive(&mut self) -> Result<Receive<AudioSamples>, MediaError> {
                Ok(match self.1.take() {
                    Some(pts) => Receive::Item(AudioSamples {
                        data: vec![0.1; 12_000 * 2],
                        sample_rate: 48_000,
                        channels: 2,
                        pts,
                    }),
                    None => Receive::NeedInput,
                })
            }
            fn flush(&mut self) {}
            fn set_output_rate(&mut self, _r: u32) {}
            fn set_output_channels(&mut self, _c: u16) {}
        }
        let handle = AudioHandle::new();
        let audio = PacketAudio::new(
            Box::new(Held(gate.clone(), None)),
            producer,
            handle.clone(),
            Box::new(Null),
        );
        let mut pump = crate::audio_pump::OutputPump::new(consumer, handle, 2);
        let (d, _) = source(0);
        let log = Arc::new(Mutex::new(SinkLog::default()));
        let mut p = PacketPlayer::new(d, 0, Some(FakeSink(log.clone())), Some((1, audio)));
        p.route(packet(1, 0, true)).unwrap();
        p.route(packet(0, 0, true)).unwrap();
        std::thread::sleep(Duration::from_millis(30));
        p.share_clock();
        assert_eq!(
            log.lock().unwrap().clocks.last(),
            Some(&None),
            "a wall clock started on the first video chunk would run ahead of the sound"
        );
        gate.store(false, std::sync::atomic::Ordering::Release);
        p.wait_for_audio_decode();
        pump.fill_with(&mut vec![0.0f32; 6_000 * 2], true, |s| s);
        p.share_clock();
        assert_eq!(log.lock().unwrap().clocks.last(), Some(&Some(125_000)));
    }

    #[test]
    fn closing_the_player_closes_the_sink() {
        let (d, _) = source(2);
        let log = Arc::new(Mutex::new(SinkLog::default()));
        let mut p = PacketPlayer::new(d, 0, Some(FakeSink(log.clone())), None);
        p.close();
        assert!(log.lock().unwrap().closed);
    }

    #[test]
    fn the_stall_bound_is_the_spec_publish_deadline_plus_one_reload_wait() {
        assert_eq!(stall_bound(Some(6.0)), Some(Duration::from_secs_f64(15.0)));
        assert_eq!(stall_bound(Some(0.0)), None);
        assert_eq!(stall_bound(None), None);
    }

    #[test]
    fn packets_read_back_to_back_are_not_a_delivery_gap_so_the_first_wait_only_buffers() {
        let mut w = StallWatch::new(Duration::ZERO);
        w.packet(Duration::from_micros(100), Some(0));
        w.packet(Duration::from_micros(400), Some(40_000));
        w.packet(Duration::from_micros(700), Some(80_000));
        assert_eq!(
            w.bound(),
            None,
            "three packets that were already buffered say nothing about the source"
        );
        assert!(matches!(
            w.starved(Duration::from_millis(5), 0.0, 0),
            StallVerdict::Buffering(_)
        ));
        for ms in [25, 400, 9_000] {
            assert_eq!(
                w.starved(Duration::from_millis(ms), 0.0, 0),
                StallVerdict::Waiting,
                "{ms} ms into the first wait"
            );
        }
        assert!(w.packet(Duration::from_millis(9_100), Some(120_000)));
        assert_eq!(
            w.bound(),
            None,
            "a wait with nothing buffered is a stall, not a sample"
        );
    }

    #[test]
    fn an_empty_audio_ring_with_packets_still_arriving_never_flips_buffering() {
        let mut w = StallWatch::new(Duration::ZERO);
        w.set_frame_interval(Duration::from_millis(40));
        let mut changes = 0;
        for ms in 0..2_000u64 {
            let now = Duration::from_millis(ms);
            if ms % 20 == 0 && w.packet(now, Some(ms as i64 * 1_000)) {
                changes += 1;
            }
            if matches!(w.starved(now, 0.0, 0), StallVerdict::Buffering(_)) {
                changes += 1;
            }
        }
        assert_eq!(changes, 0, "a packet came every 20 ms");
    }

    #[test]
    fn buffering_never_reverses_within_one_frame_whatever_the_packet_gaps_are() {
        const FRAME: u64 = 40;
        for gap in 1..=130u64 {
            for poll in [1, 7, 16, 40] {
                let mut w = StallWatch::new(Duration::ZERO);
                w.set_frame_interval(Duration::from_millis(FRAME));
                let mut changes = Vec::new();
                let mut read = 0;
                for ms in (0..3_000u64).step_by(poll) {
                    let now = Duration::from_millis(ms);
                    if w.recovered(now) {
                        changes.push(ms);
                    }
                    while read * gap <= ms {
                        read += 1;
                        if w.packet(now, None) {
                            changes.push(ms);
                        }
                    }
                    if matches!(w.starved(now, 0.0, 0), StallVerdict::Buffering(_)) {
                        changes.push(ms);
                    }
                }
                assert!(
                    changes.windows(2).all(|c| c[1] - c[0] >= FRAME),
                    "a packet every {gap} ms, polled every {poll} ms: {changes:?}"
                );
            }
        }
    }

    #[test]
    fn a_seek_while_buffering_still_ends_the_buffering_on_the_next_packet() {
        let mut w = StallWatch::new(Duration::ZERO);
        let at = Duration::from_millis;
        w.packet(at(0), Some(0));
        assert!(matches!(
            w.starved(at(50), 0.0, 0),
            StallVerdict::Buffering(_)
        ));
        w.restart(at(60));
        assert!(w.packet(at(120), Some(9_000_000)));
    }

    #[test]
    fn a_restart_after_a_seek_waits_for_the_first_packet_before_judging_a_stall() {
        let mut w = StallWatch::new(Duration::ZERO);
        w.packet(Duration::from_millis(1), Some(0));
        w.packet(Duration::from_millis(2), Some(40_000));
        w.restart(Duration::from_millis(3));
        for ms in [4, 50, 500] {
            assert_eq!(
                w.starved(Duration::from_millis(ms), 3.0, 0),
                StallVerdict::Flowing
            );
        }
        w.packet(Duration::from_millis(600), Some(3_000_000));
        w.packet(Duration::from_millis(640), Some(3_040_000));
        assert_eq!(w.bound(), None);
    }

    #[test]
    fn an_unknown_target_duration_buffers_and_leaves_the_end_to_the_readers_own_timeout() {
        let mut w = StallWatch::new(Duration::ZERO);
        assert_eq!(w.bound(), None);
        assert_eq!(
            w.starved(Duration::from_secs(60), 0.0, 0),
            StallVerdict::Flowing
        );
        w.packet(Duration::from_secs(61), Some(0));
        w.packet(Duration::from_secs(64), Some(3_000_000));
        assert_eq!(w.bound(), None);
        assert!(matches!(
            w.starved(Duration::from_secs(65), 3.0, 0),
            StallVerdict::Buffering(m) if m.contains("last packet at media time 3.0 s")
        ));
        assert_eq!(
            w.starved(Duration::from_secs(67), 3.0, 0),
            StallVerdict::Waiting
        );
        assert_eq!(
            w.starved(Duration::from_secs(6_000), 3.0, 0),
            StallVerdict::Waiting
        );
    }

    #[test]
    fn a_starved_reader_buffers_when_nothing_is_buffered_fails_after_the_bound_and_recovers() {
        let mut w = StallWatch::new(Duration::ZERO);
        w.set_target_duration(Some(6.0));
        w.packet(Duration::from_millis(100), Some(0));
        assert_eq!(
            w.starved(Duration::from_secs(5), 1.0, 300),
            StallVerdict::Flowing
        );
        assert!(matches!(
            w.starved(Duration::from_secs(6), 1.0, 0),
            StallVerdict::Buffering(_)
        ));
        assert_eq!(
            w.starved(Duration::from_secs(7), 1.0, 0),
            StallVerdict::Waiting
        );
        assert!(w.packet(Duration::from_secs(8), Some(40_000)));
        assert!(!w.packet(Duration::from_secs(8), Some(80_000)));
        assert!(matches!(
            w.starved(Duration::from_secs(24), 9.5, 0),
            StallVerdict::Buffering(_)
        ));
        assert!(matches!(
            w.starved(Duration::from_secs(40), 9.5, 0),
            StallVerdict::Waiting | StallVerdict::Failed(_)
        ));
    }

    struct Stalling {
        inner: Source,
        serve: usize,
        release: std::sync::mpsc::Receiver<()>,
    }

    impl Demuxer for Stalling {
        fn info(&self) -> &ContainerInfo {
            self.inner.info()
        }
        fn read(&mut self) -> Result<Option<Packet>, MediaError> {
            if self.serve == 0 {
                match self.release.recv_timeout(Duration::from_secs(20)) {
                    Ok(()) => self.serve = usize::MAX,
                    Err(_) => return Ok(None),
                }
            }
            self.serve -= 1;
            self.inner.read()
        }
        fn seek(&mut self, position: Duration) -> Result<(), MediaError> {
            self.inner.seek(position)
        }
        fn set_active_streams(&mut self, streams: &[usize]) -> Result<(), MediaError> {
            self.inner.set_active_streams(streams)
        }
    }

    fn stalling(serve: usize) -> (Box<dyn Demuxer>, std::sync::mpsc::Sender<()>) {
        let (tx, rx) = std::sync::mpsc::channel();
        let (d, _) = source(10_000);
        let info = d.info().clone();
        let inner = Source {
            info,
            queue: script(0, 10_000),
            count: 10_000,
            seeks: Arc::new(Mutex::new(Vec::new())),
            refuse_seek: false,
            live: false,
        };
        (
            Box::new(Stalling {
                inner,
                serve,
                release: rx,
            }),
            tx,
        )
    }

    fn poll_for(p: &mut PacketPlayer<FakeSink>, secs: f64) -> (Vec<PacketEvent>, Option<String>) {
        let until = std::time::Instant::now() + Duration::from_secs_f64(secs);
        let mut all = Vec::new();
        while std::time::Instant::now() < until {
            match p.poll() {
                Ok(e) => all.extend(e),
                Err(e) => return (all, Some(e)),
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        (all, None)
    }

    #[test]
    fn a_stalled_stream_shows_buffering_and_resumes_when_data_returns() {
        let (d, release) = stalling(20);
        let log = Arc::new(Mutex::new(SinkLog::default()));
        let mut p = PacketPlayer::new(d, 0, Some(FakeSink(log)), None);
        p.set_stall_target_duration(Some(4.0));
        let (events, err) = poll_for(&mut p, 1.6);
        assert!(err.is_none());
        assert!(events.contains(&PacketEvent::Buffering(true)), "{events:?}");
        assert!(events.iter().any(|e| matches!(e, PacketEvent::Note(n) if n.starts_with("buffering: no packet from the container"))));
        release.send(()).unwrap();
        let (events, err) = poll_for(&mut p, 0.3);
        assert!(err.is_none());
        assert!(
            events.contains(&PacketEvent::Buffering(false)),
            "{events:?}"
        );
    }

    #[test]
    fn a_short_wait_after_a_burst_of_buffered_packets_buffers_and_plays_on() {
        let (d, release) = stalling(3);
        let log = Arc::new(Mutex::new(SinkLog::default()));
        let mut p = PacketPlayer::new(d, 0, Some(FakeSink(log)), None);
        let (events, err) = poll_for(&mut p, 0.3);
        assert_eq!(
            err, None,
            "three packets read back to back, then a 300 ms wait, ended the stream"
        );
        assert!(events.contains(&PacketEvent::Buffering(true)), "{events:?}");
        release.send(()).unwrap();
        let (events, err) = poll_for(&mut p, 0.3);
        assert_eq!(err, None);
        assert!(
            events.contains(&PacketEvent::Buffering(false)),
            "{events:?}"
        );
    }

    #[test]
    fn a_stream_that_never_returns_ends_with_a_reason_after_the_bound() {
        let (d, _release) = stalling(20);
        let log = Arc::new(Mutex::new(SinkLog::default()));
        let mut p = PacketPlayer::new(d, 0, Some(FakeSink(log)), None);
        p.set_stall_target_duration(Some(1.0));
        let (_, err) = poll_for(&mut p, 5.0);
        let err = err.expect("the stalled stream must end with an error");
        assert!(
            err.starts_with("the stream stalled: no packet from the container"),
            "{err}"
        );
    }
}
