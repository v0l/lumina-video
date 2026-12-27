use std::sync::mpsc::{
    channel, sync_channel, Receiver, RecvTimeoutError, Sender, SyncSender, TryRecvError,
};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use crate::media_backend::{ContainerInfo, Demuxer, MediaError, Packet, StreamKind};

const MEMORY_SHARE: u64 = 4;
const UNKNOWN_MEMORY_BUDGET: u64 = 32 << 20;
const ROOM_POLL: Duration = Duration::from_millis(20);

type Reply = SyncSender<Result<(), MediaError>>;

enum Cmd {
    Seek(u64, Duration, Option<Reply>),
    Active(u64, Vec<usize>, Option<Reply>),
}

type Read = Result<Option<Packet>, MediaError>;
type Item = (u64, Read, Duration);

#[derive(Default)]
struct Fill {
    bytes: usize,
    queued: usize,
    read: u64,
    closed: bool,
    live: bool,
    fixed: bool,
    finished: bool,
    arrivals: u64,
    incoming: Timeline,
    outgoing: Timeline,
    mark: Duration,
    busy: Duration,
    longest_read: Duration,
    reading_since: Option<Instant>,
}

#[derive(Default)]
struct Timeline {
    stream: Option<usize>,
    last_us: Option<i64>,
    total: Duration,
}

impl Timeline {
    fn add(&mut self, packet: &Packet, info: &ContainerInfo) {
        let Some(stream) = info.streams.get(packet.stream) else {
            return;
        };
        let clock = if info.best(StreamKind::Video).is_some() {
            StreamKind::Video
        } else {
            StreamKind::Audio
        };
        if stream.kind != clock || *self.stream.get_or_insert(packet.stream) != packet.stream {
            return;
        }
        let Some(ticks) = packet.dts.or(packet.pts) else {
            return;
        };
        let Some(us) = crate::media_backend::ticks_to_us(ticks, stream.time_base) else {
            return;
        };
        if let Some(last) = self.last_us.replace(us) {
            self.total += Duration::from_micros(us.saturating_sub(last).max(0) as u64);
        }
    }

    fn relock(&mut self) {
        self.stream = None;
        self.last_us = None;
    }
}

impl Fill {
    fn held(&self) -> usize {
        self.bytes
            .saturating_add(self.queued.saturating_mul(std::mem::size_of::<Item>()))
    }

    fn forget_timeline(&mut self) {
        self.finished = false;
        self.incoming = Timeline::default();
        self.outgoing = Timeline::default();
        self.mark = Duration::ZERO;
        self.busy = Duration::ZERO;
        self.longest_read = Duration::ZERO;
    }

    fn arrival(&self) -> Arrival {
        Arrival {
            buffered: self.incoming.total.saturating_sub(self.outgoing.total),
            arrived: self.incoming.total.saturating_sub(self.mark),
            busy: self.busy,
            longest_gap: self
                .reading_since
                .map_or(Duration::ZERO, |s| s.elapsed())
                .max(self.longest_read),
        }
    }
}

#[derive(Debug, Clone, Copy, Default)]
pub struct Arrival {
    pub buffered: Duration,
    pub arrived: Duration,
    pub busy: Duration,
    pub longest_gap: Duration,
}

pub fn refill_target(arrival: &Arrival, remaining: Option<Duration>) -> Duration {
    let share = if arrival.busy.is_zero() {
        1.0
    } else {
        (arrival.arrived.as_secs_f64() / arrival.busy.as_secs_f64()).min(1.0)
    };
    let shortfall = remaining.unwrap_or_default().mul_f64(1.0 - share);
    arrival.longest_gap.saturating_add(shortfall)
}

pub fn read_ahead_budget(available: Option<u64>, stream_bytes: Option<u64>) -> usize {
    let share = available
        .filter(|a| *a > 0)
        .map_or(UNKNOWN_MEMORY_BUDGET, |a| a / MEMORY_SHARE);
    let budget = stream_bytes.map_or(share, |s| s.min(share));
    usize::try_from(budget).unwrap_or(usize::MAX).max(1)
}

#[cfg(not(target_arch = "wasm32"))]
fn available_memory() -> Option<u64> {
    let mut system = sysinfo::System::new().ok()?;
    system.refresh_memory();
    Some(system.available_memory()).filter(|a| *a > 0)
}

#[cfg(target_arch = "wasm32")]
fn available_memory() -> Option<u64> {
    None
}

fn stream_bytes(info: &ContainerInfo) -> Option<u64> {
    let seconds = info.duration?.as_secs_f64();
    let mut bits = 0u64;
    for stream in info
        .streams
        .iter()
        .filter(|s| matches!(s.kind, StreamKind::Video | StreamKind::Audio))
    {
        if stream.bit_rate == 0 {
            return None;
        }
        bits = bits.saturating_add(stream.bit_rate);
    }
    (bits > 0).then(|| (bits as f64 / 8.0 * seconds) as u64)
}

fn budget_for(info: &ContainerInfo) -> usize {
    let available = available_memory();
    let stream = stream_bytes(info);
    let budget = read_ahead_budget(available, stream);
    tracing::info!(
        "read ahead budget {budget} bytes (available memory {available:?}, stream {stream:?} bytes)"
    );
    budget
}

type Gauge = Arc<(Mutex<Fill>, Condvar)>;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ReadAheadFill {
    pub buffered_bytes: u64,
    pub read_bytes: u64,
    pub dry: u64,
    pub budget_bytes: u64,
}

fn size_of(item: &Read) -> usize {
    match item {
        Ok(Some(p)) => p.bytes().len(),
        _ => 0,
    }
}

fn lock(gauge: &Gauge) -> std::sync::MutexGuard<'_, Fill> {
    gauge.0.lock().unwrap_or_else(|e| e.into_inner())
}

fn wait_for_room(gauge: &Gauge, budget: usize) -> bool {
    let mut fill = lock(gauge);
    while fill.held() >= budget && !fill.closed {
        fill = gauge
            .1
            .wait_timeout(fill, ROOM_POLL)
            .unwrap_or_else(|e| e.into_inner())
            .0;
    }
    !fill.closed
}

fn run(
    mut demuxer: Box<dyn Demuxer>,
    cmds: Receiver<Cmd>,
    out: Sender<Item>,
    gauge: Gauge,
    budget: usize,
) {
    let info = demuxer.info().clone();
    let mut epoch = 0;
    let mut done = false;
    loop {
        let cmd = if done {
            match cmds.recv() {
                Ok(c) => Some(c),
                Err(_) => return,
            }
        } else {
            match cmds.try_recv() {
                Ok(c) => Some(c),
                Err(TryRecvError::Empty) => None,
                Err(TryRecvError::Disconnected) => return,
            }
        };
        if let Some(cmd) = cmd {
            let (generation, result, reply) = match cmd {
                Cmd::Seek(g, to, reply) => (g, demuxer.seek(to), reply),
                Cmd::Active(g, streams, reply) => (g, demuxer.set_active_streams(&streams), reply),
            };
            if generation != epoch {
                lock(&gauge).forget_timeline();
            } else {
                let mut fill = lock(&gauge);
                fill.incoming.relock();
                fill.outgoing.relock();
            }
            epoch = generation;
            done = false;
            match reply {
                Some(reply) => {
                    let _ = reply.send(result);
                }
                None => {
                    if let Err(e) = result {
                        done = true;
                        if out.send((epoch, Err(e), Duration::ZERO)).is_err() {
                            return;
                        }
                    }
                }
            }
            continue;
        }
        if !wait_for_room(&gauge, budget) {
            return;
        }
        let started = Instant::now();
        lock(&gauge).reading_since = Some(started);
        let item = demuxer.read();
        let elapsed = started.elapsed();
        done = !matches!(item, Ok(Some(_)));
        {
            let mut fill = lock(&gauge);
            fill.bytes += size_of(&item);
            fill.queued += 1;
            fill.read += size_of(&item) as u64;
            fill.live = demuxer.is_live();
            fill.fixed = !demuxer.can_seek();
            fill.reading_since = None;
            fill.busy += elapsed;
            fill.longest_read = fill.longest_read.max(elapsed);
            fill.arrivals += 1;
            fill.finished = done;
            if let Ok(Some(p)) = &item {
                fill.incoming.add(p, &info);
            }
        }
        if out.send((epoch, item, elapsed)).is_err() {
            return;
        }
    }
}

pub struct ReadAhead {
    info: ContainerInfo,
    hls: Option<crate::media_info::HlsCounters>,
    epoch: u64,
    cmds: Sender<Cmd>,
    out: Receiver<Item>,
    gauge: Gauge,
    peeked: Option<Read>,
    ended: bool,
    gone: bool,
    starved: u64,
    checked: bool,
    last_elapsed: Duration,
    budget: usize,
    refilling: bool,
    ran_dry: bool,
}

impl ReadAhead {
    pub fn spawn(inner: Box<dyn Demuxer>) -> ReadAhead {
        let budget = budget_for(inner.info());
        Self::with_budget(inner, budget)
    }

    pub fn spawn_checked(inner: Box<dyn Demuxer>) -> ReadAhead {
        let mut ahead = Self::spawn(inner);
        ahead.checked = true;
        ahead
    }

    pub fn with_budget(inner: Box<dyn Demuxer>, budget: usize) -> ReadAhead {
        let info = inner.info().clone();
        let (cmd_tx, cmd_rx) = channel();
        let (out_tx, out_rx) = channel();
        let fill = Fill {
            live: inner.is_live(),
            fixed: !inner.can_seek(),
            ..Fill::default()
        };
        let gauge: Gauge = Arc::new((Mutex::new(fill), Condvar::new()));
        let hls = inner.hls();
        let shared = gauge.clone();
        let spawned = std::thread::Builder::new()
            .name("demux-read".into())
            .spawn(move || run(inner, cmd_rx, out_tx, shared, budget));
        ReadAhead {
            info,
            hls,
            epoch: 0,
            cmds: cmd_tx,
            out: out_rx,
            gauge,
            peeked: None,
            ended: false,
            gone: spawned.is_err(),
            starved: 0,
            checked: false,
            last_elapsed: Duration::ZERO,
            budget,
            refilling: false,
            ran_dry: false,
        }
    }

    pub fn fill(&self) -> ReadAheadFill {
        let fill = lock(&self.gauge);
        ReadAheadFill {
            buffered_bytes: fill.bytes as u64,
            read_bytes: fill.read,
            dry: self.starved,
            budget_bytes: self.budget as u64,
        }
    }

    pub fn arrivals(&self) -> u64 {
        lock(&self.gauge).arrivals
    }

    pub fn rebuffer(&mut self) {
        if !self.ran_dry {
            self.ran_dry = true;
            let mut fill = lock(&self.gauge);
            fill.mark = fill.incoming.total;
            fill.busy = Duration::ZERO;
        }
        self.refilling = true;
    }

    pub fn refill(&mut self) -> Option<u8> {
        if !self.refilling {
            return None;
        }
        let (arrival, bytes, held, finished, live, taken) = {
            let fill = lock(&self.gauge);
            (
                fill.arrival(),
                fill.bytes,
                fill.held(),
                fill.finished,
                fill.live,
                fill.outgoing.last_us,
            )
        };
        let remaining = self.info.duration.filter(|_| !live).map(|d| {
            let at = taken.map_or(Duration::ZERO, |us| {
                Duration::from_micros(us.max(0) as u64).saturating_sub(self.info.origin())
            });
            d.saturating_sub(at)
        });
        let target = refill_target(&arrival, remaining);
        let room = held as f64 / self.budget as f64;
        let media = if arrival.buffered.is_zero() {
            0.0
        } else {
            arrival.buffered.as_secs_f64() / target.as_secs_f64()
        };
        let progress = media.max(room);
        if finished || self.gone || progress >= 1.0 {
            self.refilling = false;
            tracing::info!(
                "refilled {:.2} s ({bytes} bytes) for a target of {:.2} s: longest gap {:.2} s, {:.2} s of media in {:.2} s of reading",
                arrival.buffered.as_secs_f64(),
                target.as_secs_f64(),
                arrival.longest_gap.as_secs_f64(),
                arrival.arrived.as_secs_f64(),
                arrival.busy.as_secs_f64(),
            );
            return None;
        }
        Some((progress * 100.0).clamp(1.0, 99.0) as u8)
    }

    pub fn try_read(&mut self) -> Option<Read> {
        if self.peeked.is_none() && !self.gone {
            self.peeked = self.take_current(false);
            if self.peeked.is_none() {
                self.starved += 1;
            }
        }
        if self.gone && self.peeked.is_none() {
            return Some(Err(stopped()));
        }
        self.peeked.take()
    }

    pub fn has_packet(&mut self) -> bool {
        if self.peeked.is_some() || self.gone {
            return true;
        }
        self.peeked = self.take_current(false);
        if self.peeked.is_none() {
            self.starved += 1;
        }
        self.peeked.is_some()
    }

    fn release(&self, bytes: usize) {
        let mut fill = lock(&self.gauge);
        fill.bytes = fill.bytes.saturating_sub(bytes);
        fill.queued = fill.queued.saturating_sub(1);
        self.gauge.1.notify_one();
    }

    fn take_current(&mut self, block: bool) -> Option<Read> {
        if let Some(p) = self.peeked.take() {
            return Some(p);
        }
        if self.ended {
            return Some(Ok(None));
        }
        loop {
            let got = if block {
                self.out.recv().map_err(|_| TryRecvError::Disconnected)
            } else {
                self.out.try_recv()
            };
            match got {
                Ok((generation, item, elapsed)) => {
                    self.release(size_of(&item));
                    if generation == self.epoch {
                        if let Ok(Some(p)) = &item {
                            lock(&self.gauge).outgoing.add(p, &self.info);
                        }
                        self.ended = !matches!(item, Ok(Some(_)));
                        self.last_elapsed = elapsed;
                        return Some(item);
                    }
                }
                Err(TryRecvError::Empty) => return None,
                Err(TryRecvError::Disconnected) => {
                    self.gone = true;
                    return Some(Err(stopped()));
                }
            }
        }
    }

    fn restart(&mut self, cmd: impl FnOnce(u64, Option<Reply>) -> Cmd) -> Result<(), MediaError> {
        self.epoch += 1;
        self.peeked = None;
        self.ended = false;
        self.refilling = false;
        self.ran_dry = false;
        while let Ok((_, item, _)) = self.out.try_recv() {
            self.release(size_of(&item));
        }
        let (reply, answer) = if self.checked {
            let (tx, rx) = sync_channel(1);
            (Some(tx), Some(rx))
        } else {
            (None, None)
        };
        if self.cmds.send(cmd(self.epoch, reply)).is_err() {
            self.gone = true;
            return Err(stopped());
        }
        match answer {
            Some(rx) => loop {
                match rx.recv_timeout(ROOM_POLL) {
                    Ok(result) => return result,
                    Err(RecvTimeoutError::Disconnected) => return Err(stopped()),
                    Err(RecvTimeoutError::Timeout) => {}
                }
                while let Ok((_, item, _)) = self.out.try_recv() {
                    self.release(size_of(&item));
                }
            },
            None => Ok(()),
        }
    }
}

pub(crate) fn live_seek_refused() -> MediaError {
    MediaError::Seek("a live stream cannot seek".into())
}

fn stopped() -> MediaError {
    MediaError::Decode("the stream reader stopped".into())
}

impl Drop for ReadAhead {
    fn drop(&mut self) {
        lock(&self.gauge).closed = true;
        self.gauge.1.notify_all();
    }
}

impl Demuxer for ReadAhead {
    fn info(&self) -> &ContainerInfo {
        &self.info
    }

    fn read(&mut self) -> Read {
        if self.gone && self.peeked.is_none() {
            return Err(stopped());
        }
        self.take_current(true).unwrap_or(Ok(None))
    }

    fn can_seek(&self) -> bool {
        !lock(&self.gauge).fixed
    }

    fn is_live(&self) -> bool {
        lock(&self.gauge).live
    }

    fn seek(&mut self, position: Duration) -> Result<(), MediaError> {
        if !self.can_seek() {
            return Err(live_seek_refused());
        }
        self.restart(|g, reply| Cmd::Seek(g, position, reply))
    }

    fn set_active_streams(&mut self, streams: &[usize]) -> Result<(), MediaError> {
        let streams = streams.to_vec();
        if self.is_live() {
            return self
                .cmds
                .send(Cmd::Active(self.epoch, streams, None))
                .map_err(|_| stopped());
        }
        self.restart(|g, reply| Cmd::Active(g, streams, reply))
    }

    fn bytes_read(&self) -> Option<u64> {
        Some(lock(&self.gauge).read)
    }

    fn last_read_elapsed(&self) -> Option<Duration> {
        Some(self.last_elapsed)
    }

    fn hls(&self) -> Option<crate::media_info::HlsCounters> {
        self.hls.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::media_backend::PacketPayload;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::Instant;

    struct Bytes(Vec<u8>);

    impl PacketPayload for Bytes {
        fn bytes(&self) -> &[u8] {
            &self.0
        }
        fn as_any(&self) -> &dyn std::any::Any {
            self
        }
        fn as_any_mut(&mut self) -> &mut dyn std::any::Any {
            self
        }
    }

    struct Counting {
        info: ContainerInfo,
        size: usize,
        left: Option<u64>,
        at: Duration,
        reads: Arc<AtomicU64>,
    }

    impl Counting {
        fn endless(size: usize) -> Counting {
            Counting {
                info: ContainerInfo::default(),
                size,
                left: None,
                at: Duration::ZERO,
                reads: Arc::new(AtomicU64::new(0)),
            }
        }
    }

    impl Demuxer for Counting {
        fn info(&self) -> &ContainerInfo {
            &self.info
        }

        fn read(&mut self) -> Result<Option<Packet>, MediaError> {
            if let Some(left) = self.left.as_mut() {
                if *left == 0 {
                    return Ok(None);
                }
                *left -= 1;
            }
            self.reads.fetch_add(1, Ordering::SeqCst);
            Ok(Some(Packet {
                stream: 0,
                pts: Some(self.at.as_micros() as i64),
                dts: None,
                duration: 0,
                keyframe: true,
                payload: Box::new(Bytes(vec![0; self.size])),
            }))
        }

        fn seek(&mut self, position: Duration) -> Result<(), MediaError> {
            self.at = position;
            Ok(())
        }

        fn set_active_streams(&mut self, _streams: &[usize]) -> Result<(), MediaError> {
            Ok(())
        }
    }

    fn wait_until(mut done: impl FnMut() -> bool) {
        let start = Instant::now();
        while !done() && start.elapsed() < Duration::from_secs(5) {
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    #[test]
    fn reading_ahead_stops_at_the_byte_budget_and_resumes_as_packets_are_taken() {
        let budget = 1 << 20;
        let packet = 64 << 10;
        let mut d = ReadAhead::with_budget(Box::new(Counting::endless(packet)), budget);
        wait_until(|| d.fill().buffered_bytes as usize >= budget);
        std::thread::sleep(Duration::from_millis(50));
        assert!(d.fill().buffered_bytes as usize <= budget + packet);
        for _ in 0..8 {
            assert!(matches!(d.read(), Ok(Some(_))));
        }
        wait_until(|| d.fill().buffered_bytes as usize >= budget);
        let buffered = d.fill().buffered_bytes as usize;
        assert!((budget..=budget + packet).contains(&buffered), "{buffered}");
    }

    #[test]
    fn packets_from_before_a_seek_are_thrown_away() {
        let mut d = ReadAhead::with_budget(Box::new(Counting::endless(1024)), 1 << 20);
        wait_until(|| d.fill().buffered_bytes > 0);
        assert_eq!(d.read().unwrap().unwrap().pts, Some(0));
        d.seek(Duration::from_secs(7)).unwrap();
        for _ in 0..20 {
            let p = d.read().unwrap().unwrap();
            assert_eq!(p.pts, Some(7_000_000));
        }
    }

    #[test]
    fn the_end_of_the_file_arrives_after_the_last_packet() {
        let mut inner = Counting::endless(16);
        inner.left = Some(3);
        let mut d = ReadAhead::spawn(Box::new(inner));
        for _ in 0..3 {
            assert!(matches!(d.read(), Ok(Some(_))));
        }
        assert!(matches!(d.read(), Ok(None)));
    }

    #[test]
    fn reads_after_the_end_keep_returning_the_end_until_a_seek() {
        let mut inner = Counting::endless(16);
        inner.left = Some(1);
        let d = ReadAhead::spawn(Box::new(inner));
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let mut d = d;
            let first = d.read().map(|p| p.is_some());
            let ends: Vec<bool> = (0..3).map(|_| matches!(d.read(), Ok(None))).collect();
            d.seek(Duration::from_secs(2)).ok();
            let after_seek = d.read().ok().flatten().and_then(|p| p.pts);
            tx.send((first.ok(), ends, after_seek)).ok();
        });
        let (first, ends, after_seek) = rx
            .recv_timeout(Duration::from_secs(5))
            .expect("a read after the end blocked");
        assert_eq!(first, Some(true));
        assert_eq!(ends, vec![true, true, true]);
        assert_eq!(after_seek, None);
    }

    #[test]
    fn a_non_blocking_read_reports_a_dry_buffer_and_counts_it() {
        let mut inner = Counting::endless(16);
        inner.left = Some(0);
        let mut d = ReadAhead::spawn(Box::new(inner));
        let mut got = None;
        wait_until(|| {
            got = d.try_read();
            got.is_some()
        });
        assert!(matches!(got, Some(Ok(None))));
        assert!(d.fill().dry <= 1_000_000);
    }

    struct RefusesSeek(Counting);

    impl Demuxer for RefusesSeek {
        fn info(&self) -> &ContainerInfo {
            self.0.info()
        }
        fn read(&mut self) -> Result<Option<Packet>, MediaError> {
            self.0.read()
        }
        fn seek(&mut self, _: Duration) -> Result<(), MediaError> {
            Err(MediaError::Seek("not seekable".into()))
        }
        fn set_active_streams(&mut self, _: &[usize]) -> Result<(), MediaError> {
            Err(MediaError::Open("refused".into()))
        }
    }

    #[test]
    fn the_refill_target_covers_the_gaps_and_the_shortfall_of_every_measured_link() {
        let secs = Duration::from_secs_f64;
        for share in [0.1, 0.5, 0.9, 1.0, 3.0] {
            for gap in [0.0, 0.05, 1.0, 8.0] {
                for remaining in [None, Some(0.0), Some(30.0), Some(7200.0)] {
                    let arrival = Arrival {
                        buffered: Duration::ZERO,
                        arrived: secs(10.0 * share),
                        busy: secs(10.0),
                        longest_gap: secs(gap),
                    };
                    let target = refill_target(&arrival, remaining.map(secs)).as_secs_f64();
                    let shortfall = remaining.unwrap_or(0.0) * (1.0 - f64::min(share, 1.0));
                    assert!(
                        (target - gap - shortfall).abs() < 1e-6,
                        "share {share} gap {gap} remaining {remaining:?}: {target}"
                    );
                }
            }
        }
        assert_eq!(refill_target(&Arrival::default(), None), Duration::ZERO);
    }

    #[test]
    fn the_budget_follows_the_memory_and_the_stream() {
        let gib = 1u64 << 30;
        for available in [None, Some(0), Some(gib / 8), Some(gib), Some(64 * gib)] {
            for stream in [None, Some(1 << 20), Some(60 * gib)] {
                let budget = read_ahead_budget(available, stream) as u64;
                let share = available
                    .filter(|a| *a > 0)
                    .map_or(UNKNOWN_MEMORY_BUDGET, |a| a / MEMORY_SHARE);
                assert_eq!(budget, stream.map_or(share, |s| s.min(share)));
            }
        }
        assert!(read_ahead_budget(Some(4 * gib), Some(60 * gib)) > 32 << 20);
    }

    #[test]
    fn a_refill_ends_when_the_budget_is_full_whatever_the_target_is() {
        let mut d = ReadAhead::with_budget(Box::new(Counting::endless(1024)), 64 * 1024);
        d.rebuffer();
        let until = Instant::now() + Duration::from_secs(5);
        while d.refill().is_some() {
            assert!(Instant::now() < until);
            std::thread::yield_now();
        }
    }

    #[test]
    fn a_checked_read_ahead_reports_a_refused_seek_and_stream_choice_at_the_call() {
        let mut d = ReadAhead::spawn_checked(Box::new(RefusesSeek(Counting::endless(16))));
        assert!(matches!(
            d.seek(Duration::from_secs(1)),
            Err(MediaError::Seek(_))
        ));
        assert!(matches!(
            d.set_active_streams(&[0]),
            Err(MediaError::Open(_))
        ));
    }

    #[test]
    fn a_checked_read_ahead_accepts_a_seek_and_reads_from_the_new_position() {
        let mut d = ReadAhead::spawn_checked(Box::new(Counting::endless(16)));
        d.seek(Duration::from_secs(3)).unwrap();
        assert_eq!(d.read().unwrap().unwrap().pts, Some(3_000_000));
    }

    struct Live(Counting);

    impl Demuxer for Live {
        fn info(&self) -> &ContainerInfo {
            self.0.info()
        }
        fn read(&mut self) -> Result<Option<Packet>, MediaError> {
            self.0.at += Duration::from_millis(40);
            self.0.read()
        }
        fn seek(&mut self, _: Duration) -> Result<(), MediaError> {
            panic!("a live stream was asked to seek")
        }
        fn set_active_streams(&mut self, _: &[usize]) -> Result<(), MediaError> {
            Ok(())
        }
        fn can_seek(&self) -> bool {
            false
        }
    }

    #[test]
    fn a_live_stream_keeps_what_it_buffered_through_a_seek_and_a_track_change() {
        for spawn in [ReadAhead::spawn, ReadAhead::spawn_checked] {
            let mut d = spawn(Box::new(Live(Counting::endless(16))));
            wait_until(|| d.fill().read_bytes >= 16 * 20);
            assert!(!d.can_seek());
            let mut seen = Vec::new();
            for step in 0..12 {
                if step == 4 {
                    assert!(matches!(
                        d.seek(Duration::from_secs(1)),
                        Err(MediaError::Seek(_))
                    ));
                }
                if step == 8 {
                    d.set_active_streams(&[0, 1]).unwrap();
                }
                seen.push(d.read().unwrap().unwrap().pts.unwrap());
            }
            let expected: Vec<i64> = (1..=12).map(|n| n * 40_000).collect();
            assert_eq!(seen, expected);
        }
    }

    #[test]
    fn the_bytes_read_and_the_time_of_the_last_read_come_from_the_reading_thread() {
        let mut d = ReadAhead::spawn(Box::new(Counting::endless(100)));
        wait_until(|| d.fill().read_bytes >= 300);
        assert!(d.read().unwrap().is_some());
        assert!(d.bytes_read().unwrap() >= 300);
        assert!(d.last_read_elapsed().is_some());
    }
}
