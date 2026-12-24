use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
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

pub const PICTURE_STALE: Duration = Duration::from_secs(3);
pub const PICTURE_LEARN: Duration = Duration::from_secs(3);
pub const LATE_MARGIN: Duration = Duration::from_millis(100);

pub struct FeedPace {
    lead: Duration,
    first_pts: Option<Duration>,
    played: Duration,
    last_tick: Option<Duration>,
    fed_until: Option<Duration>,
    picture: Option<(Duration, Duration)>,
    live_since: Option<Duration>,
    depth: Option<Duration>,
}

impl FeedPace {
    pub fn new(lead: Duration) -> Self {
        Self {
            lead,
            first_pts: None,
            played: Duration::ZERO,
            last_tick: None,
            fed_until: None,
            picture: None,
            live_since: None,
            depth: None,
        }
    }

    pub fn see_picture(&mut self, picture: Option<Duration>) {
        let Some(now) = picture else {
            self.picture = None;
            self.live_since = None;
            return;
        };
        if self.picture.map(|(seen, _)| seen) != Some(now) {
            self.picture = Some((now, self.played));
            self.live_since.get_or_insert(self.played);
        }
    }

    fn picture_now(&self) -> Option<Duration> {
        let (seen, at) = self.picture?;
        let age = self.played.saturating_sub(at);
        (age <= PICTURE_STALE).then(|| seen + age)
    }

    pub fn depth(&self) -> Option<Duration> {
        self.depth
    }

    pub fn late_before(&self) -> Option<Duration> {
        self.depth?;
        self.picture_now().map(|p| p.saturating_sub(LATE_MARGIN))
    }

    pub fn tick(&mut self, now: Duration, playing: bool) {
        if let (Some(last), true, true) = (self.last_tick, playing, self.first_pts.is_some()) {
            self.played += now.saturating_sub(last);
        }
        self.last_tick = Some(now);
    }

    pub fn restart(&mut self) {
        self.first_pts = None;
        self.fed_until = None;
        self.played = Duration::ZERO;
        self.picture = None;
        self.live_since = None;
        self.depth = None;
    }

    pub fn fed(&mut self, until: Duration) {
        self.fed_until = Some(until);
    }

    pub fn queued(&self, platform: Option<Duration>) -> Duration {
        let (Some(first), Some(until)) = (self.first_pts, self.fed_until) else {
            return Duration::ZERO;
        };
        until.saturating_sub(platform.unwrap_or(first + self.played))
    }

    pub fn allows(&mut self, pts: Duration, platform: Option<Duration>) -> bool {
        let first = *self.first_pts.get_or_insert(pts);
        let by_wall = first + self.played;
        let reference = platform.map_or(by_wall, |p| p.max(by_wall));
        let by_the_clock = reference + self.lead;
        let Some(picture) = self.picture_now() else {
            self.live_since = None;
            return pts <= by_the_clock;
        };
        let depth = match self.depth {
            Some(depth) => depth,
            None => {
                let since = *self.live_since.get_or_insert(self.played);
                if self.played.saturating_sub(since) < PICTURE_LEARN {
                    return pts <= by_the_clock;
                }
                let learned = by_the_clock.saturating_sub(picture).max(self.lead);
                tracing::info!(
                    "platform audio: following the picture from here, audio is kept {} ms ahead of what is shown",
                    learned.as_millis()
                );
                self.depth = Some(learned);
                learned
            }
        };
        pts <= picture + depth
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

    pub fn next_block(&mut self) -> Option<(Vec<u8>, Duration)> {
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

type Queued = (Vec<u8>, Duration, Duration);

#[derive(Clone, Default)]
pub struct FrameQueue(Arc<std::sync::Mutex<std::collections::VecDeque<Queued>>>);

impl FrameQueue {
    fn lock(&self) -> std::sync::MutexGuard<'_, std::collections::VecDeque<Queued>> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn push(&self, frame: Vec<u8>, pts: Duration, duration: Duration) {
        self.lock().push_back((frame, pts, duration));
    }

    pub fn clear(&self) {
        self.lock().clear();
    }

    pub fn len(&self) -> usize {
        self.lock().len()
    }

    pub fn is_empty(&self) -> bool {
        self.lock().is_empty()
    }

    pub fn offer_window(
        &self,
        from: Duration,
        until: Duration,
        sink: &mut dyn PlatformPcmSink,
    ) -> Result<PcmOffer, String> {
        loop {
            let Some((frame, pts, duration)) = ({
                let mut q = self.lock();
                match q.front() {
                    Some((_, pts, _)) if *pts < until => q.pop_front(),
                    _ => None,
                }
            }) else {
                return Ok(PcmOffer::Taken);
            };
            if pts + duration <= from {
                continue;
            }
            if sink.offer(&frame, pts)? == PcmOffer::Busy {
                self.lock().push_front((frame, pts, duration));
                return Ok(PcmOffer::Busy);
            }
        }
    }
}

pub fn bitstream_frame_duration(frame: &[u8], stream_rate: u32) -> Option<Duration> {
    use crate::audio_passthrough::framing::{parse_dolby, parse_dts, DolbyFrame};
    const AC3_FRAME_SAMPLES: u64 = 1536;
    const EAC3_BLOCK_SAMPLES: u64 = 256;
    let (samples, rate) = match parse_dolby(frame) {
        Ok(DolbyFrame::Ac3(f)) => (AC3_FRAME_SAMPLES, f.sample_rate),
        Ok(DolbyFrame::Eac3(f)) => (EAC3_BLOCK_SAMPLES * u64::from(f.blocks), f.sample_rate),
        Err(_) => (u64::from(parse_dts(frame).ok()?.samples), stream_rate),
    };
    (rate > 0).then(|| Duration::from_micros(samples * 1_000_000 / u64::from(rate)))
}

pub struct BitstreamShadow {
    frames: FrameQueue,
    time_base: (i32, i32),
    sample_rate: u32,
    ready: std::collections::VecDeque<crate::audio::AudioSamples>,
    owed_frames: f64,
    run: Option<crate::audio::SampleRun>,
}

impl BitstreamShadow {
    pub fn new(frames: FrameQueue, time_base: (i32, i32), sample_rate: u32) -> Self {
        Self {
            frames,
            time_base,
            sample_rate,
            ready: Default::default(),
            owed_frames: 0.0,
            run: None,
        }
    }
}

impl crate::media_backend::AudioDecode for BitstreamShadow {
    fn send(
        &mut self,
        packet: &crate::media_backend::Packet,
    ) -> Result<(), crate::media_backend::MediaError> {
        use crate::media_backend::{ticks_to_duration, MediaError};
        use crate::packet_audio::{OUTPUT_CHANNELS, OUTPUT_RATE};
        let pts = packet
            .pts
            .or(packet.dts)
            .and_then(|t| ticks_to_duration(t, self.time_base))
            .ok_or_else(|| MediaError::Decode("a bitstream packet has no timestamp".into()))?;
        let duration = bitstream_frame_duration(packet.bytes(), self.sample_rate)
            .or_else(|| ticks_to_duration(packet.duration, self.time_base).filter(|d| !d.is_zero()))
            .ok_or_else(|| {
                MediaError::Decode("a bitstream packet has no readable frame length".into())
            })?;
        self.frames.push(packet.bytes().to_vec(), pts, duration);
        self.owed_frames += duration.as_secs_f64() * f64::from(OUTPUT_RATE);
        let whole = self.owed_frames.floor();
        self.owed_frames -= whole;
        let clock_pts = crate::audio::SampleRun::stamp(
            &mut self.run,
            pts,
            ticks_to_duration(1, self.time_base).unwrap_or(Duration::ZERO),
            whole as u64,
            OUTPUT_RATE,
        );
        self.ready.push_back(crate::audio::AudioSamples {
            data: vec![0.0; whole as usize * usize::from(OUTPUT_CHANNELS)],
            sample_rate: OUTPUT_RATE,
            channels: OUTPUT_CHANNELS,
            pts: clock_pts,
        });
        Ok(())
    }

    fn drain(&mut self) {}

    fn receive(
        &mut self,
    ) -> Result<
        crate::media_backend::Receive<crate::audio::AudioSamples>,
        crate::media_backend::MediaError,
    > {
        Ok(match self.ready.pop_front() {
            Some(samples) => crate::media_backend::Receive::Item(samples),
            None => crate::media_backend::Receive::NeedInput,
        })
    }

    fn flush(&mut self) {
        self.frames.clear();
        self.ready.clear();
        self.owed_frames = 0.0;
        self.run = None;
    }

    fn set_output_rate(&mut self, _sample_rate: u32) {}

    fn set_output_channels(&mut self, _channels: u16) {}
}

pub struct PlatformOutput {
    playing: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
    origin_us: Arc<AtomicU64>,
    queued_us: Arc<AtomicU64>,
    feeder: Option<std::thread::JoinHandle<()>>,
}

struct FromOrigin {
    sink: Box<dyn PlatformPcmSink>,
    origin_us: Arc<AtomicU64>,
}

impl FromOrigin {
    fn origin(&self) -> Duration {
        Duration::from_micros(self.origin_us.load(Ordering::Acquire))
    }
}

impl PlatformPcmSink for FromOrigin {
    fn offer(&mut self, pcm_s16le: &[u8], pts: Duration) -> Result<PcmOffer, String> {
        let origin = self.origin();
        self.sink.offer(pcm_s16le, pts.saturating_sub(origin))
    }

    fn restart(&mut self) {
        self.sink.restart();
    }

    fn position(&mut self) -> Option<Duration> {
        let origin = self.origin();
        self.sink.position().map(|p| p + origin)
    }
}

impl PlatformOutput {
    pub fn spawn(
        consumer: RingBufferConsumer,
        handle: AudioHandle,
        rate: u32,
        channels: u16,
        lead: Duration,
        frames: Option<FrameQueue>,
        sink: Box<dyn PlatformPcmSink>,
    ) -> PlatformOutput {
        let playing = Arc::new(AtomicBool::new(false));
        let stop = Arc::new(AtomicBool::new(false));
        let origin_us = Arc::new(AtomicU64::new(0));
        let mut sink: Box<dyn PlatformPcmSink> = Box::new(FromOrigin {
            sink,
            origin_us: origin_us.clone(),
        });
        let queued_us = Arc::new(AtomicU64::new(0));
        let queued = queued_us.clone();
        let (seen, origin) = (handle.clone(), origin_us.clone());
        let (p, s) = (playing.clone(), stop.clone());
        let feeder = std::thread::Builder::new()
            .name("lumina-platform-audio".into())
            .spawn(move || {
                let mut blocks = PcmBlocks::new(consumer, handle, rate, channels);
                let mut pace = FeedPace::new(lead);
                let mut first_pts: Option<Duration> = None;
                let mut dropping = false;
                let began = std::time::Instant::now();
                tracing::info!(
                    "platform audio: {} is fed at real time, at most {} ms ahead",
                    if frames.is_some() {
                        "the bitstream"
                    } else {
                        "PCM"
                    },
                    lead.as_millis()
                );
                while !s.load(Ordering::Acquire) {
                    let playing = p.load(Ordering::Acquire);
                    pace.tick(began.elapsed(), playing);
                    queued.store(
                        pace.queued(sink.position()).as_micros() as u64,
                        Ordering::Release,
                    );
                    if !playing {
                        std::thread::sleep(IDLE_WAIT);
                        continue;
                    }
                    let next = blocks.next_block();
                    if blocks.take_restart() {
                        sink.restart();
                        pace.restart();
                        first_pts = None;
                    }
                    let Some((bytes, pts)) = next else {
                        std::thread::sleep(IDLE_WAIT);
                        continue;
                    };
                    pace.see_picture(seen.shown_picture().map(|shown| {
                        shown + Duration::from_micros(origin.load(Ordering::Acquire))
                    }));
                    let late = pace.late_before();
                    if frames.is_none() && late.is_some_and(|late| pts + BLOCK_DURATION < late) {
                        if !std::mem::replace(&mut dropping, true) {
                            tracing::warn!(
                                "platform audio: sound is behind the picture, skipping ahead from {:.2} s",
                                pts.as_secs_f64()
                            );
                        }
                        blocks.taken(bytes.len());
                        continue;
                    }
                    if !pace.allows(pts, sink.position()) {
                        blocks.put_back((bytes, pts));
                        std::thread::sleep(IDLE_WAIT);
                        continue;
                    }
                    let from = *first_pts.get_or_insert(pts);
                    let from = late.map_or(from, |late| late.max(from));
                    if frames.is_some() && late.is_some_and(|late| pts + BLOCK_DURATION < late) {
                        if !std::mem::replace(&mut dropping, true) {
                            tracing::warn!(
                                "platform audio: sound is behind the picture, skipping ahead from {:.2} s",
                                pts.as_secs_f64()
                            );
                        }
                    } else if dropping {
                        dropping = false;
                        tracing::info!("platform audio: sound caught the picture up");
                    }
                    let offered = match &frames {
                        Some(frames) => {
                            frames.offer_window(from, pts + BLOCK_DURATION, sink.as_mut())
                        }
                        None => sink.offer(&bytes, pts),
                    };
                    match offered {
                        Ok(PcmOffer::Taken) => {
                            let frames = bytes.len() as u64 / (2 * u64::from(channels.max(1)));
                            pace.fed(
                                pts + Duration::from_micros(
                                    frames * 1_000_000 / u64::from(rate.max(1)),
                                ),
                            );
                            queued.store(
                                pace.queued(sink.position()).as_micros() as u64,
                                Ordering::Release,
                            );
                            blocks.taken(bytes.len())
                        }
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
        PlatformOutput {
            playing,
            stop,
            origin_us,
            queued_us,
            feeder: feeder.ok(),
        }
    }
}

impl Transport for PlatformOutput {
    fn play(&mut self) {
        self.playing.store(true, Ordering::Release);
    }

    fn pause(&mut self) {
        self.playing.store(false, Ordering::Release);
    }

    fn set_origin(&mut self, origin: Duration) {
        self.origin_us
            .store(origin.as_micros() as u64, Ordering::Release);
    }

    fn queued(&self) -> Duration {
        Duration::from_micros(self.queued_us.load(Ordering::Acquire))
    }
}

impl Drop for PlatformOutput {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(feeder) = self.feeder.take() {
            let _ = feeder.join();
        }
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
        let stamps: Vec<Duration> = std::iter::from_fn(|| blocks.next_block())
            .map(|b| b.1)
            .collect();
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
        let (bytes, _) = blocks.next_block().unwrap();
        assert_eq!(bytes.len(), 960 * 2 * 2);
        assert_eq!(&bytes[..2], &i16::MAX.to_le_bytes());
    }

    #[test]
    fn nothing_goes_out_before_the_audio_base_is_known() {
        let (producer, mut blocks, _handle) = rig();
        producer.write(&vec![0.5f32; 960 * 2]);
        assert_eq!(blocks.next_block(), None);
    }

    #[test]
    fn a_refused_block_is_offered_again_with_the_same_timestamp() {
        let (producer, mut blocks, handle) = rig();
        handle.set_audio_base_pts(Duration::from_secs(5));
        producer.write(&vec![0.5f32; 960 * 2 * 2]);
        let first = blocks.next_block().unwrap();
        blocks.put_back(first.clone());
        assert_eq!(blocks.next_block(), Some(first));
        assert_eq!(
            blocks.next_block().unwrap().1,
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
            let (bytes, _) = blocks.next_block().unwrap();
            blocks.taken(bytes.len());
        }
        assert_eq!(handle.samples_played(), 960 * 2 * 2);
    }

    struct Taking {
        got: Arc<std::sync::Mutex<Vec<(usize, Duration)>>>,
        busy_after: usize,
    }

    impl PlatformPcmSink for Taking {
        fn offer(&mut self, bytes: &[u8], pts: Duration) -> Result<PcmOffer, String> {
            let mut got = self.got.lock().unwrap();
            if got.len() >= self.busy_after {
                return Ok(PcmOffer::Busy);
            }
            got.push((bytes.len(), pts));
            Ok(PcmOffer::Taken)
        }
        fn restart(&mut self) {}
    }

    struct Bytes(Vec<u8>);

    impl crate::media_backend::PacketPayload for Bytes {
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

    fn ac3_packet(pts_ms: i64) -> crate::media_backend::Packet {
        let mut frame = vec![0u8; 1536];
        frame[..6].copy_from_slice(&[0x0b, 0x77, 0, 0, 0x1c, 8 << 3]);
        crate::media_backend::Packet {
            stream: 1,
            pts: Some(pts_ms),
            dts: None,
            duration: 0,
            keyframe: true,
            payload: Box::new(Bytes(frame)),
        }
    }

    #[test]
    fn a_bitstream_packet_goes_out_whole_with_its_own_time_and_drives_the_clock_by_its_length() {
        use crate::media_backend::{AudioDecode, Receive};
        let frames = FrameQueue::default();
        let mut shadow = BitstreamShadow::new(frames.clone(), (1, 1000), 48_000);
        for i in 0..3 {
            shadow.send(&ac3_packet(5000 + i * 32)).unwrap();
        }
        let mut silent_frames = 0;
        while let Ok(Receive::Item(s)) = shadow.receive() {
            assert!(s.data.iter().all(|v| *v == 0.0));
            silent_frames += s.data.len() / usize::from(s.channels);
        }
        assert_eq!(silent_frames, 1536 * 3);
        let got = Arc::new(std::sync::Mutex::new(Vec::new()));
        let mut sink = Taking {
            got: got.clone(),
            busy_after: 2,
        };
        let until = Duration::from_millis(5040);
        let start = Duration::from_millis(5000);
        assert_eq!(
            frames.offer_window(start, until, &mut sink),
            Ok(PcmOffer::Taken)
        );
        assert_eq!(
            *got.lock().unwrap(),
            vec![
                (1536, Duration::from_millis(5000)),
                (1536, Duration::from_millis(5032))
            ]
        );
        let later = Duration::from_secs(6);
        assert_eq!(
            frames.offer_window(start, later, &mut sink),
            Ok(PcmOffer::Busy)
        );
        assert_eq!(
            frames.len(),
            1,
            "a refused frame is kept for the next offer"
        );
        shadow.flush();
        assert!(frames.is_empty());
    }

    #[test]
    fn frames_that_end_before_the_start_of_play_are_dropped_and_one_that_straddles_it_is_sent() {
        use crate::media_backend::AudioDecode;
        let frames = FrameQueue::default();
        let mut shadow = BitstreamShadow::new(frames.clone(), (1, 1000), 48_000);
        for pts in [4936, 4968, 5000] {
            shadow.send(&ac3_packet(pts)).unwrap();
        }
        let got = Arc::new(std::sync::Mutex::new(Vec::new()));
        let mut sink = Taking {
            got: got.clone(),
            busy_after: usize::MAX,
        };
        let start = Duration::from_millis(4990);
        frames
            .offer_window(start, Duration::from_secs(6), &mut sink)
            .unwrap();
        let sent: Vec<Duration> = got.lock().unwrap().iter().map(|g| g.1).collect();
        assert_eq!(
            sent,
            vec![Duration::from_millis(4968), Duration::from_millis(5000)]
        );
    }

    fn dts_packet(pts_ms: i64, container_duration_ms: i64) -> crate::media_backend::Packet {
        let (samples, bytes) = (512u32, 1006usize);
        let nblks = samples / 32 - 1;
        let fsize = bytes - 1;
        let mut frame = vec![0u8; bytes];
        frame[..4].copy_from_slice(&[0x7f, 0xfe, 0x80, 0x01]);
        frame[4] = 0xfc | ((nblks >> 6) as u8 & 1);
        frame[5] = ((nblks as u8 & 0x3f) << 2) | ((fsize >> 12) as u8 & 0x03);
        frame[6] = (fsize >> 4) as u8;
        frame[7] = ((fsize as u8 & 0x0f) << 4) | 0x0f;
        crate::media_backend::Packet {
            stream: 1,
            pts: Some(pts_ms),
            dts: None,
            duration: container_duration_ms,
            keyframe: true,
            payload: Box::new(Bytes(frame)),
        }
    }

    #[test]
    fn dts_frames_are_timed_by_their_own_sample_count_not_the_rounded_container_duration() {
        use crate::media_backend::{AudioDecode, Receive};
        use crate::packet_audio::{OUTPUT_CHANNELS, OUTPUT_RATE};
        let frames = 9_375u64;
        let mut shadow = BitstreamShadow::new(FrameQueue::default(), (1, 1000), 48_000);
        let mut clock_samples = 0u64;
        for n in 0..frames {
            let pts_ms = (n * 512 * 1000 / 48_000) as i64;
            shadow.send(&dts_packet(pts_ms, 10)).unwrap();
            while let Ok(Receive::Item(s)) = shadow.receive() {
                clock_samples += (s.data.len() / usize::from(OUTPUT_CHANNELS)) as u64;
            }
        }
        let media_secs = frames as f64 * 512.0 / 48_000.0;
        let clock_secs = clock_samples as f64 / f64::from(OUTPUT_RATE);
        assert!(
            (clock_secs - media_secs).abs() < 0.02,
            "{media_secs:.2} s of DTS advanced the audio clock by {clock_secs:.2} s"
        );
    }

    #[test]
    fn a_long_bitstream_stamped_in_whole_milliseconds_reaches_the_sink_whole() {
        use crate::media_backend::{AudioDecode, Receive};
        use crate::packet_audio::OUTPUT_CHANNELS;
        let (producer, _consumer) = audio_ring_buffer(RingBufferConfig {
            capacity_samples: 1 << 22,
            prefill_samples: 0,
        });
        let handle = AudioHandle::new();
        let mut feed = crate::ring_feed::RingFeed::new(producer, handle.clone(), 48_000);
        let mut shadow = BitstreamShadow::new(FrameQueue::default(), (1, 1000), 48_000);
        let resume_ms = 1_534_000u64;
        let frames = 30 * 60 * 48_000 / 512u64;
        let mut sent_frames = 0u64;
        for n in 0..frames {
            let pts_ms = resume_ms + (n * 512 * 1000).div_ceil(48_000);
            shadow.send(&dts_packet(pts_ms as i64, 10)).unwrap();
            while let Ok(Receive::Item(s)) = shadow.receive() {
                sent_frames += (s.data.len() / usize::from(OUTPUT_CHANNELS)) as u64;
                feed.write(&s);
                feed.service();
            }
        }
        let dropped = handle.repeat_trimmed_samples() / u64::from(OUTPUT_CHANNELS);
        assert_eq!(
            dropped, 0,
            "{dropped} of {sent_frames} frames of clock were dropped as repeats over 30 minutes of DTS"
        );
    }

    #[test]
    fn a_packet_that_is_not_a_dolby_frame_and_has_no_duration_is_refused() {
        use crate::media_backend::AudioDecode;
        let mut shadow = BitstreamShadow::new(FrameQueue::default(), (1, 1000), 48_000);
        let mut packet = ac3_packet(0);
        packet.payload = Box::new(Bytes(vec![0u8; 64]));
        assert!(shadow.send(&packet).is_err());
        packet.duration = 32;
        assert!(shadow.send(&packet).is_ok());
        packet.pts = None;
        assert!(shadow.send(&packet).is_err());
    }

    fn fed_against_a_picture(
        picture_speed: f64,
        secs: u64,
        freeze: Option<(u64, u64)>,
    ) -> (Duration, Duration, Duration) {
        let lead = Duration::from_millis(500);
        let tv_delay = Duration::from_millis(1033);
        let mut pace = FeedPace::new(lead);
        let base = Duration::from_secs(1534);
        let (mut sent, mut now, mut picture_ran) = (0u32, Duration::ZERO, Duration::ZERO);
        let mut worst = Duration::ZERO;
        for ms in 0..secs * 1000 {
            pace.tick(now, true);
            let frozen = freeze.is_some_and(|(from, to)| (from * 1000..to * 1000).contains(&ms));
            if !frozen {
                picture_ran += Duration::from_secs_f64(picture_speed / 1000.0);
            }
            let picture = (base + picture_ran).checked_sub(tv_delay);
            if ms % 33 == 0 {
                pace.see_picture(picture.filter(|_| now > tv_delay));
            }
            while pace.allows(base + BLOCK_DURATION * sent, None) {
                sent += 1;
            }
            if let (Some(p), Some(depth)) = (picture.filter(|_| ms > 8000), pace.depth()) {
                let fed_to = base + BLOCK_DURATION * sent;
                worst = worst.max(fed_to.abs_diff(p + depth));
            }
            now += Duration::from_millis(1);
        }
        (BLOCK_DURATION * sent, picture_ran, worst)
    }

    #[test]
    fn the_feed_follows_the_shown_picture_all_the_time_not_the_wall_clock() {
        for speed in [1.0, 0.94, 1.02, 0.5] {
            let (fed, picture, worst) = fed_against_a_picture(speed, 900, None);
            let offset = Duration::from_millis(1033 + 500)
                + (PICTURE_LEARN + PICTURE_STALE).mul_f64((1.0 - speed).abs())
                + BLOCK_DURATION * 4;
            assert!(
                fed.abs_diff(picture) <= offset,
                "picture at {speed}x ran {picture:?} in 15 minutes, audio was fed {fed:?}"
            );
            assert!(
                worst <= Duration::from_millis(80),
                "picture at {speed}x: the feed strayed {worst:?} from its place ahead of the picture"
            );
        }
        let (fed, picture, _) = fed_against_a_picture(1.0, 120, Some((40, 43)));
        assert!(
            fed.abs_diff(picture) <= Duration::from_millis(2100),
            "a picture that stood still for 3 s: picture {picture:?}, audio fed {fed:?}"
        );
    }

    #[test]
    fn with_no_picture_reading_the_feed_keeps_to_the_clock_and_a_lost_reading_falls_back() {
        let lead = Duration::from_millis(500);
        let mut pace = FeedPace::new(lead);
        let base = Duration::from_secs(10);
        let (mut sent, mut now) = (0u32, Duration::ZERO);
        let mut run = |pace: &mut FeedPace, ms: u64, picture: Option<Duration>| {
            for _ in 0..ms {
                pace.tick(now, true);
                pace.see_picture(picture);
                while pace.allows(base + BLOCK_DURATION * sent, None) {
                    sent += 1;
                }
                now += Duration::from_millis(1);
            }
            BLOCK_DURATION * sent
        };
        let fed = run(&mut pace, 10_000, None);
        assert!(fed.abs_diff(Duration::from_secs(10) + lead) <= BLOCK_DURATION * 2);
        assert_eq!(pace.depth(), None);
        assert_eq!(pace.late_before(), None);

        let stuck = Some(base + Duration::from_secs(9));
        let fed = run(&mut pace, 20_000, stuck);
        assert!(
            fed.abs_diff(Duration::from_secs(30) + lead) <= BLOCK_DURATION * 2,
            "a reading that never moves is stale after {PICTURE_STALE:?}, the clock takes over: {fed:?}"
        );
    }

    #[test]
    fn audio_older_than_the_picture_is_named_late_so_it_can_be_skipped() {
        let mut pace = FeedPace::new(Duration::from_millis(500));
        let base = Duration::from_secs(100);
        let mut now = Duration::ZERO;
        for ms in 0..6000u64 {
            pace.tick(now, true);
            pace.see_picture(Some(base + Duration::from_millis(ms)));
            pace.allows(base + Duration::from_millis(ms), None);
            now += Duration::from_millis(1);
        }
        let late = pace.late_before().unwrap();
        let picture = base + Duration::from_millis(5999);
        assert!(late <= picture && picture - late <= LATE_MARGIN + Duration::from_millis(2));
        pace.restart();
        assert_eq!(pace.late_before(), None, "a seek starts the learning again");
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
        assert!(
            fed <= Duration::from_secs(10) + lead + BLOCK_DURATION,
            "{fed:?}"
        );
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
    fn what_the_platform_still_holds_is_what_it_was_fed_less_what_it_played() {
        let ms = Duration::from_millis;
        let mut pace = FeedPace::new(ms(500));
        assert_eq!(pace.queued(None), Duration::ZERO);
        pace.tick(ms(0), true);
        assert!(pace.allows(ms(9_000), None));
        pace.fed(ms(9_500));
        assert_eq!(pace.queued(None), ms(500));
        pace.tick(ms(200), true);
        assert_eq!(pace.queued(None), ms(300));
        assert_eq!(pace.queued(Some(ms(9_100))), ms(400));
        pace.tick(ms(900), true);
        assert_eq!(pace.queued(None), Duration::ZERO);
        pace.restart();
        assert_eq!(pace.queued(None), Duration::ZERO);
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
    fn the_platform_gets_audio_timed_from_the_stream_origin_like_the_video() {
        let origin = Duration::from_micros(168_066_015);
        for bitstream in [false, true] {
            let got = Arc::new(std::sync::Mutex::new(Vec::new()));
            let sink = Box::new(Taking {
                got: got.clone(),
                busy_after: usize::MAX,
            });
            let (producer, consumer) = audio_ring_buffer(RingBufferConfig {
                capacity_samples: RATE as usize * 2,
                prefill_samples: 0,
            });
            let handle = AudioHandle::new();
            handle.set_audio_format(RATE, 2);
            let frames = bitstream.then(FrameQueue::default);
            if let Some(f) = &frames {
                f.push(vec![1, 2, 3], origin, BLOCK_DURATION);
            }
            let mut out = PlatformOutput::spawn(
                consumer,
                handle.clone(),
                RATE,
                2,
                Duration::from_secs(1),
                frames,
                sink,
            );
            out.set_origin(origin);
            handle.set_audio_base_pts(origin);
            producer.write(&vec![0.5f32; 960 * 2]);
            out.play();
            let until = std::time::Instant::now() + Duration::from_secs(5);
            while got.lock().unwrap().is_empty() && std::time::Instant::now() < until {
                std::thread::sleep(Duration::from_millis(2));
            }
            assert_eq!(
                got.lock().unwrap().first().map(|g| g.1),
                Some(Duration::ZERO),
                "bitstream {bitstream}"
            );
        }
    }

    #[test]
    fn dropping_the_output_releases_the_sink_before_it_returns() {
        struct Held(Arc<AtomicBool>);
        impl PlatformPcmSink for Held {
            fn offer(&mut self, _: &[u8], _: Duration) -> Result<PcmOffer, String> {
                std::thread::sleep(Duration::from_millis(50));
                Ok(PcmOffer::Busy)
            }
            fn restart(&mut self) {}
        }
        impl Drop for Held {
            fn drop(&mut self) {
                self.0.store(true, Ordering::Release);
            }
        }
        let released = Arc::new(AtomicBool::new(false));
        let (producer, consumer) = audio_ring_buffer(RingBufferConfig {
            capacity_samples: RATE as usize * 2,
            prefill_samples: 0,
        });
        let handle = AudioHandle::new();
        handle.set_audio_format(RATE, 2);
        let mut out = PlatformOutput::spawn(
            consumer,
            handle,
            RATE,
            2,
            Duration::from_secs(1),
            None,
            Box::new(Held(released.clone())),
        );
        producer.write(&vec![0.5f32; 960 * 2]);
        out.play();
        std::thread::sleep(Duration::from_millis(20));
        drop(out);
        assert!(released.load(Ordering::Acquire));
    }

    #[test]
    fn a_seek_restarts_the_sink_and_counts_time_from_the_new_base() {
        let (producer, mut blocks, handle) = rig();
        handle.set_audio_base_pts(Duration::from_secs(5));
        producer.write(&vec![0.5f32; 960 * 2]);
        blocks.next_block().unwrap();
        producer.request_flush();
        handle.set_audio_base_pts(Duration::from_secs(90));
        producer.write(&vec![0.5f32; 960 * 2]);
        assert_eq!(blocks.next_block(), None);
        assert!(blocks.take_restart());
        assert_eq!(blocks.next_block().unwrap().1, Duration::from_secs(90));
    }
}
