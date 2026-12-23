#![cfg(all(
    target_os = "linux",
    feature = "ffmpeg",
    any(feature = "hwmedia", feature = "tv-pipeline")
))]

use std::sync::Arc;

use lumina_video_core::ffmpeg_media::FfmpegDemuxerProvider;
use lumina_video_core::media_backend::{DemuxerProvider, StreamKind};
use lumina_video_core::presented::{packet_pts_us, VideoSeam};
use sha2::{Digest, Sha256};

fn recorded() -> Vec<(String, Vec<String>, Vec<i64>)> {
    let text = include_str!("data/old_packet_sequence.txt");
    let mut out: Vec<(String, Vec<String>, Vec<i64>)> = Vec::new();
    for line in text.lines() {
        if let Some(file) = line.strip_prefix("file ") {
            out.push((file.to_string(), Vec::new(), Vec::new()));
        } else if let Some(v) = line.strip_prefix("V ") {
            out.last_mut().unwrap().1.push(v.to_string());
        } else if let Some(a) = line.strip_prefix("A ") {
            out.last_mut()
                .unwrap()
                .2
                .push(a.split(' ').next().unwrap().parse().unwrap());
        }
    }
    out
}

fn new_path(file: &str) -> (Vec<String>, Vec<i64>) {
    let path = format!("{}/tests/data/{file}", env!("CARGO_MANIFEST_DIR"));
    let mut d = Arc::new(FfmpegDemuxerProvider).open(&path).unwrap();
    let info = d.info().clone();
    let origin = info.origin();
    let seam = info
        .best(StreamKind::Video)
        .map(|v| VideoSeam::new(v, origin));
    let audio = info.best(StreamKind::Audio).cloned();
    let (mut video, mut sound) = (Vec::new(), Vec::new());
    while let Some(p) = d.read().unwrap() {
        if let Some(c) = seam.as_ref().and_then(|s| s.chunk(&p).unwrap()) {
            let hash = Sha256::digest(&c.data);
            video.push(format!(
                "{} {} {} {:x}",
                c.pts_us,
                u8::from(c.key),
                c.data.len(),
                u64::from_be_bytes(hash[..8].try_into().unwrap())
            ));
        } else if let Some(a) = audio.as_ref().filter(|a| a.index == p.stream) {
            sound.push(packet_pts_us(&p, a.time_base, origin.as_micros() as i64).unwrap());
        }
    }
    (video, sound)
}

fn video_pts(line: &str) -> i64 {
    line.split(' ').next().unwrap().parse().unwrap()
}

fn without_pts(line: &str) -> &str {
    line.split_once(' ').unwrap().1
}

#[test]
fn an_interlaced_broadcast_clip_is_presented_in_strictly_increasing_order_one_frame_apart() {
    use lumina_video_core::presented_pacing::DecodePacer;
    let (video, _) = new_path("synth_h264_interlaced_tff.ts");
    let decode_order: Vec<i64> = video.iter().map(|v| video_pts(v)).collect();
    assert!(decode_order.len() >= 290, "{} frames", decode_order.len());
    assert!(
        decode_order.windows(2).any(|w| w[1] < w[0]),
        "the clip has no B frame reordering, the test proves nothing"
    );
    let mut pacer = DecodePacer::default();
    let mut shown = Vec::new();
    for (i, pts) in decode_order.iter().enumerate() {
        pacer.push(*pts);
        if i >= 3 {
            shown.push(pacer.deadline().unwrap());
            pacer.release();
        }
    }
    while let Some(d) = pacer.deadline() {
        shown.push(d);
        pacer.release();
    }
    let gaps: Vec<i64> = shown.windows(2).map(|w| w[1] - w[0]).collect();
    assert!(
        gaps.iter().all(|g| *g == 40_000),
        "{:?}",
        gaps.iter()
            .filter(|g| **g != 40_000)
            .take(5)
            .collect::<Vec<_>>()
    );
}

#[test]
fn the_fake_ndl_gets_the_same_video_packets_and_timestamps_as_the_old_demuxer() {
    for (file, old_video, old_audio) in recorded() {
        let (video, audio) = new_path(&file);
        assert_eq!(video.len(), old_video.len(), "{file}: video packet count");
        let shift = video.first().map(|v| video_pts(v)).unwrap_or(0)
            - old_video.first().map(|v| video_pts(v)).unwrap_or(0);
        for (i, (new, old)) in video.iter().zip(&old_video).enumerate() {
            assert_eq!(
                without_pts(new),
                without_pts(old),
                "{file}: video packet {i} key bytes hash"
            );
            assert_eq!(
                video_pts(new) - video_pts(old),
                shift,
                "{file}: video packet {i} pts"
            );
        }
        assert!(
            shift.abs() <= 10_000,
            "{file}: whole timeline moved by {shift} us"
        );
        assert!(audio.len() >= old_audio.len(), "{file}: audio packet count");
        let (Some(new_a), Some(old_a)) = (audio.first(), old_audio.first()) else {
            continue;
        };
        let av_new = new_a - video.first().map(|v| video_pts(v)).unwrap_or(0);
        let av_old = old_a - old_video.first().map(|v| video_pts(v)).unwrap_or(0);
        assert!(
            (av_new - av_old).abs() <= 5_000,
            "{file}: audio against video moved from {av_old} to {av_new} us"
        );
    }
}
