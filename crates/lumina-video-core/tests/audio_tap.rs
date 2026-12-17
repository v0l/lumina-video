#![cfg(all(
    feature = "device-audio",
    any(target_os = "linux", target_os = "macos", target_os = "windows")
))]

use std::time::{Duration, Instant};

use lumina_video_core::audio::{AudioHandle, AudioSamples};
use lumina_video_core::media_backend::{AudioDecode, MediaError, Packet, PacketPayload, Receive};
use lumina_video_core::packet_audio::{PacketAudio, OUTPUT_CHANNELS, OUTPUT_RATE};

const WINDOW: usize = 2048;
const BIN: usize = 64;
const BLOCK_FRAMES: usize = 960;

struct Empty;

impl PacketPayload for Empty {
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

struct Sine {
    hz: f64,
    next_frame: u64,
    pending: bool,
}

impl Sine {
    fn value(&self, frame: u64) -> f32 {
        (std::f64::consts::TAU * self.hz * frame as f64 / f64::from(OUTPUT_RATE)).sin() as f32 * 0.5
    }
}

impl AudioDecode for Sine {
    fn send(&mut self, _packet: &Packet) -> Result<(), MediaError> {
        self.pending = true;
        Ok(())
    }
    fn drain(&mut self) {}
    fn receive(&mut self) -> Result<Receive<AudioSamples>, MediaError> {
        if !self.pending {
            return Ok(Receive::NeedInput);
        }
        self.pending = false;
        let first = self.next_frame;
        let mut data = Vec::with_capacity(BLOCK_FRAMES * usize::from(OUTPUT_CHANNELS));
        for frame in first..first + BLOCK_FRAMES as u64 {
            let v = self.value(frame);
            data.extend(std::iter::repeat_n(v, usize::from(OUTPUT_CHANNELS)));
        }
        self.next_frame += BLOCK_FRAMES as u64;
        Ok(Receive::Item(AudioSamples {
            data,
            sample_rate: OUTPUT_RATE,
            channels: OUTPUT_CHANNELS,
            pts: Duration::from_secs_f64(first as f64 / f64::from(OUTPUT_RATE)),
        }))
    }
    fn flush(&mut self) {}
    fn set_output_rate(&mut self, _sample_rate: u32) {}
    fn set_output_channels(&mut self, _channels: u16) {}
}

fn packet() -> Packet {
    Packet {
        stream: 0,
        pts: None,
        dts: None,
        duration: 0,
        keyframe: true,
        payload: Box::new(Empty),
    }
}

fn start_tone(hz: f64) -> (PacketAudio, AudioHandle) {
    let handle = AudioHandle::new();
    let decoder = Sine {
        hz,
        next_frame: 0,
        pending: false,
    };
    let mut audio = PacketAudio::open_null(Box::new(decoder), handle.clone(), 1.0);
    audio.start();
    (audio, handle)
}

fn keep_fed(audio: &mut PacketAudio) {
    audio.feed_mut().service();
    while audio.has_room() {
        audio.push(&packet()).expect("push");
    }
}

fn run_for(audio: &mut PacketAudio, span: Duration, mut each: impl FnMut()) {
    let until = Instant::now() + span;
    while Instant::now() < until {
        keep_fed(audio);
        each();
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn dominant_bin(window: &[f32]) -> usize {
    let n = window.len();
    (1..n / 2)
        .map(|k| {
            let (mut re, mut im) = (0.0f64, 0.0f64);
            for (i, s) in window.iter().enumerate() {
                let angle = std::f64::consts::TAU * (k * i) as f64 / n as f64;
                re += f64::from(*s) * angle.cos();
                im -= f64::from(*s) * angle.sin();
            }
            (k, re * re + im * im)
        })
        .max_by(|a, b| a.1.total_cmp(&b.1))
        .map(|(k, _)| k)
        .unwrap_or(0)
}

fn left_channel(interleaved: &[f32], channels: usize) -> Vec<f32> {
    interleaved.chunks(channels).map(|f| f[0]).collect()
}

#[test]
fn a_played_tone_is_read_back_at_its_frequency_with_media_time_on_the_clock() {
    let hz = (BIN as f64) * f64::from(OUTPUT_RATE) / WINDOW as f64;
    let (mut audio, handle) = start_tone(hz);
    let mut tap = handle.audio_tap(WINDOW * 4);
    let mut out = Vec::new();
    let mut seen = Vec::new();
    run_for(&mut audio, Duration::from_millis(1500), || {
        let info = tap.read_latest(WINDOW, &mut out);
        if out.len() == WINDOW * usize::from(OUTPUT_CHANNELS) {
            seen.push((info, out.clone()));
        }
    });
    let (info, window) = seen.last().expect("the tap returned a full window");
    assert_eq!(info.sample_rate, OUTPUT_RATE);
    assert_eq!(info.channels, OUTPUT_CHANNELS);
    let mono = left_channel(window, usize::from(info.channels));
    let bin = dominant_bin(&mono);
    assert_eq!(
        bin as f64 * f64::from(info.sample_rate) / WINDOW as f64,
        hz,
        "dominant bin {bin}"
    );

    let probe = Sine {
        hz,
        next_frame: 0,
        pending: false,
    };
    for (info, window) in &seen {
        let frame = (info.media_time.as_secs_f64() * f64::from(OUTPUT_RATE)).round() as u64;
        let expected = probe.value(frame);
        let first = window.first().copied().unwrap_or(f32::NAN);
        assert!(
            (first - expected).abs() < 0.02,
            "first sample {first} at media time {:?} expected {expected}",
            info.media_time
        );
    }
    let first_time = seen.first().map(|(i, _)| i.media_time).unwrap_or_default();
    let last_time = info.media_time;
    assert!(
        last_time > first_time + Duration::from_millis(500),
        "media time went from {first_time:?} to {last_time:?}"
    );
    let mut previous = Duration::ZERO;
    for (info, _) in &seen {
        assert!(info.media_time >= previous, "media time went backwards");
        previous = info.media_time;
    }
}

#[test]
fn a_reader_that_stalls_sees_dropped_frames_and_playback_carries_on() {
    let (mut audio, handle) = start_tone(1000.0);
    let mut tap = handle.audio_tap(256);
    let mut out = Vec::new();
    run_for(&mut audio, Duration::from_millis(300), || {});
    let before = handle.position();
    run_for(&mut audio, Duration::from_millis(700), || {});
    let after = handle.position();
    assert!(
        after >= before + Duration::from_millis(400),
        "the clock moved from {before:?} to {after:?} while the reader stalled"
    );
    let info = tap.read_latest(256, &mut out);
    assert!(info.dropped > 0, "dropped {}", info.dropped);
    assert_eq!(out.len(), 256 * usize::from(OUTPUT_CHANNELS));
    let again = tap.read_latest(256, &mut out);
    assert_eq!(again.dropped, info.dropped);
}

#[test]
fn a_tap_attached_after_playback_began_gets_data_and_none_is_returned_before() {
    let (mut audio, handle) = start_tone(1000.0);
    let mut tap = handle.audio_tap(1024);
    let mut out = Vec::new();
    let info = tap.read_latest(256, &mut out);
    assert!(out.is_empty());
    assert_eq!(info.dropped, 0);
    run_for(&mut audio, Duration::from_millis(300), || {});
    let info = tap.read_latest(256, &mut out);
    assert_eq!(out.len(), 256 * usize::from(info.channels));
}
