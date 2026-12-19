use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use crate::audio::AudioHandle;
use crate::audio_ring_buffer::{ReadSample, RingBufferConsumer};
use crate::packet_audio::Transport;

pub const BLOCK_DURATION: Duration = Duration::from_millis(20);
const IDLE_WAIT: Duration = Duration::from_millis(2);
const BUSY_WAIT: Duration = Duration::from_millis(5);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PcmOffer {
    Taken,
    Busy,
}

pub trait PlatformPcmSink: Send {
    fn offer(&mut self, pcm_s16le: &[u8], pts: Duration) -> Result<PcmOffer, String>;
    fn restart(&mut self);
    fn position(&mut self) -> Option<Duration> {
        None
    }
}

pub struct FeedPace {
    lead: Duration,
    first_pts: Option<Duration>,
    played: Duration,
    last_tick: Option<Duration>,
}

impl FeedPace {
    pub fn new(lead: Duration) -> Self {
        Self {
            lead,
            first_pts: None,
            played: Duration::ZERO,
            last_tick: None,
        }
    }

    pub fn tick(&mut self, now: Duration, playing: bool) {
        if let (Some(last), true, true) = (self.last_tick, playing, self.first_pts.is_some()) {
            self.played += now.saturating_sub(last);
        }
        self.last_tick = Some(now);
    }

    pub fn restart(&mut self) {
        self.first_pts = None;
        self.played = Duration::ZERO;
    }

    pub fn allows(&mut self, pts: Duration, platform: Option<Duration>) -> bool {
        let first = *self.first_pts.get_or_insert(pts);
        let by_wall = first + self.played;
        let reference = platform.map_or(by_wall, |p| p.max(by_wall));
        pts <= reference + self.lead
    }
}

pub struct PcmBlocks {
    consumer: RingBufferConsumer,
    handle: AudioHandle,
    rate: u32,
    channels: usize,
    block_frames: usize,
    frames_out: u64,
    pending: Option<(Vec<u8>, Duration)>,
    restarted: bool,
}

pub fn s16(sample: f32) -> i16 {
    (sample.clamp(-1.0, 1.0) * f32::from(i16::MAX)).round() as i16
}

impl PcmBlocks {
    pub fn new(
        consumer: RingBufferConsumer,
        handle: AudioHandle,
        rate: u32,
        channels: u16,
    ) -> Self {
        let rate = rate.max(1);
        let block_frames =
            ((u128::from(rate) * BLOCK_DURATION.as_micros()) / 1_000_000).max(1) as usize;
        Self {
            consumer,
            handle,
            rate,
            channels: usize::from(channels).max(1),
            block_frames,
            frames_out: 0,
            pending: None,
            restarted: false,
        }
    }

    fn pts(&self) -> Option<Duration> {
        let base = self.handle.audio_base_pts()?;
        let micros = u128::from(self.frames_out) * 1_000_000 / u128::from(self.rate);
        Some(base + Duration::from_micros(micros as u64))
    }

    pub fn take_restart(&mut self) -> bool {
        std::mem::take(&mut self.restarted)
    }

    pub fn next(&mut self) -> Option<(Vec<u8>, Duration)> {
        if let Some(block) = self.pending.take() {
            return Some(block);
        }
        self.consumer.set_frame_channels(self.channels);
        let mut bytes = Vec::with_capacity(self.block_frames * self.channels * 2);
        let mut frames = 0;
        'frames: while frames < self.block_frames {
            let mut frame = [0i16; 8];
            for slot in frame.iter_mut().take(self.channels) {
                match self.consumer.read_sample() {
                    ReadSample::Sample(s) => *slot = s16(s * self.handle.effective_volume()),
                    ReadSample::Flushed => {
                        self.consumer.acknowledge_flush();
                        self.handle.reset_samples_played();
                        self.handle.note_flush_applied();
                        self.frames_out = 0;
                        self.restarted = true;
                        return None;
                    }
                    ReadSample::Empty => break 'frames,
                }
            }
            for value in frame.iter().take(self.channels) {
                bytes.extend_from_slice(&value.to_le_bytes());
            }
            frames += 1;
        }
        if frames == 0 {
            return None;
        }
        let pts = self.pts()?;
        self.frames_out += frames as u64;
        Some((bytes, pts))
    }

    pub fn taken(&mut self, bytes: usize) {
        self.handle.add_samples_played((bytes / 2) as u64);
    }

    pub fn put_back(&mut self, block: (Vec<u8>, Duration)) {
        self.pending = Some(block);
    }
}

pub struct PlatformOutput {
    playing: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
}

impl PlatformOutput {
    pub fn spawn(
        consumer: RingBufferConsumer,
        handle: AudioHandle,
        rate: u32,
        channels: u16,
        lead: Duration,
        mut sink: Box<dyn PlatformPcmSink>,
    ) -> PlatformOutput {
        let playing = Arc::new(AtomicBool::new(false));
        let stop = Arc::new(AtomicBool::new(false));
        let (p, s) = (playing.clone(), stop.clone());
        let _ = std::thread::Builder::new()
            .name("lumina-platform-audio".into())
            .spawn(move || {
                let mut blocks = PcmBlocks::new(consumer, handle, rate, channels);
                let mut pace = FeedPace::new(lead);
                let began = std::time::Instant::now();
                tracing::info!(
                    "platform audio: PCM is fed at real time, at most {} ms ahead",
                    lead.as_millis()
                );
                while !s.load(Ordering::Acquire) {
                    let playing = p.load(Ordering::Acquire);
                    pace.tick(began.elapsed(), playing);
                    if !playing {
                        std::thread::sleep(IDLE_WAIT);
                        continue;
                    }
                    let next = blocks.next();
                    if blocks.take_restart() {
                        sink.restart();
                        pace.restart();
                    }
                    let Some((bytes, pts)) = next else {
                        std::thread::sleep(IDLE_WAIT);
                        continue;
                    };
                    if !pace.allows(pts, sink.position()) {
                        blocks.put_back((bytes, pts));
                        std::thread::sleep(IDLE_WAIT);
                        continue;
                    }
                    match sink.offer(&bytes, pts) {
                        Ok(PcmOffer::Taken) => blocks.taken(bytes.len()),
                        Ok(PcmOffer::Busy) => {
                            blocks.put_back((bytes, pts));
                            std::thread::sleep(BUSY_WAIT);
                        }
                        Err(e) => {
                            tracing::error!("platform audio sink failed: {e}");
                            return;
                        }
                    }
                }
            });
        PlatformOutput { playing, stop }
    }
}

impl Transport for PlatformOutput {
    fn play(&mut self) {
        self.playing.store(true, Ordering::Release);
    }

    fn pause(&mut self) {
        self.playing.store(false, Ordering::Release);
    }
}

impl Drop for PlatformOutput {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audio_ring_buffer::{audio_ring_buffer, RingBufferConfig, RingBufferProducer};

    const RATE: u32 = 48_000;

    fn rig() -> (RingBufferProducer, PcmBlocks, AudioHandle) {
        let (producer, consumer) = audio_ring_buffer(RingBufferConfig {
            capacity_samples: RATE as usize * 2,
            prefill_samples: 0,
        });
        let handle = AudioHandle::new();
        handle.set_audio_format(RATE, 2);
        (
            producer,
            PcmBlocks::new(consumer, handle.clone(), RATE, 2),
            handle,
        )
    }

    #[test]
    fn samples_become_s16_little_endian_at_full_scale() {
        assert_eq!(s16(1.0), i16::MAX);
        assert_eq!(s16(-1.0), -i16::MAX);
        assert_eq!(s16(4.0), i16::MAX);
        assert_eq!(s16(0.0), 0);
    }

    #[test]
    fn each_block_carries_the_media_time_of_its_first_frame() {
        let (producer, mut blocks, handle) = rig();
        handle.set_audio_base_pts(Duration::from_secs(1345));
        producer.write(&vec![0.5f32; 960 * 2 * 3]);
        let stamps: Vec<Duration> = std::iter::from_fn(|| blocks.next()).map(|b| b.1).collect();
        assert_eq!(
            stamps,
            vec![
                Duration::from_secs(1345),
                Duration::from_secs(1345) + Duration::from_millis(20),
                Duration::from_secs(1345) + Duration::from_millis(40),
            ]
        );
    }

    #[test]
    fn a_block_is_whole_frames_of_two_bytes_per_sample() {
        let (producer, mut blocks, handle) = rig();
        handle.set_audio_base_pts(Duration::ZERO);
        producer.write(&vec![1.0f32; 960 * 2]);
        let (bytes, _) = blocks.next().unwrap();
        assert_eq!(bytes.len(), 960 * 2 * 2);
        assert_eq!(&bytes[..2], &i16::MAX.to_le_bytes());
    }

    #[test]
    fn nothing_goes_out_before_the_audio_base_is_known() {
        let (producer, mut blocks, _handle) = rig();
        producer.write(&vec![0.5f32; 960 * 2]);
        assert_eq!(blocks.next(), None);
    }

    #[test]
    fn a_refused_block_is_offered_again_with_the_same_timestamp() {
        let (producer, mut blocks, handle) = rig();
        handle.set_audio_base_pts(Duration::from_secs(5));
        producer.write(&vec![0.5f32; 960 * 2 * 2]);
        let first = blocks.next().unwrap();
        blocks.put_back(first.clone());
        assert_eq!(blocks.next(), Some(first));
        assert_eq!(
            blocks.next().unwrap().1,
            Duration::from_secs(5) + Duration::from_millis(20)
        );
    }

    #[test]
    fn the_audio_clock_advances_by_what_the_platform_took() {
        let (producer, mut blocks, handle) = rig();
        handle.set_audio_base_pts(Duration::from_secs(10));
        handle.start_playback_epoch();
        producer.write(&vec![0.5f32; 960 * 2 * 2]);
        for _ in 0..2 {
            let (bytes, _) = blocks.next().unwrap();
            blocks.taken(bytes.len());
        }
        assert_eq!(handle.samples_played(), 960 * 2 * 2);
    }

    #[test]
    fn a_sink_that_takes_everything_at_once_is_still_fed_at_real_time() {
        let lead = Duration::from_millis(500);
        let mut pace = FeedPace::new(lead);
        let base = Duration::from_secs(4038);
        let mut sent = 0u32;
        let mut now = Duration::ZERO;
        for _ in 0..10_000 {
            pace.tick(now, true);
            while pace.allows(base + BLOCK_DURATION * sent, None) {
                sent += 1;
            }
            now += Duration::from_millis(1);
        }
        let fed = BLOCK_DURATION * sent;
        assert!(fed >= Duration::from_secs(10), "{fed:?}");
        assert!(fed <= Duration::from_secs(10) + lead + BLOCK_DURATION, "{fed:?}");
    }

    #[test]
    fn a_pause_does_not_earn_feed_time_and_a_seek_starts_the_count_again() {
        let mut pace = FeedPace::new(Duration::from_millis(100));
        let at = |ms| Duration::from_millis(ms);
        pace.tick(at(0), true);
        assert!(pace.allows(at(0), None));
        assert!(!pace.allows(at(200), None));
        pace.tick(at(1000), false);
        pace.tick(at(5000), false);
        assert!(!pace.allows(at(1200), None));
        pace.tick(at(5100), true);
        assert!(pace.allows(at(200), None));
        pace.restart();
        assert!(pace.allows(Duration::from_secs(90), None));
        assert!(!pace.allows(Duration::from_secs(91), None));
    }

    #[test]
    fn a_platform_clock_ahead_of_the_wall_clock_keeps_the_lead_full() {
        let mut pace = FeedPace::new(Duration::from_millis(100));
        pace.tick(Duration::ZERO, true);
        assert!(pace.allows(Duration::ZERO, None));
        let platform = Some(Duration::from_secs(3));
        assert!(pace.allows(Duration::from_millis(3100), platform));
        assert!(!pace.allows(Duration::from_millis(3200), platform));
        let behind = Some(Duration::ZERO);
        pace.tick(Duration::from_secs(2), true);
        assert!(pace.allows(Duration::from_millis(2100), behind));
    }

    #[test]
    fn a_seek_restarts_the_sink_and_counts_time_from_the_new_base() {
        let (producer, mut blocks, handle) = rig();
        handle.set_audio_base_pts(Duration::from_secs(5));
        producer.write(&vec![0.5f32; 960 * 2]);
        blocks.next().unwrap();
        producer.request_flush();
        handle.set_audio_base_pts(Duration::from_secs(90));
        producer.write(&vec![0.5f32; 960 * 2]);
        assert_eq!(blocks.next(), None);
        assert!(blocks.take_restart());
        assert_eq!(blocks.next().unwrap().1, Duration::from_secs(90));
    }
}
