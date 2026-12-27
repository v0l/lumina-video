use std::time::Duration;

use crate::audio::AudioHandle;
use crate::audio_ring_buffer::{RingBufferConfig, RingBufferProducer};
use crate::media_backend::{AudioDecode, MediaError, Packet, Receive};
use crate::ring_feed::RingFeed;

pub const OUTPUT_RATE: u32 = 48_000;
pub const OUTPUT_CHANNELS: u16 = 2;

pub trait Transport: Send {
    fn play(&mut self);
    fn pause(&mut self);
    fn flush(&mut self) {}
    fn set_origin(&mut self, _origin: Duration) {}
    fn queued(&self) -> Duration {
        Duration::ZERO
    }
    fn tune(&mut self, _refill_gap: Option<crate::audio_buffer::RefillGap>) {}
}

#[cfg(any(
    all(target_os = "linux", feature = "device-audio"),
    target_os = "macos",
    target_os = "windows",
    target_os = "android"
))]
impl Transport for crate::audio::AudioPlayer {
    fn play(&mut self) {
        crate::audio::AudioPlayer::play(self)
    }

    fn pause(&mut self) {
        crate::audio::AudioPlayer::pause(self)
    }

    fn tune(&mut self, refill_gap: Option<crate::audio_buffer::RefillGap>) {
        crate::audio::AudioPlayer::tune(self, refill_gap);
    }
}

pub const NULL_OUTPUT_PERIOD: Duration = Duration::from_millis(5);

struct Decoded {
    feed: RingFeed,
    refills: crate::audio_buffer::GapTracker,
    began: std::time::Instant,
    error: Option<MediaError>,
}

struct Shared {
    decoded: std::sync::Mutex<Decoded>,
    epoch: std::sync::atomic::AtomicU64,
    in_flight: std::sync::atomic::AtomicUsize,
    packets_in_flight: std::sync::atomic::AtomicUsize,
    packet_samples: std::sync::atomic::AtomicUsize,
    ended: std::sync::atomic::AtomicBool,
}

impl Shared {
    fn decoded(&self) -> std::sync::MutexGuard<'_, Decoded> {
        self.decoded.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn epoch(&self) -> u64 {
        self.epoch.load(std::sync::atomic::Ordering::Acquire)
    }

    fn drain(&self, decoder: &mut dyn AudioDecode, epoch: u64) -> usize {
        let mut samples_out = 0;
        loop {
            match decoder.receive() {
                Ok(Receive::Item(samples)) => {
                    let mut decoded = self.decoded();
                    if epoch != self.epoch() {
                        continue;
                    }
                    let at = decoded.began.elapsed();
                    decoded.refills.note(at);
                    decoded.feed.write(&samples);
                    samples_out += samples.data.len();
                }
                Ok(Receive::NeedInput | Receive::Finished) => return samples_out,
                Err(e) => {
                    if epoch == self.epoch() {
                        self.decoded().error = Some(e);
                    }
                    return samples_out;
                }
            }
        }
    }
}

enum Job {
    Packet { packet: Packet, epoch: u64 },
    Flush,
    Rate(u32),
    Finish { epoch: u64 },
}

fn decode_loop(
    mut decoder: Box<dyn AudioDecode>,
    jobs: std::sync::mpsc::Receiver<Job>,
    shared: std::sync::Arc<Shared>,
) {
    use std::sync::atomic::Ordering;
    while let Ok(job) = jobs.recv() {
        match job {
            Job::Packet { packet, epoch } => {
                if epoch == shared.epoch() {
                    if let Err(e) = decoder.send(&packet) {
                        tracing::debug!("audio packet rejected: {e}");
                    }
                    let samples = shared.drain(decoder.as_mut(), epoch);
                    shared.packet_samples.fetch_max(samples, Ordering::AcqRel);
                }
                shared.packets_in_flight.fetch_sub(1, Ordering::AcqRel);
            }
            Job::Flush => decoder.flush(),
            Job::Rate(rate) => decoder.set_output_rate(rate),
            Job::Finish { epoch } => {
                if epoch == shared.epoch() {
                    decoder.drain();
                    shared.drain(decoder.as_mut(), epoch);
                    let decoded = shared.decoded();
                    if epoch == shared.epoch() {
                        decoded.feed.finish();
                        shared.ended.store(true, Ordering::Release);
                    }
                }
            }
        }
        shared.in_flight.fetch_sub(1, Ordering::AcqRel);
    }
}

pub struct PacketAudio {
    shared: std::sync::Arc<Shared>,
    jobs: std::sync::mpsc::Sender<Job>,
    handle: AudioHandle,
    transport: Box<dyn Transport>,
}

impl PacketAudio {
    pub fn new(
        decoder: Box<dyn AudioDecode>,
        producer: RingBufferProducer,
        handle: AudioHandle,
        transport: Box<dyn Transport>,
    ) -> PacketAudio {
        handle.set_available(true);
        let shared = std::sync::Arc::new(Shared {
            decoded: std::sync::Mutex::new(Decoded {
                feed: RingFeed::new(producer, handle.clone(), OUTPUT_RATE),
                refills: crate::audio_buffer::GapTracker::default(),
                began: std::time::Instant::now(),
                error: None,
            }),
            epoch: std::sync::atomic::AtomicU64::new(0),
            in_flight: std::sync::atomic::AtomicUsize::new(0),
            packets_in_flight: std::sync::atomic::AtomicUsize::new(0),
            packet_samples: std::sync::atomic::AtomicUsize::new(0),
            ended: std::sync::atomic::AtomicBool::new(false),
        });
        let (jobs, queue) = std::sync::mpsc::channel();
        let worker = shared.clone();
        let spawned = std::thread::Builder::new()
            .name("lumina-audio-decode".into())
            .spawn(move || decode_loop(decoder, queue, worker));
        if let Err(e) = spawned {
            shared.decoded().error = Some(MediaError::Decode(format!(
                "the audio decode thread could not start: {e}"
            )));
        }
        PacketAudio {
            shared,
            jobs,
            handle,
            transport,
        }
    }

    fn send(&self, job: Job) {
        use std::sync::atomic::Ordering;
        self.shared.in_flight.fetch_add(1, Ordering::AcqRel);
        if self.jobs.send(job).is_err() {
            self.shared.in_flight.fetch_sub(1, Ordering::AcqRel);
        }
    }

    pub fn is_idle(&self) -> bool {
        self.shared
            .in_flight
            .load(std::sync::atomic::Ordering::Acquire)
            == 0
    }

    pub fn ring_config() -> RingBufferConfig {
        RingBufferConfig::for_vod(OUTPUT_RATE, OUTPUT_CHANNELS)
    }

    #[cfg(all(target_os = "linux", feature = "device-audio"))]
    pub fn open_device(
        decoder: Box<dyn AudioDecode>,
        handle: AudioHandle,
        policy: &crate::audio_buffer::AudioBufferPolicy,
    ) -> Result<PacketAudio, String> {
        let (player, producer) = crate::audio::AudioPlayer::new_ring_buffer_with_channels(
            Self::ring_config(),
            Some(handle.clone()),
            Some(OUTPUT_RATE),
            OUTPUT_CHANNELS,
            policy,
        )?;
        Ok(PacketAudio::new(
            decoder,
            producer,
            handle,
            Box::new(player),
        ))
    }

    pub fn open_platform(
        decoder: Box<dyn AudioDecode>,
        handle: AudioHandle,
        sink: Box<dyn crate::platform_audio::PlatformPcmSink>,
    ) -> PacketAudio {
        Self::platform(decoder, handle, None, sink)
    }

    pub fn open_platform_bitstream(
        time_base: (i32, i32),
        sample_rate: u32,
        handle: AudioHandle,
        sink: Box<dyn crate::platform_audio::PlatformPcmSink>,
    ) -> PacketAudio {
        let frames = crate::platform_audio::FrameQueue::default();
        handle.set_bitstream(true);
        let shadow =
            crate::platform_audio::BitstreamShadow::new(frames.clone(), time_base, sample_rate);
        Self::platform(Box::new(shadow), handle, Some(frames), sink)
    }

    fn platform(
        decoder: Box<dyn AudioDecode>,
        handle: AudioHandle,
        frames: Option<crate::platform_audio::FrameQueue>,
        sink: Box<dyn crate::platform_audio::PlatformPcmSink>,
    ) -> PacketAudio {
        let config = Self::ring_config();
        let lead = Duration::from_micros(
            config.capacity_samples as u64 * 1_000_000
                / (u64::from(OUTPUT_RATE) * u64::from(OUTPUT_CHANNELS)),
        );
        let (producer, consumer) = crate::audio_ring_buffer::audio_ring_buffer(config);
        let output = crate::platform_audio::PlatformOutput::spawn(
            consumer,
            handle.clone(),
            OUTPUT_RATE,
            OUTPUT_CHANNELS,
            lead,
            frames,
            sink,
        );
        PacketAudio::new(decoder, producer, handle, Box::new(output))
    }

    pub fn handle(&self) -> &AudioHandle {
        &self.handle
    }

    pub fn has_room(&self) -> bool {
        let half = self.capacity() / 2;
        self.backlog_samples() < half
    }

    pub fn backlog_samples(&self) -> usize {
        use std::sync::atomic::Ordering;
        let decoded = self.shared.decoded();
        let half = decoded.feed.capacity() / 2;
        let per_packet = match self.shared.packet_samples.load(Ordering::Acquire) {
            0 => half,
            measured => measured,
        };
        let coming = self.shared.packets_in_flight.load(Ordering::Acquire) * per_packet;
        decoded.feed.fill_level() + decoded.feed.pending_samples() + coming
    }

    pub fn expect_start(&mut self, start: Option<Duration>) {
        self.shared.decoded().feed.expect_start(start);
    }

    pub fn set_origin(&mut self, origin: Duration) {
        self.transport.set_origin(origin);
    }

    pub fn service(&mut self) {
        self.shared.decoded().feed.service();
    }

    pub fn queued(&self) -> Duration {
        self.transport.queued()
    }

    pub fn fill_level(&self) -> usize {
        self.shared.decoded().feed.fill_level()
    }

    pub fn capacity(&self) -> usize {
        self.shared.decoded().feed.capacity()
    }

    pub fn start(&mut self) {
        self.handle.start_playback_epoch();
        self.transport.play();
    }

    pub fn play(&mut self) {
        self.transport.play();
    }

    pub fn tune(&mut self) {
        let gap = self.shared.decoded().refills.measured();
        self.transport.tune(gap);
    }

    pub fn pause(&mut self) {
        self.transport.pause();
    }

    fn take_error(&self) -> Result<(), MediaError> {
        match self.shared.decoded().error.take() {
            Some(e) => Err(e),
            None => Ok(()),
        }
    }

    pub fn push(&mut self, packet: Packet) -> Result<(), MediaError> {
        self.take_error()?;
        self.shared
            .ended
            .store(false, std::sync::atomic::Ordering::Release);
        let epoch = self.shared.epoch();
        self.shared
            .packets_in_flight
            .fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        self.send(Job::Packet { packet, epoch });
        Ok(())
    }

    pub fn finish(&mut self) -> Result<(), MediaError> {
        self.take_error()?;
        let epoch = self.shared.epoch();
        self.send(Job::Finish { epoch });
        Ok(())
    }

    pub fn is_drained(&self) -> bool {
        if !self.shared.ended.load(std::sync::atomic::Ordering::Acquire) {
            return false;
        }
        let decoded = self.shared.decoded();
        decoded.feed.fill_level() == 0 && decoded.feed.pending_samples() == 0
    }

    pub fn flush(&mut self) {
        use std::sync::atomic::Ordering;
        self.shared.epoch.fetch_add(1, Ordering::AcqRel);
        self.shared.ended.store(false, Ordering::Release);
        {
            let mut decoded = self.shared.decoded();
            decoded.feed.flush();
            decoded.error = None;
        }
        self.send(Job::Flush);
        self.transport.flush();
    }

    pub fn set_speed(&mut self, speed: f32) {
        let rate = self.shared.decoded().feed.set_speed(speed);
        self.send(Job::Rate(rate));
    }

    pub fn position(&self) -> Duration {
        self.handle.position()
    }

    pub fn clock_ready(&self) -> bool {
        let decoded = self.shared.decoded();
        decoded.feed.producer().flush_applied() && !decoded.feed.awaiting_first()
    }

    pub fn metrics(&self) -> crate::audio_ring_buffer::RingBufferMetrics {
        self.shared.decoded().feed.metrics()
    }

    #[cfg(any(
        all(target_os = "linux", feature = "device-audio"),
        target_os = "macos",
        target_os = "windows",
        target_os = "android"
    ))]
    pub fn open_null(
        decoder: Box<dyn AudioDecode>,
        handle: AudioHandle,
        speed: f32,
    ) -> PacketAudio {
        let (producer, consumer) = crate::audio_ring_buffer::audio_ring_buffer(Self::ring_config());
        let output = NullOutput::spawn(consumer, handle.clone(), speed, NULL_OUTPUT_PERIOD);
        PacketAudio::new(decoder, producer, handle, Box::new(output))
    }
}

#[cfg(any(
    all(target_os = "linux", feature = "device-audio"),
    target_os = "macos",
    target_os = "windows",
    target_os = "android"
))]
pub(crate) struct NullOutput {
    playing: std::sync::Arc<std::sync::atomic::AtomicBool>,
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
    sink: Option<std::thread::JoinHandle<()>>,
}

#[cfg(any(
    all(target_os = "linux", feature = "device-audio"),
    target_os = "macos",
    target_os = "windows",
    target_os = "android"
))]
impl NullOutput {
    pub(crate) fn spawn(
        consumer: crate::audio_ring_buffer::RingBufferConsumer,
        handle: AudioHandle,
        speed: f32,
        period: Duration,
    ) -> NullOutput {
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::Arc;
        let playing = Arc::new(AtomicBool::new(false));
        let stop = Arc::new(AtomicBool::new(false));
        let (p, s) = (playing.clone(), stop.clone());
        let per_sec = f64::from(OUTPUT_RATE) * f64::from(speed.max(0.01));
        handle.bound_to_wall_clock();
        let sink = std::thread::Builder::new()
            .name("lumina-null-audio".into())
            .spawn(move || {
                let tap_handle = handle.clone();
                let mut pump = crate::audio_pump::OutputPump::new(
                    consumer,
                    handle,
                    usize::from(OUTPUT_CHANNELS),
                );
                let mut last = std::time::Instant::now();
                let mut owed = 0.0f64;
                let mut buffer = Vec::new();
                while !s.load(Ordering::Acquire) {
                    std::thread::sleep(period);
                    if s.load(Ordering::Acquire) {
                        break;
                    }
                    let now = std::time::Instant::now();
                    owed += now.duration_since(last).as_secs_f64() * per_sec;
                    last = now;
                    let frames = owed.floor() as usize;
                    owed -= frames as f64;
                    buffer.resize(frames * usize::from(OUTPUT_CHANNELS), 0.0f32);
                    let flushes_before = tap_handle.flushes_applied();
                    pump.fill_with(&mut buffer, p.load(Ordering::Acquire), |v| v);
                    if let Some(tap) = tap_handle.played_tap() {
                        tap(&buffer, tap_handle.flushes_applied() - flushes_before);
                    }
                }
            });
        NullOutput {
            playing,
            stop,
            sink: sink.ok(),
        }
    }
}

#[cfg(any(
    all(target_os = "linux", feature = "device-audio"),
    target_os = "macos",
    target_os = "windows",
    target_os = "android"
))]
impl Transport for NullOutput {
    fn play(&mut self) {
        self.playing
            .store(true, std::sync::atomic::Ordering::Release);
    }

    fn pause(&mut self) {
        self.playing
            .store(false, std::sync::atomic::Ordering::Release);
    }
}

#[cfg(any(
    all(target_os = "linux", feature = "device-audio"),
    target_os = "macos",
    target_os = "windows",
    target_os = "android"
))]
impl Drop for NullOutput {
    fn drop(&mut self) {
        self.stop.store(true, std::sync::atomic::Ordering::Release);
        if let Some(sink) = self.sink.take() {
            let _ = sink.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audio::AudioSamples;
    use crate::audio_ring_buffer::{audio_ring_buffer, ReadSample};
    use crate::media_backend::PacketPayload;
    use std::collections::VecDeque;
    use std::sync::{Arc, Mutex};

    struct Bytes;

    #[cfg(any(
        all(target_os = "linux", feature = "device-audio"),
        target_os = "macos",
        target_os = "windows",
        target_os = "android"
    ))]
    #[test]
    fn a_dropped_null_output_has_delivered_its_last_block() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let handle = AudioHandle::new();
        let entered = Arc::new(AtomicUsize::new(0));
        let finished = Arc::new(AtomicUsize::new(0));
        let (seen, done) = (entered.clone(), finished.clone());
        handle.set_played_tap(Some(Arc::new(move |_: &[f32], _| {
            seen.fetch_add(1, Ordering::SeqCst);
            std::thread::sleep(Duration::from_millis(100));
            done.fetch_add(1, Ordering::SeqCst);
        })));
        let (_producer, consumer) = audio_ring_buffer(PacketAudio::ring_config());
        let output = NullOutput::spawn(consumer, handle, 1.0, NULL_OUTPUT_PERIOD);
        while entered.load(Ordering::SeqCst) == 0 {
            std::thread::sleep(Duration::from_millis(1));
        }
        drop(output);
        assert_eq!(
            finished.load(Ordering::SeqCst),
            entered.load(Ordering::SeqCst),
            "the null output was still delivering after it was dropped"
        );
    }

    impl PacketPayload for Bytes {
        fn bytes(&self) -> &[u8] {
            &[]
        }
        fn as_any(&self) -> &dyn std::any::Any {
            self
        }
        fn as_any_mut(&mut self) -> &mut dyn std::any::Any {
            self
        }
    }

    fn packet() -> Packet {
        Packet {
            stream: 1,
            pts: Some(0),
            dts: None,
            duration: 0,
            keyframe: true,
            payload: Box::new(Bytes),
        }
    }

    struct Block {
        pts: Duration,
        frames: usize,
    }

    struct Fake {
        blocks: Arc<Mutex<VecDeque<Block>>>,
        flushes: Arc<Mutex<u32>>,
    }

    impl AudioDecode for Fake {
        fn send(&mut self, _packet: &Packet) -> Result<(), MediaError> {
            Ok(())
        }
        fn drain(&mut self) {}
        fn receive(&mut self) -> Result<Receive<AudioSamples>, MediaError> {
            Ok(match self.blocks.lock().unwrap().pop_front() {
                Some(b) => Receive::Item(AudioSamples {
                    data: vec![0.25; b.frames * 2],
                    sample_rate: OUTPUT_RATE,
                    channels: 2,
                    pts: b.pts,
                }),
                None => Receive::NeedInput,
            })
        }
        fn flush(&mut self) {
            *self.flushes.lock().unwrap() += 1;
        }
        fn set_output_rate(&mut self, _sample_rate: u32) {}
        fn set_output_channels(&mut self, _channels: u16) {}
    }

    #[derive(Default)]
    struct Log(Arc<Mutex<Vec<&'static str>>>);

    impl Transport for Log {
        fn play(&mut self) {
            self.0.lock().unwrap().push("play");
        }
        fn pause(&mut self) {
            self.0.lock().unwrap().push("pause");
        }
        fn flush(&mut self) {
            self.0.lock().unwrap().push("flush");
        }
    }

    fn audio(blocks: Vec<Block>) -> (PacketAudio, Rig) {
        let (producer, _consumer) = audio_ring_buffer(PacketAudio::ring_config());
        let log = Log::default();
        let rig = Rig {
            log: log.0.clone(),
            flushes: Arc::new(Mutex::new(0)),
            blocks: Arc::new(Mutex::new(blocks.into())),
        };
        let decoder = Fake {
            blocks: rig.blocks.clone(),
            flushes: rig.flushes.clone(),
        };
        let a = PacketAudio::new(
            Box::new(decoder),
            producer,
            AudioHandle::new(),
            Box::new(log),
        );
        (a, rig)
    }

    fn settle(a: &PacketAudio) {
        let until = std::time::Instant::now() + Duration::from_secs(5);
        while !a.is_idle() {
            assert!(
                std::time::Instant::now() < until,
                "the decode thread stalled"
            );
            std::thread::yield_now();
        }
    }

    struct Slow(Duration);

    impl AudioDecode for Slow {
        fn send(&mut self, _packet: &Packet) -> Result<(), MediaError> {
            std::thread::sleep(self.0);
            Ok(())
        }
        fn drain(&mut self) {}
        fn receive(&mut self) -> Result<Receive<AudioSamples>, MediaError> {
            Ok(Receive::NeedInput)
        }
        fn flush(&mut self) {}
        fn set_output_rate(&mut self, _sample_rate: u32) {}
        fn set_output_channels(&mut self, _channels: u16) {}
    }

    #[test]
    fn a_slow_decoder_never_blocks_the_thread_that_pushes_packets() {
        let (producer, _consumer) = audio_ring_buffer(PacketAudio::ring_config());
        let mut a = PacketAudio::new(
            Box::new(Slow(Duration::from_millis(40))),
            producer,
            AudioHandle::new(),
            Box::new(Log::default()),
        );
        let began = std::time::Instant::now();
        for _ in 0..8 {
            a.push(packet()).unwrap();
        }
        let pushed_in = began.elapsed();
        assert!(
            pushed_in < Duration::from_millis(40),
            "eight packets of a 40 ms decoder took {pushed_in:?} on the caller"
        );
        settle(&a);
        assert!(began.elapsed() >= Duration::from_millis(320));
    }

    #[test]
    fn packets_still_being_decoded_count_against_the_room_so_the_ring_is_not_overrun() {
        let (mut a, rig) = audio(vec![Block {
            pts: Duration::ZERO,
            frames: 4_000,
        }]);
        a.push(packet()).unwrap();
        settle(&a);
        assert!(a.has_room());
        let before = a.fill_level();
        let mut sent = 0;
        while a.has_room() {
            rig.blocks.lock().unwrap().push_back(Block {
                pts: Duration::from_millis(83 * (sent + 1)),
                frames: 4_000,
            });
            a.push(packet()).unwrap();
            sent += 1;
            assert!(sent < 100, "room never ran out");
        }
        settle(&a);
        assert!(a.fill_level() > before);
        assert!(
            a.fill_level() <= a.capacity() / 2 + 8_000,
            "{} of {}",
            a.fill_level(),
            a.capacity()
        );
    }

    #[test]
    fn a_flush_drops_packets_that_were_still_waiting_to_be_decoded() {
        let (producer, _consumer) = audio_ring_buffer(PacketAudio::ring_config());
        let blocks = Arc::new(Mutex::new(VecDeque::new()));
        struct Gate {
            blocks: Arc<Mutex<VecDeque<Block>>>,
            hold: Duration,
        }
        impl AudioDecode for Gate {
            fn send(&mut self, _packet: &Packet) -> Result<(), MediaError> {
                std::thread::sleep(self.hold);
                Ok(())
            }
            fn drain(&mut self) {}
            fn receive(&mut self) -> Result<Receive<AudioSamples>, MediaError> {
                Ok(match self.blocks.lock().unwrap().pop_front() {
                    Some(b) => Receive::Item(AudioSamples {
                        data: vec![0.25; b.frames * 2],
                        sample_rate: OUTPUT_RATE,
                        channels: 2,
                        pts: b.pts,
                    }),
                    None => Receive::NeedInput,
                })
            }
            fn flush(&mut self) {}
            fn set_output_rate(&mut self, _sample_rate: u32) {}
            fn set_output_channels(&mut self, _channels: u16) {}
        }
        for n in 0..4u64 {
            blocks.lock().unwrap().push_back(Block {
                pts: Duration::from_secs(5) + Duration::from_millis(21 * n),
                frames: 1024,
            });
        }
        let mut a = PacketAudio::new(
            Box::new(Gate {
                blocks: blocks.clone(),
                hold: Duration::from_millis(30),
            }),
            producer,
            AudioHandle::new(),
            Box::new(Log::default()),
        );
        for _ in 0..4 {
            a.push(packet()).unwrap();
        }
        a.flush();
        settle(&a);
        assert_eq!(
            a.fill_level(),
            0,
            "nothing from before the seek reached the ring"
        );
        blocks.lock().unwrap().clear();
        blocks.lock().unwrap().push_back(Block {
            pts: Duration::from_secs(90),
            frames: 512,
        });
        a.push(packet()).unwrap();
        settle(&a);
        assert_eq!(a.handle().audio_base_pts(), Some(Duration::from_secs(90)));
    }

    #[test]
    fn the_clock_is_not_ready_until_the_first_decoded_block_has_set_its_base() {
        let (producer, _consumer) = audio_ring_buffer(PacketAudio::ring_config());
        let gate = Arc::new(std::sync::atomic::AtomicBool::new(true));
        struct Held(Arc<std::sync::atomic::AtomicBool>, bool);
        impl AudioDecode for Held {
            fn send(&mut self, _packet: &Packet) -> Result<(), MediaError> {
                while self.0.load(std::sync::atomic::Ordering::Acquire) {
                    std::thread::yield_now();
                }
                self.1 = true;
                Ok(())
            }
            fn drain(&mut self) {}
            fn receive(&mut self) -> Result<Receive<AudioSamples>, MediaError> {
                Ok(if std::mem::take(&mut self.1) {
                    Receive::Item(AudioSamples {
                        data: vec![0.25; 1024 * 2],
                        sample_rate: OUTPUT_RATE,
                        channels: 2,
                        pts: Duration::from_secs(1291),
                    })
                } else {
                    Receive::NeedInput
                })
            }
            fn flush(&mut self) {}
            fn set_output_rate(&mut self, _sample_rate: u32) {}
            fn set_output_channels(&mut self, _channels: u16) {}
        }
        let mut a = PacketAudio::new(
            Box::new(Held(gate.clone(), false)),
            producer,
            AudioHandle::new(),
            Box::new(Log::default()),
        );
        a.push(packet()).unwrap();
        a.start();
        assert!(
            !a.clock_ready(),
            "a clock with no audio base would time the first video frames wrongly"
        );
        gate.store(false, std::sync::atomic::Ordering::Release);
        settle(&a);
        assert!(a.clock_ready());
        assert_eq!(a.handle().audio_base_pts(), Some(Duration::from_secs(1291)));
    }

    #[test]
    fn a_decode_error_on_the_worker_reaches_the_caller_on_the_next_push() {
        struct Broken;
        impl AudioDecode for Broken {
            fn send(&mut self, _packet: &Packet) -> Result<(), MediaError> {
                Ok(())
            }
            fn drain(&mut self) {}
            fn receive(&mut self) -> Result<Receive<AudioSamples>, MediaError> {
                Err(MediaError::Decode("bad frame".into()))
            }
            fn flush(&mut self) {}
            fn set_output_rate(&mut self, _sample_rate: u32) {}
            fn set_output_channels(&mut self, _channels: u16) {}
        }
        let (producer, _consumer) = audio_ring_buffer(PacketAudio::ring_config());
        let mut a = PacketAudio::new(
            Box::new(Broken),
            producer,
            AudioHandle::new(),
            Box::new(Log::default()),
        );
        a.push(packet()).unwrap();
        settle(&a);
        let err = a.push(packet()).unwrap_err();
        assert!(err.to_string().contains("bad frame"), "{err}");
    }

    struct Rig {
        log: Arc<Mutex<Vec<&'static str>>>,
        flushes: Arc<Mutex<u32>>,
        blocks: Arc<Mutex<VecDeque<Block>>>,
    }

    #[test]
    fn the_first_samples_set_the_clock_base_and_every_block_reaches_the_ring() {
        let (mut a, _) = audio(vec![
            Block {
                pts: Duration::from_millis(1500),
                frames: 1024,
            },
            Block {
                pts: Duration::from_millis(1521),
                frames: 1024,
            },
        ]);
        a.push(packet()).unwrap();
        settle(&a);
        assert_eq!(
            a.handle().audio_base_pts(),
            Some(Duration::from_millis(1500))
        );
        assert_eq!(a.fill_level(), 2032 * 2);
        assert!(a.has_room());
    }

    #[test]
    fn a_flush_resets_the_ring_the_decoder_the_device_and_the_clock_base() {
        let (mut a, rig) = audio(vec![Block {
            pts: Duration::from_secs(5),
            frames: 512,
        }]);
        a.push(packet()).unwrap();
        settle(&a);
        a.flush();
        settle(&a);
        assert_eq!(*rig.flushes.lock().unwrap(), 1);
        assert_eq!(*rig.log.lock().unwrap(), vec!["flush"]);
        assert_eq!(a.handle().audio_base_pts(), Some(Duration::from_secs(5)));
        rig.blocks.lock().unwrap().push_back(Block {
            pts: Duration::from_secs(9),
            frames: 8,
        });
        a.push(packet()).unwrap();
        settle(&a);
        assert_eq!(a.handle().audio_base_pts(), Some(Duration::from_secs(9)));
    }

    #[test]
    fn start_opens_the_playback_epoch_and_pause_stops_the_device() {
        let (mut a, rig) = audio(Vec::new());
        assert!(a.handle().playback_epoch().is_none());
        a.start();
        assert!(a.handle().playback_epoch().is_some());
        a.pause();
        a.play();
        assert_eq!(*rig.log.lock().unwrap(), vec!["play", "pause", "play"]);
    }

    #[test]
    fn the_ring_stops_asking_for_packets_when_half_full_and_is_drained_after_the_end() {
        let (mut a, _) = audio(vec![Block {
            pts: Duration::ZERO,
            frames: 30_000,
        }]);
        assert!(a.has_room());
        a.push(packet()).unwrap();
        settle(&a);
        assert!(!a.has_room());
        assert!(!a.is_drained());
        let (mut empty, _) = audio(Vec::new());
        empty.finish().unwrap();
        settle(&empty);
        assert!(empty.is_drained());
    }

    #[cfg(any(
        all(target_os = "linux", feature = "device-audio"),
        target_os = "macos",
        target_os = "windows",
        target_os = "android"
    ))]
    #[test]
    fn the_null_output_plays_the_ring_at_the_output_rate_and_moves_the_clock() {
        let decoder = Fake {
            blocks: Arc::new(Mutex::new(
                vec![Block {
                    pts: Duration::from_secs(3),
                    frames: 48_000,
                }]
                .into(),
            )),
            flushes: Arc::new(Mutex::new(0)),
        };
        let mut a = PacketAudio::open_null(Box::new(decoder), AudioHandle::new(), 1.0);
        a.push(packet()).unwrap();
        settle(&a);
        a.start();
        std::thread::sleep(Duration::from_millis(300));
        let at = a.position();
        assert!(
            at > Duration::from_millis(3150) && at < Duration::from_millis(3600),
            "{at:?}"
        );
        a.pause();
        std::thread::sleep(Duration::from_millis(50));
        let paused = a.position();
        std::thread::sleep(Duration::from_millis(100));
        assert_eq!(a.position(), paused);
        assert!(a.metrics().total_read > 0);
    }

    #[test]
    fn a_tail_shorter_than_the_prefill_still_plays_out_after_finish() {
        let (producer, mut consumer) = audio_ring_buffer(PacketAudio::ring_config());
        let decoder = Fake {
            blocks: Arc::new(Mutex::new(
                vec![Block {
                    pts: Duration::from_secs(59),
                    frames: 100,
                }]
                .into(),
            )),
            flushes: Arc::new(Mutex::new(0)),
        };
        let mut a = PacketAudio::new(
            Box::new(decoder),
            producer,
            AudioHandle::new(),
            Box::new(Log::default()),
        );
        a.flush();
        assert_eq!(consumer.read_sample(), ReadSample::Flushed);
        a.push(packet()).unwrap();
        settle(&a);
        a.finish().unwrap();
        settle(&a);
        let mut got = 0;
        while let ReadSample::Sample(_) = consumer.read_sample() {
            got += 1;
        }
        assert_eq!(got, 200);
        assert!(a.is_drained());
    }

    #[test]
    fn whole_blocks_come_out_of_the_ring_in_order() {
        let (producer, mut consumer) = audio_ring_buffer(RingBufferConfig {
            capacity_samples: 4096,
            prefill_samples: 0,
        });
        let decoder = Fake {
            blocks: Arc::new(Mutex::new(
                vec![Block {
                    pts: Duration::ZERO,
                    frames: 4,
                }]
                .into(),
            )),
            flushes: Arc::new(Mutex::new(0)),
        };
        let mut a = PacketAudio::new(
            Box::new(decoder),
            producer,
            AudioHandle::new(),
            Box::new(Log::default()),
        );
        a.push(packet()).unwrap();
        settle(&a);
        let mut got = 0;
        while let ReadSample::Sample(s) = consumer.read_sample() {
            assert_eq!(s, 0.25);
            got += 1;
        }
        assert_eq!(got, 8);
    }
}
