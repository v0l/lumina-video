use std::sync::atomic::{fence, AtomicU32, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

pub const MAX_TAP_CHANNELS: usize = 8;

pub(crate) const SNAPSHOT_ATTEMPTS: usize = 8;
const COPY_ATTEMPTS: usize = 3;

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct TapInfo {
    pub sample_rate: u32,
    pub channels: u16,
    pub media_time: Duration,
    pub dropped: u64,
}

pub(crate) struct TapShared {
    ring: Box<[AtomicU32]>,
    mask: usize,
    capacity_frames: usize,
    written: AtomicU64,
    #[cfg(any(
        test,
        target_os = "macos",
        target_os = "android",
        target_os = "windows",
        all(target_os = "linux", feature = "device-audio")
    ))]
    floor: AtomicU64,
    seq: AtomicU64,
    published: AtomicU64,
    published_floor: AtomicU64,
    end_media_us: AtomicU64,
    sample_rate: AtomicU32,
    channels: AtomicU32,
    speed_bits: AtomicU32,
    #[cfg(test)]
    publishes: AtomicU64,
}

#[derive(Clone, Copy, Default)]
struct Snapshot {
    published: u64,
    floor: u64,
    end_media_us: u64,
    sample_rate: u32,
    channels: u32,
    speed: f32,
}

impl TapShared {
    pub(crate) fn new(capacity_frames: usize) -> Self {
        let capacity_frames = capacity_frames.max(1);
        let len = capacity_frames
            .saturating_mul(MAX_TAP_CHANNELS)
            .next_power_of_two();
        Self {
            ring: (0..len).map(|_| AtomicU32::new(0)).collect(),
            mask: len - 1,
            capacity_frames,
            written: AtomicU64::new(0),
            #[cfg(any(
                test,
                target_os = "macos",
                target_os = "android",
                target_os = "windows",
                all(target_os = "linux", feature = "device-audio")
            ))]
            floor: AtomicU64::new(0),
            seq: AtomicU64::new(0),
            published: AtomicU64::new(0),
            published_floor: AtomicU64::new(0),
            end_media_us: AtomicU64::new(0),
            sample_rate: AtomicU32::new(0),
            channels: AtomicU32::new(0),
            speed_bits: AtomicU32::new(1.0f32.to_bits()),
            #[cfg(test)]
            publishes: AtomicU64::new(0),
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
    pub(crate) fn publish_count(&self) -> u64 {
        self.publishes.load(Ordering::Relaxed)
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
    pub(crate) fn written_samples(&self) -> u64 {
        self.written.load(Ordering::Relaxed)
    }

    #[cfg(any(
        test,
        target_os = "macos",
        target_os = "android",
        target_os = "windows",
        all(target_os = "linux", feature = "device-audio")
    ))]
    #[inline]
    pub(crate) fn push(&self, sample: f32) {
        let at = self.written.load(Ordering::Relaxed);
        if let Some(slot) = self.ring.get(at as usize & self.mask) {
            slot.store(sample.to_bits(), Ordering::Relaxed);
        }
        self.written.store(at + 1, Ordering::Release);
    }

    #[cfg(any(
        test,
        target_os = "macos",
        target_os = "android",
        target_os = "windows",
        all(target_os = "linux", feature = "device-audio")
    ))]
    pub(crate) fn restart(&self) {
        self.floor
            .store(self.written.load(Ordering::Relaxed), Ordering::Relaxed);
    }

    #[cfg(any(
        test,
        target_os = "macos",
        target_os = "android",
        target_os = "windows",
        all(target_os = "linux", feature = "device-audio")
    ))]
    pub(crate) fn publish(&self, sample_rate: u32, channels: u32, end_media_us: u64, speed: f32) {
        #[cfg(test)]
        self.publishes.fetch_add(1, Ordering::Relaxed);
        let seq = self.seq.load(Ordering::Relaxed);
        self.seq.store(seq.wrapping_add(1), Ordering::Relaxed);
        fence(Ordering::Release);
        self.published
            .store(self.written.load(Ordering::Relaxed), Ordering::Relaxed);
        self.published_floor
            .store(self.floor.load(Ordering::Relaxed), Ordering::Relaxed);
        self.end_media_us.store(end_media_us, Ordering::Relaxed);
        self.sample_rate.store(sample_rate, Ordering::Relaxed);
        self.channels.store(channels, Ordering::Relaxed);
        self.speed_bits.store(speed.to_bits(), Ordering::Relaxed);
        self.seq.store(seq.wrapping_add(2), Ordering::Release);
    }

    fn snapshot(&self) -> Snapshot {
        let mut last = Snapshot::default();
        for _ in 0..SNAPSHOT_ATTEMPTS {
            let before = self.seq.load(Ordering::Acquire);
            last = Snapshot {
                published: self.published.load(Ordering::Relaxed),
                floor: self.published_floor.load(Ordering::Relaxed),
                end_media_us: self.end_media_us.load(Ordering::Relaxed),
                sample_rate: self.sample_rate.load(Ordering::Relaxed),
                channels: self.channels.load(Ordering::Relaxed),
                speed: f32::from_bits(self.speed_bits.load(Ordering::Relaxed)),
            };
            fence(Ordering::Acquire);
            if before & 1 == 0 && before == self.seq.load(Ordering::Relaxed) {
                break;
            }
        }
        last
    }
}

pub struct AudioTap {
    shared: Arc<TapShared>,
    last_read: u64,
    dropped: u64,
}

impl AudioTap {
    pub(crate) fn new(shared: Arc<TapShared>) -> Self {
        Self {
            shared,
            last_read: 0,
            dropped: 0,
        }
    }

    pub fn capacity_frames(&self) -> usize {
        self.shared.capacity_frames
    }

    pub fn read_latest(&mut self, frames: usize, out: &mut Vec<f32>) -> TapInfo {
        out.clear();
        let shared = &self.shared;
        let snap = shared.snapshot();
        let mut info = TapInfo {
            sample_rate: snap.sample_rate,
            channels: snap.channels as u16,
            media_time: Duration::ZERO,
            dropped: self.dropped,
        };
        let channels = u64::from(snap.channels);
        if channels == 0 || snap.sample_rate == 0 {
            return info;
        }
        let capacity = shared.capacity_frames as u64;
        let since = self.last_read.max(snap.floor);
        let fresh_frames = snap.published.saturating_sub(since) / channels;
        if fresh_frames > capacity {
            self.dropped += fresh_frames - capacity;
            info.dropped = self.dropped;
        }
        let available = snap.published.saturating_sub(snap.floor) / channels;
        let take = (frames as u64).min(capacity).min(available);
        if take == 0 {
            return info;
        }
        let start = snap.published - take * channels;
        let ring_len = shared.ring.len() as u64;
        out.reserve((take * channels) as usize);
        for _ in 0..COPY_ATTEMPTS {
            out.clear();
            out.extend((start..snap.published).map(|n| {
                shared
                    .ring
                    .get(n as usize & shared.mask)
                    .map_or(0.0, |s| f32::from_bits(s.load(Ordering::Relaxed)))
            }));
            fence(Ordering::Acquire);
            if shared.written.load(Ordering::Acquire) - start < ring_len {
                self.last_read = snap.published;
                let span_us = take as f64 * 1_000_000.0 / f64::from(snap.sample_rate)
                    * f64::from(snap.speed.max(0.0));
                info.media_time =
                    Duration::from_micros(snap.end_media_us.saturating_sub(span_us.round() as u64));
                return info;
            }
        }
        out.clear();
        info
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tap(capacity_frames: usize) -> (Arc<TapShared>, AudioTap) {
        let shared = Arc::new(TapShared::new(capacity_frames));
        (shared.clone(), AudioTap::new(shared))
    }

    fn feed(shared: &TapShared, frames: usize, from: usize) {
        for n in from..from + frames {
            shared.push(n as f32);
            shared.push(-(n as f32));
        }
    }

    #[test]
    fn nothing_is_returned_before_the_audio_thread_publishes() {
        let (shared, mut reader) = tap(64);
        feed(&shared, 10, 0);
        let mut out = Vec::new();
        let info = reader.read_latest(10, &mut out);
        assert!(out.is_empty());
        assert_eq!(info.channels, 0);
    }

    #[test]
    fn the_latest_frames_come_back_in_order_with_the_media_time_of_the_first() {
        let (shared, mut reader) = tap(128);
        feed(&shared, 100, 0);
        shared.publish(1000, 2, 100_000, 1.0);
        let mut out = Vec::new();
        let info = reader.read_latest(10, &mut out);
        assert_eq!(info.sample_rate, 1000);
        assert_eq!(info.channels, 2);
        assert_eq!(out.len(), 20);
        assert_eq!(out.first().copied(), Some(90.0));
        assert_eq!(out.get(1).copied(), Some(-90.0));
        assert_eq!(info.media_time, Duration::from_millis(90));
        assert_eq!(info.dropped, 0);
    }

    #[test]
    fn a_read_never_returns_more_than_the_capacity() {
        let (shared, mut reader) = tap(16);
        feed(&shared, 100, 0);
        shared.publish(1000, 2, 100_000, 1.0);
        let mut out = Vec::new();
        reader.read_latest(1000, &mut out);
        assert_eq!(out.len(), 32);
    }

    #[test]
    fn frames_lost_between_reads_are_counted_once() {
        let (shared, mut reader) = tap(16);
        let mut out = Vec::new();
        feed(&shared, 20, 0);
        shared.publish(1000, 2, 20_000, 1.0);
        assert_eq!(reader.read_latest(16, &mut out).dropped, 4);
        assert_eq!(reader.read_latest(16, &mut out).dropped, 4);
        feed(&shared, 10, 20);
        shared.publish(1000, 2, 30_000, 1.0);
        assert_eq!(reader.read_latest(16, &mut out).dropped, 4);
    }

    #[test]
    fn a_restart_hides_samples_from_before_it() {
        let (shared, mut reader) = tap(64);
        feed(&shared, 50, 0);
        shared.restart();
        feed(&shared, 5, 50);
        shared.publish(1000, 2, 5_000, 1.0);
        let mut out = Vec::new();
        reader.read_latest(64, &mut out);
        assert_eq!(out.len(), 10);
        assert_eq!(out.first().copied(), Some(50.0));
    }

    #[test]
    fn a_writer_racing_the_reader_never_yields_a_torn_window() {
        let (shared, mut reader) = tap(256);
        let writer = shared.clone();
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let flag = stop.clone();
        let thread = std::thread::spawn(move || {
            let mut n = 0usize;
            while !flag.load(Ordering::Relaxed) {
                feed(&writer, 64, n);
                n += 64;
                writer.publish(48_000, 2, n as u64, 1.0);
            }
        });
        let mut out = Vec::new();
        for _ in 0..20_000 {
            reader.read_latest(200, &mut out);
            for pair in out.chunks(2) {
                if let [a, b] = pair {
                    assert_eq!(*a, -*b);
                }
            }
            for pair in out.windows(2).step_by(2).collect::<Vec<_>>().windows(2) {
                if let ([a, _], [b, _]) = (pair[0], pair[1]) {
                    assert_eq!(*b, *a + 1.0);
                }
            }
        }
        stop.store(true, Ordering::Relaxed);
        thread.join().unwrap();
    }
}
