use std::sync::mpsc::{
    channel, sync_channel, Receiver, RecvTimeoutError, Sender, SyncSender, TryRecvError,
};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use crate::media_backend::{ContainerInfo, Demuxer, MediaError, Packet, StreamKind};

pub const PACKETS_PER_POLL: usize = 64;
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
    timeline_bytes: u64,
    budget: usize,
    memory: MemoryReading,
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
        self.timeline_bytes = 0;
    }

    fn target(&self, info: &ContainerInfo) -> (Arrival, Duration) {
        let arrival = self.arrival();
        let remaining = info.duration.filter(|_| !self.live).map(|d| {
            let at = self.outgoing.last_us.map_or(Duration::ZERO, |us| {
                Duration::from_micros(us.max(0) as u64).saturating_sub(info.origin())
            });
            d.saturating_sub(at)
        });
        (arrival, refill_target(&arrival, remaining))
    }

    fn need(&self, info: &ContainerInfo) -> u64 {
        let media = self.incoming.total.as_secs_f64();
        let rate = if media > 0.0 {
            Some(self.timeline_bytes as f64 / media)
        } else {
            declared_rate(info)
        };
        rate.map_or(0, |r| (self.target(info).1.as_secs_f64() * r) as u64)
    }

    fn floor(&self) -> u64 {
        let mean = self.read.checked_div(self.arrivals).unwrap_or(0);
        mean.saturating_add(std::mem::size_of::<Item>() as u64)
            .saturating_mul(PACKETS_PER_POLL as u64)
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

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct MemoryReading {
    pub available: Option<u64>,
    pub held: Option<u64>,
}

pub fn wanted_bytes(measured: u64, live: bool, memory: MemoryReading) -> u64 {
    if live && memory.available.is_some() {
        u64::MAX
    } else {
        measured
    }
}

pub fn read_ahead_budget(need: u64, floor: u64, memory: MemoryReading, own: u64) -> usize {
    let ceiling = memory.available.map_or(u64::MAX, |a| {
        a.saturating_add(own)
            .saturating_sub(memory.held.unwrap_or(0).saturating_sub(own))
    });
    usize::try_from(need.min(ceiling).max(floor)).unwrap_or(usize::MAX)
}

#[cfg(not(target_arch = "wasm32"))]
struct Memory(Option<sysinfo::System>);

#[cfg(not(target_arch = "wasm32"))]
impl Memory {
    fn new() -> Memory {
        Memory(sysinfo::System::new().ok())
    }

    fn read(&mut self) -> MemoryReading {
        let Some(system) = self.0.as_mut() else {
            return MemoryReading::default();
        };
        system.refresh_memory();
        let held = sysinfo::get_current_pid().ok().and_then(|pid| {
            system.refresh_processes_specifics(
                sysinfo::ProcessesToUpdate::Some(&[pid]),
                false,
                sysinfo::ProcessRefreshKind::nothing().with_memory(),
            );
            system.process(pid).map(|p| p.memory())
        });
        MemoryReading {
            available: Some(system.available_memory()).filter(|a| *a > 0),
            held,
        }
    }
}

#[cfg(target_arch = "wasm32")]
struct Memory;

#[cfg(target_arch = "wasm32")]
impl Memory {
    fn new() -> Memory {
        Memory
    }

    fn read(&mut self) -> MemoryReading {
        MemoryReading::default()
    }
}

fn declared_rate(info: &ContainerInfo) -> Option<f64> {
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
    (bits > 0).then(|| bits as f64 / 8.0)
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

enum Limit {
    Fixed(usize),
    Measured {
        memory: Box<Memory>,
        last: Option<(Instant, MemoryReading)>,
    },
}

impl Limit {
    fn budget(&mut self, gauge: &Gauge, info: &ContainerInfo) -> usize {
        let (memory, last) = match self {
            Limit::Fixed(bytes) => {
                lock(gauge).budget = *bytes;
                return *bytes;
            }
            Limit::Measured { memory, last } => (memory, last),
        };
        let (measured, live, floor, own) = {
            let fill = lock(gauge);
            (fill.need(info), fill.live, fill.floor(), fill.held() as u64)
        };
        let reading = (live || measured > floor).then(|| match last {
            Some((at, reading)) if at.elapsed() < ROOM_POLL => *reading,
            _ => {
                let reading = memory.read();
                *last = Some((Instant::now(), reading));
                reading
            }
        });
        let memory = reading.unwrap_or_default();
        let need = wanted_bytes(measured, live, memory);
        let budget = read_ahead_budget(need, floor, memory, own);
        let mut fill = lock(gauge);
        fill.budget = budget;
        if let Some(reading) = reading {
            fill.memory = reading;
        }
        budget
    }
}

fn wait_for_room(
    gauge: &Gauge,
    limit: &mut Limit,
    info: &ContainerInfo,
    switching: Option<&crate::media_info::VariantControl>,
) -> bool {
    loop {
        let wanted = limit.budget(gauge, info);
        let cap = switching.and_then(|v| v.read_ahead_cap());
        let budget = cap.map_or(wanted, |cap| cap.min(wanted));
        let mut fill = lock(gauge);
        fill.budget = budget;
        if fill.closed {
            return false;
        }
        if fill.queued == 0 || fill.held() < budget {
            return true;
        }
        drop(
            gauge
                .1
                .wait_timeout(fill, ROOM_POLL)
                .unwrap_or_else(|e| e.into_inner()),
        );
    }
}

fn run(
    mut demuxer: Box<dyn Demuxer>,
    cmds: Receiver<Cmd>,
    out: Sender<Item>,
    gauge: Gauge,
    mut limit: Limit,
) {
    let info = demuxer.info().clone();
    let mut epoch = 0;
    let mut done = false;
    let switching = demuxer.variants().filter(|_| !demuxer.is_live());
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
        if !wait_for_room(&gauge, &mut limit, &info, switching.as_ref()) {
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
            fill.timeline_bytes += size_of(&item) as u64;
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
    variants: Option<crate::media_info::VariantControl>,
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
    refilling: bool,
    ran_dry: bool,
}

impl ReadAhead {
    pub fn spawn(inner: Box<dyn Demuxer>) -> ReadAhead {
        Self::with_limit(
            inner,
            Limit::Measured {
                memory: Box::new(Memory::new()),
                last: None,
            },
        )
    }

    pub fn spawn_checked(inner: Box<dyn Demuxer>) -> ReadAhead {
        let mut ahead = Self::spawn(inner);
        ahead.checked = true;
        ahead
    }

    pub fn with_budget(inner: Box<dyn Demuxer>, budget: usize) -> ReadAhead {
        Self::with_limit(inner, Limit::Fixed(budget))
    }

    fn with_limit(inner: Box<dyn Demuxer>, limit: Limit) -> ReadAhead {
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
        let variants = inner.variants();
        let shared = gauge.clone();
        let spawned = std::thread::Builder::new()
            .name("demux-read".into())
            .spawn(move || run(inner, cmd_rx, out_tx, shared, limit));
        ReadAhead {
            info,
            hls,
            variants,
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
            budget_bytes: fill.budget as u64,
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
        let (arrival, target, bytes, held, budget, memory, finished) = {
            let fill = lock(&self.gauge);
            let (arrival, target) = fill.target(&self.info);
            (
                arrival,
                target,
                fill.bytes,
                fill.held(),
                fill.budget,
                fill.memory,
                fill.finished,
            )
        };
        let room = held as f64 / budget.max(1) as f64;
        let media = if arrival.buffered.is_zero() {
            0.0
        } else {
            arrival.buffered.as_secs_f64() / target.as_secs_f64()
        };
        let progress = media.max(room);
        if finished || self.gone || progress >= 1.0 {
            self.refilling = false;
            tracing::info!(
                "refilled {:.2} s ({bytes} bytes) for a target of {:.2} s: longest gap {:.2} s, {:.2} s of media in {:.2} s of reading, budget {budget} bytes, {memory:?}",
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

    fn variants(&self) -> Option<crate::media_info::VariantControl> {
        self.variants.clone()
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
    fn the_budget_is_the_measured_need_within_the_memory_left() {
        let mb = 1_000_000u64;
        let memory = |available: Option<u64>, held: Option<u64>| MemoryReading { available, held };
        for (reading, ceiling) in [
            (memory(Some(mb), Some(900 * mb)), 0),
            (memory(Some(352 * mb), Some(228 * mb)), 124 * mb),
            (memory(Some(1 << 40), Some(228 * mb)), (1 << 40) - 228 * mb),
            (memory(Some(352 * mb), None), 352 * mb),
            (memory(None, Some(228 * mb)), u64::MAX),
            (memory(None, None), u64::MAX),
        ] {
            for need in [0, 7 * mb, 500 * mb, 1 << 50] {
                for floor in [0, mb] {
                    let budget = read_ahead_budget(need, floor, reading, 0) as u64;
                    assert_eq!(budget, need.min(ceiling).max(floor), "{reading:?} {need}");
                }
            }
        }
        let filling = memory(Some(252 * mb), Some(328 * mb));
        assert_eq!(
            read_ahead_budget(1 << 50, 0, filling, 100 * mb) as u64,
            124 * mb
        );
    }

    #[test]
    fn the_need_follows_the_measured_target_at_the_stream_byte_rate() {
        let rate = 7_750_000;
        let secs = Duration::from_secs;
        for (duration, busy, gap, target) in [
            (Some(secs(7200)), 10, 2, 2),
            (Some(secs(7200)), 20, 2, 3602),
            (None, 20, 2, 2),
            (None, 10, 0, 0),
        ] {
            let info = ContainerInfo {
                duration,
                ..ContainerInfo::default()
            };
            let fill = Fill {
                incoming: Timeline {
                    total: secs(10),
                    ..Timeline::default()
                },
                timeline_bytes: 10 * rate,
                busy: secs(busy),
                longest_read: secs(gap),
                ..Fill::default()
            };
            assert_eq!(fill.need(&info), target * rate, "{duration:?} {busy} {gap}");
        }
    }

    #[test]
    fn only_a_live_source_with_readable_memory_wants_more_than_the_measured_need() {
        let known = MemoryReading {
            available: Some(1 << 20),
            held: None,
        };
        for (live, memory, wanted) in [
            (true, known, u64::MAX),
            (true, MemoryReading::default(), 7),
            (false, known, 7),
            (false, MemoryReading::default(), 7),
        ] {
            assert_eq!(wanted_bytes(7, live, memory), wanted, "{live} {memory:?}");
        }
    }

    struct OnAir(Counting);

    impl Demuxer for OnAir {
        fn info(&self) -> &ContainerInfo {
            self.0.info()
        }
        fn read(&mut self) -> Result<Option<Packet>, MediaError> {
            self.0.read()
        }
        fn seek(&mut self, position: Duration) -> Result<(), MediaError> {
            self.0.seek(position)
        }
        fn set_active_streams(&mut self, streams: &[usize]) -> Result<(), MediaError> {
            self.0.set_active_streams(streams)
        }
        fn is_live(&self) -> bool {
            true
        }
    }

    #[test]
    fn a_live_source_is_read_as_it_publishes_however_far_behind_the_player_is() {
        let published = 40 * PACKETS_PER_POLL;
        let mut inner = Counting::endless(1024);
        inner.left = Some(published as u64);
        let d = ReadAhead::spawn(Box::new(OnAir(inner)));
        wait_until(|| d.fill().buffered_bytes as usize == published * 1024);
    }

    #[test]
    fn a_measured_read_ahead_reads_one_poll_of_packets_when_no_gap_needs_more() {
        let mut d = ReadAhead::spawn(Box::new(Counting::endless(1024)));
        wait_until(|| d.fill().buffered_bytes as usize >= PACKETS_PER_POLL * 1024);
        assert!(d.has_packet());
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
