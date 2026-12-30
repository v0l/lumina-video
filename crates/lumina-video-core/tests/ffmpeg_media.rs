#![cfg(all(
    feature = "ffmpeg",
    any(target_os = "linux", target_os = "macos", target_os = "windows")
))]

mod common;

use std::sync::Arc;
use std::time::Duration;

use lumina_video_core::audio::AudioHandle;
use lumina_video_core::audio_decoder::AudioDecoder;
use lumina_video_core::audio_ring_buffer::{audio_ring_buffer, RingBufferConfig};
use lumina_video_core::colour::{DolbyVisionBase, DolbyVisionProfile, Matrix, Primaries, Transfer};
use lumina_video_core::decode_path::{
    DecodePath, DecodePathReason, DecoderFactory, FallbackDecoder, HardwareProbe, StreamParams,
};
use lumina_video_core::media_backend::{default_providers, AudioOutput, MediaProviders};
use lumina_video_core::media_decoder::{MediaAudioDecoder, MediaVideoDecoder};
use lumina_video_core::media_info::SubtitleKind;
use lumina_video_core::ring_feed::RingFeed;
use lumina_video_core::video::{PixelFormat, VideoDecoderBackend, VideoError};

fn providers() -> Arc<MediaProviders> {
    Arc::new(default_providers().expect("ffmpeg backend"))
}

fn fixture() -> Option<(std::path::PathBuf, std::path::PathBuf)> {
    if !common::ffmpeg_available() {
        eprintln!("ffmpeg missing, skipping");
        return None;
    }
    let dir = common::scratch_dir("ffmpeg-media");
    let mkv = common::rich_mkv(&dir);
    Some((dir, mkv))
}

fn open(path: &std::path::Path) -> MediaVideoDecoder {
    MediaVideoDecoder::open_with(path.to_str().unwrap(), providers(), true).expect("open")
}

#[test]
fn software_decode_yields_planar_frames_from_zero() {
    let Some((_dir, mkv)) = fixture() else { return };
    let mut d = open(&mkv);
    assert_eq!(d.metadata().width, 320);
    assert_eq!(d.metadata().height, 240);
    let first = d.decode_next().unwrap().unwrap();
    assert_eq!(first.pts, Duration::ZERO);
    let cpu = first.frame.as_cpu().unwrap();
    assert_eq!(cpu.format, PixelFormat::Yuv420p);
    assert_eq!(cpu.planes.len(), 3);
    assert_eq!(cpu.planes[0].data.len(), 320 * 240);
    let mut count = 1;
    let mut last = first.pts;
    while let Some(f) = d.decode_next().unwrap() {
        assert!(f.pts >= last);
        last = f.pts;
        count += 1;
    }
    assert_eq!(count, 200);
    assert!(d.is_eof());
}

#[test]
fn tracks_chapters_and_subtitles_come_from_the_container() {
    let Some((_dir, mkv)) = fixture() else { return };
    let d = open(&mkv);
    let info = d.media_info().unwrap().snapshot();
    assert_eq!(info.audio_tracks.len(), 2);
    assert_eq!(info.audio_tracks[0].language.as_deref(), Some("en"));
    assert_eq!(info.audio_tracks[1].language.as_deref(), Some("fr"));
    assert_eq!(
        info.audio_tracks[0].title.as_deref(),
        Some("English Stereo")
    );
    assert_eq!(info.subtitle_tracks.len(), 2);
    assert!(info.subtitle_tracks[1].forced);
    assert_eq!(info.subtitle_tracks[0].kind, SubtitleKind::Text);
    assert_eq!(info.chapters.len(), 2);
    assert_eq!(info.chapters[0].title.as_deref(), Some("Opening"));
    assert_eq!(info.chapters[1].start, Duration::from_secs(4));
    assert_eq!(info.speed, 1.0);
}

#[test]
fn an_audio_layout_the_decoder_cannot_produce_is_rounded_down_at_open() {
    let Some((_dir, mkv)) = fixture() else { return };
    for (asked, produced) in [(6u16, 6u16), (3, 2), (7, 6)] {
        let mut decoder = MediaAudioDecoder::open(
            mkv.to_str().unwrap(),
            providers(),
            AudioOutput {
                sample_rate: 48_000,
                channels: asked,
            },
            true,
        )
        .expect("open");
        let samples = decoder.decode_next().unwrap().expect("samples");
        assert_eq!(samples.channels, produced, "asked for {asked}");
    }
}

#[test]
fn full_range_video_is_not_decoded_as_limited_range() {
    if !common::ffmpeg_available() {
        return;
    }
    let dir = common::scratch_dir("ffmpeg-fullrange");
    std::fs::create_dir_all(&dir).expect("dir");
    let mkv = dir.join("full.mkv");
    let status = std::process::Command::new("ffmpeg")
        .args(["-hide_banner", "-loglevel", "error", "-y"])
        .args(["-f", "lavfi", "-i", "color=c=white:s=64x64:r=10:d=1"])
        .args([
            "-vf",
            "format=yuvj420p",
            "-c:v",
            "libx264",
            "-pix_fmt",
            "yuvj420p",
        ])
        .args(["-color_range", "pc"])
        .arg(&mkv)
        .status()
        .expect("run ffmpeg");
    assert!(
        status.success(),
        "ffmpeg could not make the full range fixture"
    );
    let mut d = open(&mkv);
    let frame = d.decode_next().unwrap().unwrap();
    let cpu = frame.frame.as_cpu().unwrap();
    match cpu.format {
        PixelFormat::Rgba => {
            let p = &cpu.planes[0].data;
            assert!(p[0] >= 254 && p[1] >= 254 && p[2] >= 254, "{:?}", &p[..4]);
        }
        PixelFormat::Yuv420p => panic!(
            "full range video was handed over as limited range Yuv420p, so white would render as 235 and shadows would clip"
        ),
        other => panic!("unexpected format {other:?}"),
    }
}

#[test]
fn an_escaped_less_than_in_a_subtitle_is_not_stripped_as_a_tag() {
    if !common::ffmpeg_available() {
        return;
    }
    let dir = common::scratch_dir("ffmpeg-sub-heart");
    std::fs::create_dir_all(&dir).expect("dir");
    let srt = dir.join("heart.srt");
    std::fs::write(&srt, "1\n00:00:00,500 --> 00:00:03,500\nI &lt;3 you\n").expect("srt");
    let mkv = dir.join("heart.mkv");
    let status = std::process::Command::new("ffmpeg")
        .args(["-hide_banner", "-loglevel", "error", "-y"])
        .args(["-f", "lavfi", "-i", "testsrc=s=320x240:r=25:d=4"])
        .arg("-i")
        .arg(&srt)
        .args([
            "-map", "0:v", "-map", "1:s", "-c:v", "libx264", "-pix_fmt", "yuv420p",
        ])
        .args(["-c:s", "srt"])
        .arg(&mkv)
        .status()
        .expect("run ffmpeg");
    assert!(
        status.success(),
        "ffmpeg could not make the subtitle fixture"
    );
    let mut d = open(&mkv);
    d.select_subtitle_track(Some(0)).unwrap();
    while d.decode_next().unwrap().is_some() {}
    let media = d.media_info().unwrap();
    assert_eq!(
        media.cue_at(Duration::from_secs(1)).as_deref(),
        Some("I <3 you")
    );
}

#[test]
fn selecting_a_subtitle_track_produces_cues() {
    let Some((_dir, mkv)) = fixture() else { return };
    let mut d = open(&mkv);
    d.select_subtitle_track(Some(1)).unwrap();
    while d.decode_next().unwrap().is_some() {}
    let media = d.media_info().unwrap();
    assert_eq!(
        media.cue_at(Duration::from_secs(1)).as_deref(),
        Some("Bonjour")
    );
    assert_eq!(media.snapshot().selected_subtitle, Some(1));
}

#[test]
fn selecting_a_subtitle_track_after_the_read_ahead_reached_the_end_yields_its_cues() {
    let Some((_dir, mkv)) = fixture() else { return };
    let mut d = open(&mkv);
    std::thread::sleep(Duration::from_millis(300));
    d.select_subtitle_track(Some(1)).unwrap();
    while d.decode_next().unwrap().is_some() {}
    let media = d.media_info().unwrap();
    assert_eq!(
        media.cue_at(Duration::from_secs(1)).as_deref(),
        Some("Bonjour"),
        "the subtitle cues must be read when the track is chosen after the demuxer already reached the end"
    );
    assert_eq!(media.snapshot().selected_subtitle, Some(1));
}

#[test]
fn seek_lands_on_the_requested_frame_not_the_keyframe() {
    let Some((_dir, mkv)) = fixture() else { return };
    let mut d = open(&mkv);
    d.seek(Duration::from_millis(5_000)).unwrap();
    let f = d.decode_next().unwrap().unwrap();
    assert!(f.pts >= Duration::from_millis(5_000));
    assert!(f.pts < Duration::from_millis(5_080));
    d.seek(Duration::ZERO).unwrap();
    assert_eq!(d.decode_next().unwrap().unwrap().pts, Duration::ZERO);
}

#[test]
fn an_audio_only_seek_over_http_jumps_by_the_index_instead_of_reading_the_file() {
    use lumina_video_core::media_backend::StreamKind;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    if !common::ffmpeg_available() {
        return;
    }
    let dir = common::scratch_dir("audio-seek-http");
    let mkv = dir.join("long.mkv");
    let made = std::process::Command::new("ffmpeg")
        .args(["-hide_banner", "-loglevel", "error", "-y"])
        .args(["-f", "lavfi", "-i", "testsrc=s=320x180:r=25:d=120"])
        .args([
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440:sample_rate=48000:duration=120",
        ])
        .args([
            "-c:v",
            "libx264",
            "-preset",
            "ultrafast",
            "-g",
            "50",
            "-b:v",
            "800k",
        ])
        .args(["-c:a", "aac", "-b:a", "64k"])
        .arg(&mkv)
        .status()
        .is_ok_and(|s| s.success());
    if !made {
        common::fixture_failed("long mkv");
        return;
    }
    let size = std::fs::metadata(&mkv).unwrap().len() as usize;
    let stop = Arc::new(AtomicBool::new(false));
    let starts = Arc::new(std::sync::Mutex::new(Vec::new()));
    let sent = Arc::new(AtomicUsize::new(0));
    let port = common::serve_ranged(mkv.clone(), stop.clone(), starts.clone(), sent.clone());
    let url = format!("http://127.0.0.1:{port}/long.mkv");
    let mut demuxer = providers().demuxer.open(&url).expect("open");
    let audio = demuxer
        .info()
        .best(StreamKind::Audio)
        .expect("audio")
        .clone();
    demuxer.set_active_streams(&[audio.index]).unwrap();
    let opened = starts.lock().unwrap().len();
    std::thread::sleep(Duration::from_millis(200));
    let before = sent.load(Ordering::Relaxed);
    demuxer.seek(Duration::from_secs(110)).unwrap();
    let packet = demuxer.read().unwrap().expect("a packet after the seek");
    std::thread::sleep(Duration::from_millis(200));
    let read = sent.load(Ordering::Relaxed) - before;
    stop.store(true, Ordering::Relaxed);
    let after: Vec<usize> = starts
        .lock()
        .unwrap()
        .iter()
        .skip(opened)
        .copied()
        .collect();
    let _ = std::fs::remove_dir_all(dir);
    assert_eq!(
        packet.stream, audio.index,
        "a discarded stream came back after the seek"
    );
    assert!(
        read < size / 2,
        "the seek to 110 of 120 s streamed {read} of {size} bytes (range starts {after:?}), it walked the file instead of using the index"
    );
}

#[test]
fn speed_is_validated_and_recorded() {
    let Some((_dir, mkv)) = fixture() else { return };
    let mut d = open(&mkv);
    assert!(d.set_speed(0.1).is_err());
    assert!(d.set_speed(f32::NAN).is_err());
    d.set_speed(2.0).unwrap();
    assert_eq!(d.media_info().unwrap().snapshot().speed, 2.0);
}

#[test]
fn audio_decoder_resamples_to_stereo_f32_on_mkv_and_mp4() {
    if !common::ffmpeg_available() {
        return;
    }
    let dir = common::scratch_dir("ffmpeg-audio");
    let mkv = common::rich_mkv(&dir);
    let mp4 = common::rich_mp4(&dir);
    for path in [&mkv, &mp4] {
        let mut a = AudioDecoder::new(path.to_str().unwrap(), 44_100).expect("audio open");
        println!("metadata: {:?}", a.metadata());
        match a.decode_next() {
            Ok(s) => println!(
                "first frame: {:?}",
                s.map(|s| (s.pts, s.channels, s.sample_rate, s.data.len()))
            ),
            Err(e) => println!("first frame err: {e}"),
        }
        assert_eq!(a.metadata().sample_rate, 48_000);
        let mut frames = 0usize;
        let mut total = 0usize;
        while let Some(s) = a.decode_next().unwrap() {
            assert_eq!(s.channels, 2);
            assert_eq!(s.sample_rate, 44_100);
            assert_eq!(s.data.len() % 2, 0);
            total += s.data.len() / 2;
            frames += 1;
        }
        assert!(frames > 10);
        let seconds = total as f64 / 44_100.0;
        assert!((seconds - 8.0).abs() < 0.3, "{path:?}: {seconds}");
    }
}

#[test]
fn audio_resampled_to_a_new_rate_keeps_its_tail() {
    if !common::ffmpeg_available() {
        return;
    }
    let dir = common::scratch_dir("ffmpeg-audio-tail");
    std::fs::create_dir_all(&dir).expect("dir");
    let src = dir.join("tail.flac");
    let status = std::process::Command::new("ffmpeg")
        .args(["-hide_banner", "-loglevel", "error", "-y"])
        .args([
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440:sample_rate=44100:duration=1",
        ])
        .args(["-c:a", "flac"])
        .arg(&src)
        .status()
        .expect("run ffmpeg");
    assert!(status.success(), "ffmpeg could not make the tail fixture");
    let mut a = AudioDecoder::new(src.to_str().unwrap(), 48_000).expect("audio open");
    let mut frames = 0usize;
    while let Some(s) = a.decode_next().unwrap() {
        frames += s.data.len() / 2;
    }
    let missing = 48_000usize.saturating_sub(frames);
    assert!(
        missing <= 2,
        "resampled 1 s of 44.1 kHz audio to {frames} frames at 48 kHz, {missing} lost at the end"
    );
}

#[test]
fn audio_in_blocks_shorter_than_the_container_tick_is_timed_without_gaps_or_overlaps() {
    if !common::ffmpeg_available() {
        return;
    }
    let dir = common::scratch_dir("ffmpeg-audio-short-blocks");
    std::fs::create_dir_all(&dir).expect("dir");
    let src = dir.join("short-blocks.mka");
    let status = std::process::Command::new("ffmpeg")
        .args(["-hide_banner", "-loglevel", "error", "-y"])
        .args([
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440:sample_rate=48000:duration=1",
        ])
        .args(["-ac", "2", "-c:a", "truehd", "-strict", "-2"])
        .arg(&src)
        .status()
        .expect("run ffmpeg");
    assert!(status.success(), "ffmpeg could not make the TrueHD fixture");

    let (producer, _consumer) = audio_ring_buffer(RingBufferConfig {
        capacity_samples: 1 << 18,
        prefill_samples: 0,
    });
    let mut feed = RingFeed::new(producer, AudioHandle::new(), 48_000);
    feed.handle().start_playback_epoch();

    let mut a = AudioDecoder::new(src.to_str().unwrap(), 48_000).expect("audio open");
    let mut decoded = 0usize;
    let mut blocks = 0usize;
    let mut worst_us = 0i64;
    let mut end_us: Option<u64> = None;
    while let Some(s) = a.decode_next().unwrap() {
        if let Some(end) = end_us {
            worst_us = worst_us.max((s.media_us() as i64 - end as i64).abs());
        }
        end_us = Some(s.media_end_us());
        decoded += s.data.len();
        blocks += 1;
        feed.write(&s);
    }
    let frame_us = 1_000_000 / 48_000 + 1;
    assert!(
        blocks > 500,
        "only {blocks} blocks, the fixture is not short block audio"
    );
    assert_eq!(
        feed.handle().repeat_trimmed_samples(),
        0,
        "decoded samples were cut as repeats of media already offered"
    );
    assert!(
        worst_us <= frame_us,
        "a block starts {worst_us} us away from the end of the one before it"
    );
    assert_eq!(
        feed.metrics().total_written as usize,
        decoded,
        "decoded samples were dropped on the way to the sink"
    );
}

#[test]
fn the_stream_probe_reads_field_order_scan_facts_and_the_dolby_vision_rpu() {
    use lumina_video_core::ffmpeg_media::probe_stream;
    use lumina_video_core::playback_plan::FieldOrder;
    if !common::ffmpeg_available() {
        return;
    }
    let dir = common::scratch_dir("stream-probe");
    std::fs::create_dir_all(&dir).expect("dir");
    let interlaced = dir.join("i25.ts");
    let made = std::process::Command::new("ffmpeg")
        .args(["-hide_banner", "-loglevel", "error", "-y"])
        .args([
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=720x576:rate=25:duration=4",
        ])
        .args([
            "-vf",
            "setfield=tff",
            "-c:v",
            "libx264",
            "-flags",
            "+ilme+ildct",
            "-x264opts",
            "tff=1",
        ])
        .args(["-f", "mpegts"])
        .arg(&interlaced)
        .status()
        .is_ok_and(|s| s.success());
    assert!(made, "ffmpeg could not make the interlaced fixture");
    let started = std::time::Instant::now();
    let p = probe_stream(interlaced.to_str().unwrap(), Duration::from_secs(10));
    assert_eq!(p.field_order, FieldOrder::TopFirst);
    let facts = p.scan.expect("an h264 stream is scanned");
    assert!(facts.bitrate.is_some_and(|b| b > 0), "{facts:?}");
    assert!(p.dolby_vision_rpu.is_none());
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "{:?}",
        started.elapsed()
    );

    let Some(dv) = common::dolby_vision_mp4(&dir, 8, 1, false) else {
        common::fixture_failed("an HDR test file could not be made with ffmpeg and libx265");
        return;
    };
    let p = probe_stream(dv.to_str().unwrap(), Duration::from_secs(10));
    assert!(
        p.dolby_vision_rpu.is_none(),
        "the fixture has a config box and no RPU NALs"
    );
    assert_eq!(p.field_order, FieldOrder::Progressive);
    assert!(p.colour.is_some_and(|c| c.dolby_vision.is_some()));

    if let Ok(real) = std::env::var("LUMINA_DV_RPU_FILE") {
        let p = probe_stream(&real, Duration::from_secs(20));
        let rpu = p
            .dolby_vision_rpu
            .expect("a real Dolby Vision file carries an RPU NAL");
        assert_eq!((rpu[0] >> 1) & 0x3f, 62);
    }

    let missing = probe_stream("/nonexistent/a.mkv", Duration::from_secs(2));
    assert!(missing.colour.is_none() && missing.scan.is_none());
    assert_eq!(missing.field_order, FieldOrder::Unknown);
}

#[test]
fn audio_metadata_follows_the_selected_track() {
    if !common::ffmpeg_available() {
        return;
    }
    let dir = common::scratch_dir("ffmpeg-audio-meta");
    let mp4 = common::two_audio_formats_mp4(&dir, ["en", "fr"]);
    let mut a = AudioDecoder::new(mp4.to_str().unwrap(), 48_000).expect("audio open");
    a.select_track(0).expect("select first");
    assert_eq!(
        (a.metadata().sample_rate, a.metadata().channels),
        (44_100, 2)
    );
    a.select_track(1).expect("select second");
    assert_eq!(
        (a.metadata().sample_rate, a.metadata().channels),
        (48_000, 1)
    );
    assert!(a.select_track(9).is_err());
    assert_eq!(
        (a.metadata().sample_rate, a.metadata().channels),
        (48_000, 1)
    );
}

#[test]
fn the_ffmpeg_build_has_the_https_protocol_compiled_in() {
    let p = providers();
    let err = p
        .demuxer
        .open("https://127.0.0.1:9/never.m3u8")
        .err()
        .expect("nothing listens on port 9");
    let text = err.to_string().to_ascii_lowercase();
    assert!(
        !text.contains("protocol not found"),
        "this FFmpeg build cannot open https urls: {text}"
    );
}

#[test]
fn the_decoder_only_sees_the_provider_traits() {
    let Some((_dir, mkv)) = fixture() else { return };
    let p = providers();
    assert_eq!(p.demuxer.name(), "ffmpeg");
    assert_eq!(p.software_video.name(), "ffmpeg-software");
    let demux = p.demuxer.open(mkv.to_str().unwrap()).unwrap();
    let video = demux
        .info()
        .best(lumina_video_core::media_backend::StreamKind::Video)
        .unwrap()
        .clone();
    assert!(p.software_video.supports(&video).is_ok());
    assert_eq!(video.codec, "h264");
}

#[test]
fn a_tone_played_at_another_speed_keeps_its_frequency() {
    if !common::ffmpeg_available() {
        return;
    }
    let dir = common::scratch_dir("ffmpeg-speed-pitch");
    std::fs::create_dir_all(&dir).expect("dir");
    let src = dir.join("tone.flac");
    let status = std::process::Command::new("ffmpeg")
        .args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-y",
            "-f",
            "lavfi",
            "-i",
        ])
        .arg("sine=frequency=440:sample_rate=48000:duration=4")
        .args(["-c:a", "flac"])
        .arg(&src)
        .status()
        .expect("run ffmpeg");
    assert!(status.success());
    let mut a = AudioDecoder::new(src.to_str().unwrap(), 48_000).expect("audio open");
    a.set_tempo(2.0);
    let mut left = Vec::new();
    while let Some(s) = a.decode_next().unwrap() {
        left.extend(s.data.iter().step_by(2).copied());
    }
    let rising = left
        .windows(2)
        .filter(|w| w[0] <= 0.0 && w[1] > 0.0)
        .count();
    let played_seconds = left.len() as f64 / 48_000.0;
    let hz = rising as f64 / played_seconds;
    assert!((hz - 440.0).abs() < 5.0, "2x plays at {hz} Hz");
}

#[test]
fn audio_length_follows_the_requested_speed() {
    if !common::ffmpeg_available() {
        return;
    }
    let dir = common::scratch_dir("ffmpeg-speed");
    let mkv = common::rich_mkv(&dir);
    let count = |speed: f32| -> usize {
        let mut a = AudioDecoder::new(mkv.to_str().unwrap(), 48_000).expect("audio open");
        a.set_tempo(speed);
        let mut total = 0usize;
        while let Some(s) = a.decode_next().unwrap() {
            assert_eq!(s.sample_rate, (48_000.0 / speed).round() as u32);
            total += s.data.len() / 2;
        }
        total
    };
    let normal = count(1.0);
    let double = count(2.0);
    let half = count(0.5);
    let ratio = |a: usize, b: usize| a as f64 / b as f64;
    assert!(
        (ratio(double, normal) - 0.5).abs() < 0.03,
        "{double} {normal}"
    );
    assert!((ratio(half, normal) - 2.0).abs() < 0.06, "{half} {normal}");
}

fn avcc_stream_fixture() -> Option<(std::path::PathBuf, std::path::PathBuf)> {
    if !common::ffmpeg_available() {
        return None;
    }
    let dir = common::scratch_dir("raw-h264");
    let mp4 = dir.join("raw.mp4");
    let status = std::process::Command::new("ffmpeg")
        .args(["-hide_banner", "-loglevel", "error", "-y"])
        .args(["-f", "lavfi", "-i", "testsrc2=s=320x240:r=25:d=2"])
        .args([
            "-c:v",
            "libx264",
            "-preset",
            "ultrafast",
            "-pix_fmt",
            "yuv420p",
        ])
        .args(["-g", "25", "-bf", "0"])
        .arg(&mp4)
        .status()
        .ok()?;
    if !status.success() {
        common::fixture_failed("ffmpeg cannot make the raw H.264 fixture");
        return None;
    }
    Some((dir, mp4))
}

#[test]
fn raw_access_units_decode_with_catalog_extradata_and_no_reorder_delay() {
    use lumina_video_core::media_backend::{RawCodec, RawVideoSpec, Receive, StreamKind};
    let Some((_dir, mp4)) = avcc_stream_fixture() else {
        return;
    };
    let p = providers();
    assert!(p.software_video.supports_raw(RawCodec::H264).is_ok());
    let mut demux = p.demuxer.open(mp4.to_str().unwrap()).unwrap();
    let video = demux.info().best(StreamKind::Video).unwrap().clone();
    assert!(!video.extradata.is_empty());
    let mut raw = p
        .software_video
        .open_raw(&RawVideoSpec {
            codec: RawCodec::H264,
            extradata: video.extradata.clone(),
            width: video.width,
            height: video.height,
            low_latency: true,
        })
        .unwrap();
    let mut frames = Vec::new();
    let mut sent = 0u64;
    while let Some(packet) = demux.read().unwrap() {
        if packet.stream != video.index {
            continue;
        }
        let pts_us = sent * 40_000;
        let au = raw.packets.packet(packet.bytes(), pts_us, packet.keyframe);
        raw.decoder.send(&au).unwrap();
        sent += 1;
        while let Receive::Item(f) = raw.decoder.receive().unwrap() {
            frames.push(f.pts);
        }
        assert_eq!(
            frames.len() as u64,
            sent,
            "low latency decode must return a frame for every access unit"
        );
    }
    assert_eq!(sent, 50);
    assert_eq!(frames[0], Duration::ZERO);
    assert_eq!(frames[49], Duration::from_millis(1960));
    assert!(frames.windows(2).all(|w| w[1] > w[0]));
}

struct Never;

impl HardwareProbe for Never {
    fn probe(&self, _p: &StreamParams) -> Result<String, String> {
        Err("capability query says no hardware for this stream".to_string())
    }
}

#[test]
fn no_hardware_plays_the_real_file_through_ffmpeg() {
    let Some((_dir, mkv)) = fixture() else { return };
    let url = mkv.to_str().unwrap().to_string();
    let params = open(&mkv).stream_params();
    assert_eq!(params.codec, "h264");
    assert_eq!(params.bit_depth, 8);
    let software: DecoderFactory = Box::new(move |_| {
        MediaVideoDecoder::open_with(&url, providers(), true)
            .map(|d| Box::new(d) as Box<dyn VideoDecoderBackend + Send>)
    });
    let mut d = FallbackDecoder::open(&params, &Never, false, None, software).unwrap();
    let info = d.decode_path();
    assert_eq!(info.path, DecodePath::Software);
    assert!(matches!(info.reason, DecodePathReason::CapabilityQuery(_)));
    let mut n = 0;
    while d.decode_next().unwrap().is_some() {
        n += 1;
    }
    assert_eq!(n, 200);
}

struct FailsAfter {
    inner: MediaVideoDecoder,
    left: u32,
}

impl VideoDecoderBackend for FailsAfter {
    fn open(_url: &str) -> Result<Self, VideoError> {
        Err(VideoError::Generic("unused".into()))
    }

    fn decode_next(&mut self) -> Result<Option<lumina_video_core::video::VideoFrame>, VideoError> {
        if self.left == 0 {
            return Err(VideoError::DecodeFailed("device removed".into()));
        }
        self.left -= 1;
        self.inner.decode_next()
    }

    fn seek(&mut self, p: Duration) -> Result<(), VideoError> {
        self.inner.seek(p)
    }

    fn metadata(&self) -> &lumina_video_core::video::VideoMetadata {
        self.inner.metadata()
    }
}

struct Yes;

impl HardwareProbe for Yes {
    fn probe(&self, _p: &StreamParams) -> Result<String, String> {
        Ok("fake-hw".to_string())
    }
}

#[test]
fn hardware_failing_mid_stream_hands_over_to_ffmpeg_with_continuous_pts() {
    let Some((_dir, mkv)) = fixture() else { return };
    let url = mkv.to_str().unwrap().to_string();
    let params = open(&mkv).stream_params();
    let hw_url = url.clone();
    let hardware: DecoderFactory = Box::new(move |_| {
        Ok(Box::new(FailsAfter {
            inner: MediaVideoDecoder::open(&hw_url, providers())?,
            left: 50,
        }))
    });
    let software: DecoderFactory = Box::new(move |_| {
        MediaVideoDecoder::open_with(&url, providers(), true)
            .map(|d| Box::new(d) as Box<dyn VideoDecoderBackend + Send>)
    });
    let mut d = FallbackDecoder::open(&params, &Yes, false, Some(hardware), software).unwrap();
    assert_eq!(
        d.decode_path().path,
        DecodePath::Hardware {
            backend: "fake-hw".into()
        }
    );
    let mut pts = Vec::new();
    while let Some(f) = d.decode_next().unwrap() {
        pts.push(f.pts);
    }
    assert_eq!(pts.len(), 200);
    assert!(pts.windows(2).all(|w| w[1] > w[0]));
    let info = d.decode_path();
    assert_eq!(info.path, DecodePath::Software);
    assert_eq!(info.switched_at, Some(Duration::from_millis(1_960)));
    assert!(matches!(
        info.reason,
        DecodePathReason::HardwareFailedDuringPlayback(ref s) if s.contains("device removed")
    ));
}

#[test]
fn dolby_vision_configuration_is_read_from_the_container() {
    if !common::ffmpeg_available() {
        eprintln!("ffmpeg missing, skipping");
        return;
    }
    let dir = common::scratch_dir("dovi-config");
    let cases = [
        (
            5u8,
            0u8,
            false,
            DolbyVisionProfile::P5,
            DolbyVisionBase::NoCompatibleBase,
        ),
        (7, 6, true, DolbyVisionProfile::P7, DolbyVisionBase::Hdr10),
        (8, 1, false, DolbyVisionProfile::P8, DolbyVisionBase::Hdr10),
        (8, 2, false, DolbyVisionProfile::P8, DolbyVisionBase::Sdr),
        (8, 4, false, DolbyVisionProfile::P8, DolbyVisionBase::Hlg),
    ];
    for (profile, compat, el, want_profile, want_base) in cases {
        let Some(path) = common::dolby_vision_mp4(&dir, profile, compat, el) else {
            common::fixture_failed("an HDR test file could not be made with ffmpeg and libx265");
            return;
        };
        let d = open(&path);
        let dv = d
            .colour()
            .and_then(|c| c.dolby_vision)
            .unwrap_or_else(|| panic!("profile {profile}.{compat} not detected"));
        assert_eq!(dv.profile, want_profile);
        assert_eq!(dv.bl_compatibility_id, compat);
        assert_eq!(dv.el_present, el);
        assert!(dv.rpu_present && dv.bl_present && !dv.inferred);
        assert_eq!(dv.base(), want_base);
    }
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn hdr10_plus_sei_in_the_stream_reaches_the_frame_metadata() {
    if !common::ffmpeg_available() {
        eprintln!("ffmpeg missing, skipping");
        return;
    }
    let dir = common::scratch_dir("hdr10plus");
    let Some(path) = common::hdr10_plus_mkv(&dir) else {
        common::fixture_failed("an HDR test file could not be made with ffmpeg and libx265");
        return;
    };
    let mut d = open(&path);
    assert!(d.colour().unwrap().dynamic.is_none());
    let mut seen = 0;
    while let Some(frame) = d.decode_next().unwrap() {
        let _ = frame;
        let dynamic = d.colour().unwrap().dynamic;
        let h = dynamic.expect("every frame carries the SEI");
        assert_eq!(h.application_version, 1);
        assert_eq!(h.targeted_peak_nits, 1000.0);
        assert!((h.average_maxrgb - 123.4).abs() < 0.01);
        assert_eq!(h.percentiles.len(), 2);
        assert_eq!(h.bezier_anchors.len(), 2);
        seen += 1;
    }
    assert_eq!(seen, 10);
    let plain = common::dolby_vision_mp4(&dir, 8, 1, false).unwrap();
    let mut d = open(&plain);
    d.decode_next().unwrap().unwrap();
    assert!(d.colour().unwrap().dynamic.is_none());
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn hdr10_plus_metadata_does_not_outlive_the_frames_that_carry_it() {
    if !common::ffmpeg_available() {
        eprintln!("ffmpeg missing, skipping");
        return;
    }
    let dir = common::scratch_dir("hdr10plus-stale");
    let Some(path) = common::hdr10_plus_mkv_tagging(&dir, 3) else {
        common::fixture_failed("an HDR10+ HEVC file from libx265");
        return;
    };
    let mut d = open(&path);
    let mut tagged = Vec::new();
    while d.decode_next().unwrap().is_some() {
        tagged.push(d.colour().unwrap().dynamic.is_some());
    }
    assert_eq!(tagged.len(), 10);
    assert_eq!(&tagged[..3], &[true, true, true]);
    assert!(tagged[3..].iter().all(|t| !t), "{tagged:?}");
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn hdr10_stream_reports_colour_info_after_the_first_frame() {
    if !common::ffmpeg_available() {
        eprintln!("ffmpeg missing, skipping");
        return;
    }
    let dir = common::scratch_dir("hdr10-colour");
    let path = dir.join("hdr10.mkv");
    let ok = std::process::Command::new("ffmpeg")
        .args(["-hide_banner", "-loglevel", "error", "-y", "-f", "lavfi", "-i"])
        .arg("testsrc=s=128x64:r=10:d=1")
        .args(["-c:v", "libx265", "-pix_fmt", "yuv420p10le", "-x265-params"])
        .arg("log-level=none:hdr10=1:master-display=G(13250,34500)B(7500,3000)R(34000,16000)WP(15635,16450)L(10000000,50):max-cll=1000,400:colorprim=bt2020:transfer=smpte2084:colormatrix=bt2020nc")
        .arg(&path)
        .status()
        .map(|s| s.success())
        .unwrap_or(false);
    if !ok {
        eprintln!("no libx265, skipping");
        return;
    }
    let mut d = open(&path);
    let before = d.colour().expect("video stream");
    assert_eq!(before.transfer, Transfer::Pq);
    assert_eq!(before.primaries, Primaries::Bt2020);
    assert_eq!(before.matrix, Matrix::Bt2020NonConstant);
    assert_eq!(before.bit_depth, 10);
    d.decode_next().unwrap().unwrap();
    let after = d.colour().expect("video stream");
    let m = after.mastering.expect("mastering display from the frame");
    assert!((m.max_nits - 1000.0).abs() < 0.01, "{}", m.max_nits);
    assert!((m.min_nits - 0.005).abs() < 1e-4);
    assert!((m.red.0 - 0.68).abs() < 1e-4);
    let c = after.content_light.expect("content light from the frame");
    assert_eq!((c.max_cll, c.max_fall), (1000, 400));
    assert!(after.dolby_vision.is_none());
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn ten_bit_hevc_is_delivered_without_scaling_to_rgba() {
    if !common::ffmpeg_available() {
        eprintln!("ffmpeg missing, skipping");
        return;
    }
    let dir = common::scratch_dir("ten-bit");
    let path = dir.join("ramp10.mkv");
    let status = std::process::Command::new("ffmpeg")
        .args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-y",
            "-f",
            "lavfi",
            "-i",
        ])
        .arg("nullsrc=s=128x64:r=10:d=1,format=yuv420p10le,geq=lum='X*7+1':cb=512:cr=512")
        .args(["-c:v", "libx265", "-pix_fmt", "yuv420p10le"])
        .args(["-x265-params", "log-level=none:lossless=1"])
        .args(["-color_primaries", "bt2020", "-color_trc", "smpte2084"])
        .args(["-colorspace", "bt2020nc"])
        .arg(&path)
        .status()
        .map(|s| s.success())
        .unwrap_or(false);
    if !status {
        eprintln!("no libx265, skipping");
        return;
    }
    let mut d = open(&path);
    let first = d.decode_next().unwrap().unwrap();
    let cpu = first.frame.as_cpu().unwrap();
    assert_eq!(cpu.format, PixelFormat::Yuv420p10);
    assert_eq!(cpu.planes.len(), 3);
    assert_eq!(cpu.planes[0].stride, 128 * 2);
    assert_eq!(cpu.planes[0].data.len(), 128 * 64 * 2);
    let luma: Vec<u16> = cpu.planes[0]
        .data
        .chunks(2)
        .map(|c| u16::from_le_bytes([c[0], c[1]]))
        .collect();
    assert!(luma.iter().all(|v| *v <= 1023));
    assert!(
        luma.iter().any(|v| *v > 255),
        "samples were reduced to 8 bit"
    );
    let distinct: std::collections::BTreeSet<u16> = luma.iter().copied().collect();
    assert!(
        distinct.iter().any(|v| v % 4 != 0),
        "codes are multiples of 4, so the low bits were dropped"
    );
    std::fs::remove_dir_all(&dir).ok();
}

fn pause_ramp_mka(dir: &std::path::Path, seconds: u32, rate: u32) -> std::path::PathBuf {
    let out = dir.join("pause-ramp.mka");
    let source = format!("sine=frequency=440:sample_rate={rate}:duration={seconds}");
    let status = std::process::Command::new("ffmpeg")
        .args(["-hide_banner", "-loglevel", "error", "-y"])
        .args(["-f", "lavfi", "-i", &source])
        .args([
            "-ar",
            rate.to_string().as_str(),
            "-ac",
            "2",
            "-channel_layout",
            "stereo",
            "-c:a",
            "pcm_s16le",
        ])
        .arg(&out)
        .status()
        .expect("ffmpeg to make the pause fixture");
    assert!(status.success(), "ffmpeg failed to make the pause fixture");
    let probe = std::process::Command::new("ffprobe")
        .args([
            "-v",
            "error",
            "-select_streams",
            "a:0",
            "-show_entries",
            "stream=sample_rate,channels",
            "-of",
            "csv=p=0",
        ])
        .arg(&out)
        .output()
        .expect("ffprobe the pause fixture");
    let info = String::from_utf8_lossy(&probe.stdout).trim().to_string();
    assert!(
        info.starts_with(&format!("{rate},2")),
        "the fixture is {info}, expected {rate},2"
    );
    out
}

#[test]
fn the_slow_link_keeps_its_rate_when_the_timer_oversleeps() {
    let began = std::time::Instant::now();
    let mut out = Vec::new();
    common::send_paced(&mut out, &[0u8; 30_000], 60_000, |d| {
        std::thread::sleep(d + Duration::from_millis(100));
    });
    let took = began.elapsed();
    assert_eq!(out.len(), 30_000);
    assert!(
        took < Duration::from_millis(1000),
        "0.5 s of data at the link's rate took {took:?}"
    );
}

#[test]
fn the_idle_server_closes_a_stalled_connection_on_demand() {
    use std::io::Write;
    use std::sync::atomic::Ordering;
    let dir = common::scratch_dir("stalled-close");
    std::fs::write(dir.join("big.bin"), vec![0u8; 64 << 20]).expect("write the body");
    let (server, _stop) = common::serve_idle(dir.clone(), Duration::from_secs(60), None);
    let mut stream =
        std::net::TcpStream::connect(("127.0.0.1", server.port)).expect("connect to the server");
    stream
        .write_all(b"GET /big.bin HTTP/1.1\r\nHost: x\r\n\r\n")
        .expect("ask for the body");
    std::thread::sleep(Duration::from_millis(500));
    server.close_stalled();
    let closes = server.stats.idle_closes.load(Ordering::Relaxed);
    server.stop();
    std::fs::remove_dir_all(&dir).ok();
    assert_eq!(closes, 1, "the stalled connection stayed open");
}

#[test]
fn the_idle_server_waits_for_a_request_that_arrives_late() {
    use std::io::{Read, Write};
    let dir = common::scratch_dir("late-request");
    std::fs::write(dir.join("late.bin"), b"late").expect("write the body");
    let (server, _stop) = common::serve_idle(dir.clone(), Duration::from_secs(1), None);
    let mut stream =
        std::net::TcpStream::connect(("127.0.0.1", server.port)).expect("connect to the server");
    std::thread::sleep(Duration::from_millis(200));
    let mut reply = String::new();
    let asked = stream
        .write_all(b"GET /late.bin HTTP/1.1\r\nHost: x\r\n\r\n")
        .and_then(|()| stream.read_to_string(&mut reply));
    server.stop();
    std::fs::remove_dir_all(&dir).ok();
    assert!(
        reply.starts_with("HTTP/1.1 200") && reply.ends_with("late"),
        "the server answered a late request with {reply:?} ({asked:?})"
    );
}

#[test]
fn audio_across_a_long_pause_survives_the_servers_idle_close() {
    use std::sync::atomic::Ordering;
    if !common::ffmpeg_available() {
        eprintln!("ffmpeg missing, skipping");
        return;
    }
    let dir = common::scratch_dir("pause-idle");
    let source = pause_ramp_mka(&dir, 600, 48_000);
    let pause = Duration::from_secs_f64(4.0);
    let (server, stop) = common::serve_idle(dir.clone(), pause / 2, None);
    let url = server.url("pause-ramp.mka");
    let cleanup = || {
        server.stop();
        stop.store(true, Ordering::Relaxed);
        std::fs::remove_dir_all(&dir).ok();
    };

    let setup_started = std::time::Instant::now();
    let mut decoder = AudioDecoder::new(&url, 48_000).expect("audio open");
    let setup = setup_started.elapsed();
    let rate = decoder.metadata().sample_rate.max(1);
    let packet_span = Duration::from_nanos(1_000_000_000 / u64::from(rate)) * 1024;
    let fill_bound = setup + pause * 4;

    let mut last_pts = Duration::ZERO;
    let fill_deadline = std::time::Instant::now() + fill_bound;
    while last_pts < pause {
        if fill_deadline.elapsed() > fill_bound {
            cleanup();
            panic!("the fixture never reached {pause:?} of audio before the pause");
        }
        match decoder.decode_next() {
            Ok(Some(s)) => {
                if s.pts < last_pts {
                    cleanup();
                    panic!("the pts went backwards: {:?} after {last_pts:?}", s.pts);
                }
                last_pts = s.pts;
            }
            Ok(None) => {
                cleanup();
                panic!("the fixture ended before {pause:?} of audio");
            }
            Err(e) => {
                let local =
                    AudioDecoder::new(source.to_str().unwrap(), 48_000).and_then(|mut d| {
                        d.decode_next()
                            .map(|s| s.map(|s| (s.pts, s.channels, s.sample_rate, s.data.len())))
                    });
                cleanup();
                panic!("the first read failed: {e} at pts {last_pts:?}; the local file reads: {local:?}");
            }
        }
    }

    std::thread::sleep(pause + packet_span);
    server.close_stalled();

    let mut played_after_resume = 0u64;
    let resume_started = std::time::Instant::now();
    let mut last_sample = resume_started;
    let mut worst_gap = Duration::ZERO;
    let mut last_pts_after = last_pts;
    let sent_before_resume = server.stats.bytes_sent.load(Ordering::Relaxed);
    let bytes_per_second = 2 * 2 * u64::from(rate);
    let resume_target = Duration::from_secs(sent_before_resume as u64 / bytes_per_second) + pause;
    while last_pts_after < resume_target {
        match decoder.decode_next() {
            Ok(Some(s)) => {
                if s.pts < last_pts_after {
                    cleanup();
                    panic!(
                        "the pts went backwards after resume: {:?} after {last_pts_after:?}",
                        s.pts
                    );
                }
                last_pts_after = s.pts;
                played_after_resume += 1;
                worst_gap = worst_gap.max(last_sample.elapsed());
                last_sample = std::time::Instant::now();
            }
            Ok(None) => break,
            Err(e) => {
                cleanup();
                panic!(
                    "the resume read after a {pause:?} pause failed with {e}: the closed idle connection was not recovered"
                );
            }
        }
    }
    let rebuffer_bound = setup + packet_span * 8;
    assert!(
        worst_gap < rebuffer_bound,
        "gap after resume {worst_gap:?} exceeds one rebuffer {rebuffer_bound:?}"
    );
    let closes = server.stats.idle_closes.load(Ordering::Relaxed);
    let connections = server.stats.connections.load(Ordering::Relaxed);
    let write_errors = server.stats.write_errors.lock().map(|e| e.clone());
    cleanup();
    assert!(
        closes >= 1,
        "the server never closed an idle connection (connections {connections}, bytes sent {}, write errors {write_errors:?})",
        server.stats.bytes_sent.load(Ordering::Relaxed)
    );
    assert!(
        connections >= 2,
        "the resume read never reopened the connection (connections {connections}, idle closes {closes})"
    );
    assert!(played_after_resume > 0, "no audio came after the resume");
}

#[test]
fn a_ranged_source_dropped_mid_stream_reopens_through_the_same_windowed_open_and_keeps_a_monotonic_pts(
) {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    if !common::ffmpeg_available() {
        eprintln!("ffmpeg missing, skipping");
        return;
    }
    let dir = common::scratch_dir("ranged-drop");
    let mka = pause_ramp_mka(&dir, 600, 48_000);
    let stop = Arc::new(AtomicBool::new(false));
    let starts = Arc::new(std::sync::Mutex::new(Vec::new()));
    let sent = Arc::new(AtomicUsize::new(0));
    let drop_after = 1_000_000;
    let port = common::serve_ranged_dropping(
        mka,
        stop.clone(),
        starts.clone(),
        sent.clone(),
        Some(drop_after),
    );
    let url = format!("http://127.0.0.1:{port}/pause-ramp.mka");
    let mut decoder = AudioDecoder::new(&url, 48_000).expect("audio open");
    let target = Duration::from_secs(10);
    let mut last_pts = Duration::ZERO;
    while last_pts < target {
        match decoder.decode_next() {
            Ok(Some(s)) => {
                assert!(
                    s.pts >= last_pts,
                    "pts went backwards {:?} after {last_pts:?}",
                    s.pts
                );
                last_pts = s.pts;
            }
            Ok(None) => break,
            Err(e) => panic!("the read failed at {last_pts:?} instead of reopening: {e}"),
        }
    }
    stop.store(true, Ordering::Relaxed);
    let requested = starts.lock().unwrap().clone();
    std::fs::remove_dir_all(&dir).ok();
    assert!(last_pts >= target, "stopped at {last_pts:?}");
    assert!(
        requested.len() >= 2,
        "the drop did not cause a reopen through the ranged open: {requested:?}"
    );
}

#[test]
fn audio_survives_a_connection_dropped_mid_stream_with_no_idle_time() {
    use std::sync::atomic::Ordering;
    if !common::ffmpeg_available() {
        eprintln!("ffmpeg missing, skipping");
        return;
    }
    let dir = common::scratch_dir("drop-midstream");
    pause_ramp_mka(&dir, 600, 48_000);
    let drop_after = 1_000_000;
    let (server, stop) = common::serve_idle_dropping(
        dir.clone(),
        Duration::from_secs(600),
        None,
        Some(drop_after),
    );
    let url = server.url("pause-ramp.mka");
    let cleanup = || {
        server.stop();
        stop.store(true, Ordering::Relaxed);
        std::fs::remove_dir_all(&dir).ok();
    };
    let mut decoder = AudioDecoder::new(&url, 48_000).expect("audio open");
    let target = Duration::from_secs(10);
    let mut last_pts = Duration::ZERO;
    while last_pts < target {
        match decoder.decode_next() {
            Ok(Some(s)) => {
                if s.pts < last_pts {
                    cleanup();
                    panic!("the pts went backwards: {:?} after {last_pts:?}", s.pts);
                }
                last_pts = s.pts;
            }
            Ok(None) => break,
            Err(e) => {
                cleanup();
                panic!("the read failed at {last_pts:?} instead of reopening: {e}");
            }
        }
    }
    let connections = server.stats.connections.load(Ordering::Relaxed);
    cleanup();
    assert!(last_pts >= target, "stopped at {last_pts:?}");
    assert!(
        connections >= 2,
        "no reopen happened (connections {connections})"
    );
}

#[test]
fn a_forbidden_resume_read_is_reported_as_expired_not_as_a_read_failure() {
    use std::sync::atomic::Ordering;
    if !common::ffmpeg_available() {
        eprintln!("ffmpeg missing, skipping");
        return;
    }
    let dir = common::scratch_dir("pause-expired");
    pause_ramp_mka(&dir, 600, 48_000);
    let expires_after = Duration::from_secs_f64(1.0);
    let (server, stop) = common::serve_idle(dir.clone(), expires_after / 2, Some(expires_after));
    let url = server.url("pause-ramp.mka");
    let cleanup = || {
        server.stop();
        stop.store(true, Ordering::Relaxed);
        std::fs::remove_dir_all(&dir).ok();
    };

    let setup_started = std::time::Instant::now();
    let mut decoder = AudioDecoder::new(&url, 48_000).expect("audio open");
    let setup = setup_started.elapsed();
    let fill_target = Duration::from_millis(200);
    let packet_span =
        Duration::from_nanos(1_000_000_000 / u64::from(decoder.metadata().sample_rate.max(1)))
            * 1024;
    let packets_needed = (fill_target.as_nanos() / packet_span.as_nanos().max(1) + 1) as u32;
    let fill_bound = setup + packet_span * packets_needed * 2;
    let mut last_pts = Duration::ZERO;
    let fill_deadline = std::time::Instant::now() + fill_bound;
    while last_pts < fill_target {
        if fill_deadline.elapsed() > fill_bound {
            cleanup();
            panic!("the fixture never reached 200 ms of audio");
        }
        match decoder.decode_next() {
            Ok(Some(s)) => last_pts = s.pts,
            Ok(None) => {
                cleanup();
                panic!("the fixture ended before 200 ms of audio");
            }
            Err(e) => {
                cleanup();
                panic!("the first read failed: {e}");
            }
        }
    }
    std::thread::sleep(expires_after * 2);
    let result = loop {
        match decoder.decode_next() {
            Ok(Some(_)) => continue,
            other => break other,
        }
    };
    cleanup();
    match result {
        Err(e) => assert!(
            e.is_expired(),
            "the 403 after the pause was reported as {e:?}, it must be AudioError::Expired so the app can re-resolve the url"
        ),
        Ok(sample) => panic!("the 403 after the pause was ignored, decode_next returned {sample:?}"),
    }
}
