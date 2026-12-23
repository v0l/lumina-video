#![cfg(all(
    feature = "ffmpeg",
    any(target_os = "linux", target_os = "macos", target_os = "windows")
))]

mod common;

use std::path::Path;
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use lumina_video_core::media_backend::{default_providers, AudioOutput};
use lumina_video_core::media_decoder::{MediaAudioDecoder, MediaVideoDecoder};
use lumina_video_core::video::VideoDecoderBackend;

const SEGMENT_SECS: f64 = 5.2;

#[derive(Clone, Copy, Debug)]
struct Shape {
    seconds: f64,
    segments: usize,
    video: bool,
    audio: bool,
}

const SHAPES: [Shape; 5] = [
    Shape {
        seconds: 36.4,
        segments: 7,
        video: true,
        audio: true,
    },
    Shape {
        seconds: 10.4,
        segments: 2,
        video: true,
        audio: true,
    },
    Shape {
        seconds: 72.8,
        segments: 14,
        video: true,
        audio: true,
    },
    Shape {
        seconds: 36.4,
        segments: 7,
        video: false,
        audio: true,
    },
    Shape {
        seconds: 36.4,
        segments: 7,
        video: true,
        audio: false,
    },
];

fn encode_rendition(dir: &Path, name: &str, seconds: f64, video: bool) -> bool {
    std::fs::create_dir_all(dir.join(name)).unwrap();
    let mut command = Command::new("ffmpeg");
    command.args(["-hide_banner", "-loglevel", "error", "-y"]);
    if video {
        command
            .args(["-f", "lavfi", "-i"])
            .arg(format!("testsrc=s=320x180:r=25:d={seconds}"))
            .args(["-c:v", "libx264", "-pix_fmt", "yuv420p", "-g", "130"])
            .args(["-keyint_min", "130", "-sc_threshold", "0", "-an"]);
    } else {
        command
            .args(["-f", "lavfi", "-i"])
            .arg(format!(
                "sine=frequency=440:sample_rate=48000:duration={seconds}"
            ))
            .args(["-c:a", "aac", "-vn"]);
    }
    command
        .args(["-f", "hls", "-hls_time", &SEGMENT_SECS.to_string()])
        .args(["-hls_playlist_type", "vod", "-hls_segment_type", "fmp4"])
        .args(["-hls_fmp4_init_filename", "init.mp4"])
        .arg("-hls_segment_filename")
        .arg(dir.join(name).join("%d.m4s"))
        .arg(dir.join(name).join("live.m3u8"))
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

fn build(dir: &Path, shape: Shape) -> bool {
    if shape.video && !encode_rendition(dir, "v", shape.seconds, true) {
        return false;
    }
    if shape.audio && !encode_rendition(dir, "a", shape.seconds, false) {
        return false;
    }
    let mut master = String::from("#EXTM3U\n#EXT-X-VERSION:6\n");
    match (shape.video, shape.audio) {
        (true, true) => {
            master.push_str("#EXT-X-MEDIA:TYPE=AUDIO,URI=\"a/live.m3u8\",GROUP-ID=\"aud\",NAME=\"audio\",DEFAULT=YES,AUTOSELECT=YES,CHANNELS=\"2\"\n");
            master.push_str("#EXT-X-STREAM-INF:BANDWIDTH=2000000,CODECS=\"avc1.640028,mp4a.40.2\",RESOLUTION=320x180,AUDIO=\"aud\"\nv/live.m3u8\n");
        }
        (true, false) => {
            master.push_str("#EXT-X-STREAM-INF:BANDWIDTH=2000000,CODECS=\"avc1.640028\",RESOLUTION=320x180\nv/live.m3u8\n");
        }
        (false, true) => {
            master
                .push_str("#EXT-X-STREAM-INF:BANDWIDTH=128000,CODECS=\"mp4a.40.2\"\na/live.m3u8\n");
        }
        (false, false) => return false,
    }
    std::fs::write(dir.join("master.m3u8"), master).unwrap();
    true
}

fn serve_shape(shape: Shape) -> Option<(String, Arc<AtomicBool>)> {
    if !common::ffmpeg_available() {
        common::fixture_failed("ffmpeg cannot build the split master");
        return None;
    }
    let dir = common::scratch_dir("split-end");
    assert!(build(&dir, shape), "building {shape:?}");
    let stop = Arc::new(AtomicBool::new(false));
    let port = common::serve(dir, Arc::clone(&stop));
    Some((format!("http://127.0.0.1:{port}/master.m3u8"), stop))
}

fn decode_video_to_end(url: &str) -> Duration {
    let mut decoder =
        MediaVideoDecoder::open(url, Arc::new(default_providers().unwrap())).expect("open");
    let deadline = Instant::now() + Duration::from_secs(60);
    let mut last = Duration::ZERO;
    while Instant::now() < deadline && !decoder.is_eof() {
        match decoder.decode_next() {
            Ok(Some(f)) => last = last.max(f.pts),
            Ok(None) => {}
            Err(e) => panic!("decode error at {last:?}: {e}"),
        }
    }
    assert!(decoder.is_eof(), "no end of stream by {last:?}");
    last
}

fn decode_audio_to_end(url: &str) -> Duration {
    let mut decoder = MediaAudioDecoder::open(
        url,
        Arc::new(default_providers().unwrap()),
        AudioOutput {
            sample_rate: 48_000,
            channels: 2,
        },
        true,
    )
    .expect("audio decoder");
    let deadline = Instant::now() + Duration::from_secs(60);
    let mut frames = 0u64;
    while Instant::now() < deadline && !decoder.is_eof() {
        match decoder.decode_next() {
            Ok(Some(s)) => frames += (s.data.len() / 2) as u64,
            Ok(None) => {}
            Err(e) => panic!("audio decode error after {frames} frames: {e}"),
        }
    }
    assert!(decoder.is_eof(), "no end of stream after {frames} frames");
    Duration::from_secs_f64(frames as f64 / 48_000.0)
}

fn assert_reaches(shape: Shape, what: &str, reached: Duration) {
    let want = Duration::from_secs_f64(shape.seconds - 0.5);
    assert!(
        reached >= want,
        "{what} ended at {reached:?} of {:.1}s for {shape:?}",
        shape.seconds
    );
}

fn repeats() -> usize {
    std::env::var("LUMINA_HLS_END_RUNS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(3)
}

#[test]
fn split_master_video_decodes_to_the_playlist_duration() {
    for shape in SHAPES.iter().filter(|s| s.video) {
        let Some((url, stop)) = serve_shape(*shape) else {
            return;
        };
        for _ in 0..repeats() {
            assert_reaches(*shape, "video", decode_video_to_end(&url));
        }
        stop.store(true, Ordering::Release);
    }
}

#[test]
fn split_master_audio_decodes_to_the_playlist_duration() {
    for shape in SHAPES.iter().filter(|s| s.audio) {
        let Some((url, stop)) = serve_shape(*shape) else {
            return;
        };
        for _ in 0..repeats() {
            assert_reaches(*shape, "audio", decode_audio_to_end(&url));
        }
        stop.store(true, Ordering::Release);
    }
}

#[test]
fn the_segment_count_of_every_shape_matches_its_playlist() {
    for shape in SHAPES {
        let Some((url, stop)) = serve_shape(shape) else {
            return;
        };
        let name = if shape.video { "v" } else { "a" };
        let playlist = url.replace("master.m3u8", &format!("{name}/live.m3u8"));
        let body = reqwest_free_get(&playlist);
        let count = body.matches("#EXTINF").count();
        assert!(
            (shape.segments..=shape.segments + 1).contains(&count),
            "{count} segments for {shape:?}"
        );
        assert!(body.contains("#EXT-X-ENDLIST"));
        stop.store(true, Ordering::Release);
    }
}

#[cfg(any(not(target_os = "linux"), feature = "device-audio"))]
fn player_end_position(url: &str) -> (Duration, Duration) {
    use lumina_video_core::player::CorePlayer;
    lumina_video_core::audio_output::set_null_output(true);
    let _ = tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
        .try_init();
    let mut player = CorePlayer::new(url);
    player.init_decoder();
    let deadline = Instant::now() + Duration::from_secs(40);
    while !player.check_init_complete() {
        assert!(Instant::now() < deadline, "init timed out");
        std::thread::sleep(Duration::from_millis(25));
    }
    player.play();
    let handle = player.audio_handle().clone();
    let until = Instant::now() + Duration::from_secs(60);
    while Instant::now() < until && !handle.status().ended {
        player.poll_frame();
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(handle.status().ended, "never ended");
    let ended_at = player.position();
    eprintln!("status {:?}", handle.status());
    let played = handle.samples_played_duration();
    (ended_at, played)
}

#[cfg(any(not(target_os = "linux"), feature = "device-audio"))]
#[test]
fn recorded_youtube_split_master_player_end_flag_waits_for_the_playlist_end() {
    let (url, stop) = recorded_url().unwrap();
    let mut early = Vec::new();
    for _ in 0..repeats() {
        let (position, played) = player_end_position(&url);
        eprintln!("player run: end flag at position {position:?}, samples played {played:?}");
        if position < Duration::from_secs(36) {
            early.push((position, played));
        }
    }
    stop.store(true, Ordering::Release);
    assert!(
        early.is_empty(),
        "end flag early in {} runs: {early:?}",
        early.len()
    );
}

fn recorded_url() -> Option<(String, Arc<AtomicBool>)> {
    let dir =
        std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/yt_split_ts");
    let stop = Arc::new(AtomicBool::new(false));
    let port = common::serve(dir, Arc::clone(&stop));
    Some((format!("http://127.0.0.1:{port}/master.m3u8"), stop))
}

#[test]
fn recorded_youtube_split_master_plays_to_36_5_seconds() {
    let (url, stop) = recorded_url().unwrap();
    let shape = Shape {
        seconds: 36.5,
        segments: 7,
        video: true,
        audio: true,
    };
    let mut early = Vec::new();
    for _ in 0..repeats() {
        let video = decode_video_to_end(&url);
        let audio = decode_audio_to_end(&url);
        eprintln!("recorded run: video ended at {video:?}, audio at {audio:?}");
        if video < Duration::from_secs_f64(shape.seconds - 0.5)
            || audio < Duration::from_secs_f64(shape.seconds - 0.5)
        {
            early.push((video, audio));
        }
    }
    stop.store(true, Ordering::Release);
    assert!(
        early.is_empty(),
        "ended early in {} runs: {early:?}",
        early.len()
    );
}

fn reqwest_free_get(url: &str) -> String {
    use std::io::{Read, Write};
    let rest = url.trim_start_matches("http://");
    let (host, path) = rest.split_once('/').unwrap();
    let mut stream = std::net::TcpStream::connect(host).unwrap();
    write!(
        stream,
        "GET /{path} HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n\r\n"
    )
    .unwrap();
    let mut out = String::new();
    stream.read_to_string(&mut out).unwrap();
    out
}
