use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use crate::audio::{AudioHandle, PlayedTap};

const DIGIT_BASE: u64 = 4096;
const PCM_FULL_SCALE: f64 = 32768.0;
const PCM_STEP: i16 = 7;
const WAVE_FORMAT_EXTENSIBLE: u16 = 0xFFFE;
const STEREO_CHANNEL_MASK: u32 = 0b11;
const PCM_SUBFORMAT: [u8; 16] = [
    0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x10, 0x00, 0x80, 0x00, 0x00, 0xAA, 0x00, 0x38, 0x9B, 0x71,
];

pub const NUMBERED_CHANNELS: usize = 2;

pub fn frames_a_numbered_clip_can_hold() -> u64 {
    DIGIT_BASE * DIGIT_BASE
}

fn digit_sample(d: u64) -> i16 {
    (d as i16 + 1) * PCM_STEP
}

pub fn encode_frame(n: u64) -> [i16; NUMBERED_CHANNELS] {
    [digit_sample(n % DIGIT_BASE), digit_sample(n / DIGIT_BASE)]
}

pub fn decode_frame(left: f32, right: f32) -> Option<u64> {
    let digit = |v: f32| {
        let scaled = f64::from(v) * PCM_FULL_SCALE / f64::from(PCM_STEP);
        let rounded = scaled.round();
        let exact = (scaled - rounded).abs() < 1e-3;
        (exact && rounded >= 1.0 && rounded <= DIGIT_BASE as f64).then(|| rounded as u64 - 1)
    };
    Some(digit(right)? * DIGIT_BASE + digit(left)?)
}

pub fn encode_frame_f32(n: u64) -> [f32; NUMBERED_CHANNELS] {
    encode_frame(n).map(|s| (f64::from(s) / PCM_FULL_SCALE) as f32)
}

pub fn numbered_audio_clip(sample_rate: u32, frames: u64) -> Vec<u8> {
    let frames = frames.min(frames_a_numbered_clip_can_hold());
    let channels = NUMBERED_CHANNELS as u32;
    let bytes_per_sample = 2u32;
    let data_len = (frames as u32) * channels * bytes_per_sample;
    let fmt_len = 40u32;
    let mut out = Vec::with_capacity(48 + data_len as usize);
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&(12 + fmt_len + data_len).to_le_bytes());
    out.extend_from_slice(b"WAVEfmt ");
    out.extend_from_slice(&fmt_len.to_le_bytes());
    out.extend_from_slice(&WAVE_FORMAT_EXTENSIBLE.to_le_bytes());
    out.extend_from_slice(&(channels as u16).to_le_bytes());
    out.extend_from_slice(&sample_rate.to_le_bytes());
    out.extend_from_slice(&(sample_rate * channels * bytes_per_sample).to_le_bytes());
    out.extend_from_slice(&((channels * bytes_per_sample) as u16).to_le_bytes());
    out.extend_from_slice(&16u16.to_le_bytes());
    out.extend_from_slice(&22u16.to_le_bytes());
    out.extend_from_slice(&16u16.to_le_bytes());
    out.extend_from_slice(&STEREO_CHANNEL_MASK.to_le_bytes());
    out.extend_from_slice(&PCM_SUBFORMAT);
    out.extend_from_slice(b"data");
    out.extend_from_slice(&data_len.to_le_bytes());
    for n in 0..frames {
        for v in encode_frame(n) {
            out.extend_from_slice(&v.to_le_bytes());
        }
    }
    out
}

#[derive(Default)]
struct Run {
    last: Option<u64>,
    starts: Vec<u64>,
}

#[derive(Default)]
pub struct PlayedOrder {
    run: Mutex<Run>,
    frames: AtomicU64,
    violations: AtomicU64,
    worst_back: AtomicU64,
    offered: AtomicU64,
    first_nonzero_bits: AtomicU64,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PlayedOrderReading {
    pub frames: u64,
    pub violations: u64,
    pub worst_back_frames: u64,
    pub run_starts: Vec<u64>,
}

impl PlayedOrder {
    pub fn attach(handle: &AudioHandle) -> Arc<PlayedOrder> {
        let order = Arc::new(PlayedOrder::default());
        let tap = Arc::clone(&order);
        let tap: PlayedTap = Arc::new(move |buffer, flushes| tap.observe(buffer, flushes));
        handle.set_played_tap(Some(tap));
        order
    }

    pub fn observe(&self, buffer: &[f32], flushes_applied: u64) {
        self.offered.fetch_add(buffer.len() as u64, Ordering::Relaxed);
        if let Some(v) = buffer.iter().find(|v| **v != 0.0) {
            self.first_nonzero_bits.store(u64::from(v.to_bits()) + 1, Ordering::Relaxed);
        }
        let mut run = self.run.lock().unwrap_or_else(|e| e.into_inner());
        if flushes_applied > 0 {
            run.last = None;
            return;
        }
        for frame in buffer.chunks_exact(NUMBERED_CHANNELS) {
            let (Some(&left), Some(&right)) = (frame.first(), frame.get(1)) else {
                continue;
            };
            let Some(n) = decode_frame(left, right) else {
                continue;
            };
            self.frames.fetch_add(1, Ordering::Relaxed);
            match run.last {
                Some(last) if n <= last => {
                    self.violations.fetch_add(1, Ordering::Relaxed);
                    self.worst_back.fetch_max(last - n + 1, Ordering::Relaxed);
                }
                Some(_) => {}
                None => run.starts.push(n),
            }
            run.last = Some(n);
        }
    }

    pub fn raw(&self) -> (u64, Option<f32>) {
        let bits = self.first_nonzero_bits.load(Ordering::Relaxed);
        (
            self.offered.load(Ordering::Relaxed),
            bits.checked_sub(1).map(|b| f32::from_bits(b as u32)),
        )
    }

    pub fn reading(&self) -> PlayedOrderReading {
        let run = self.run.lock().unwrap_or_else(|e| e.into_inner());
        PlayedOrderReading {
            frames: self.frames.load(Ordering::Relaxed),
            violations: self.violations.load(Ordering::Relaxed),
            worst_back_frames: self.worst_back.load(Ordering::Relaxed),
            run_starts: run.starts.clone(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_frame_number_decodes_back_to_itself() {
        for n in (0..frames_a_numbered_clip_can_hold()).step_by(7) {
            let [l, r] = encode_frame_f32(n);
            assert_eq!(decode_frame(l, r), Some(n));
        }
        let [l, r] = encode_frame_f32(frames_a_numbered_clip_can_hold() - 1);
        assert_eq!(
            decode_frame(l, r),
            Some(frames_a_numbered_clip_can_hold() - 1)
        );
        assert_eq!(decode_frame(0.0, 0.0), None);
    }

    #[test]
    fn a_repeat_and_a_backward_jump_are_counted_and_a_flush_starts_a_new_run() {
        let order = PlayedOrder::default();
        let frames = |ns: &[u64]| -> Vec<f32> { ns.iter().flat_map(|n| encode_frame_f32(*n)).collect() };
        order.observe(&frames(&[10, 11, 12, 12, 13, 5, 6]), 0);
        let r = order.reading();
        assert_eq!(r.violations, 2);
        assert_eq!(r.worst_back_frames, 9);
        order.observe(&frames(&[1]), 1);
        order.observe(&frames(&[2, 3]), 0);
        let r = order.reading();
        assert_eq!(r.violations, 2);
        assert_eq!(r.run_starts, vec![10, 2]);
    }
}
