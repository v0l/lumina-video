#![cfg(all(
    any(target_os = "linux", target_os = "macos"),
    feature = "ffmpeg",
    feature = "device-audio"
))]

mod common;

use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use lumina_video_core::player::CorePlayer;

const WINDOW: usize = 4;
const SEGMENTS: usize = 10;

fn open(url: &str) -> CorePlayer {
    lumina_video_core::audio_output::set_null_output(true);
    let mut player = CorePlayer::new(url);
    player.init_decoder();
    let deadline = Instant::now() + Duration::from_secs(60);
    while !player.check_init_complete() {
        assert!(Instant::now() < deadline, "init did not finish");
        std::thread::sleep(Duration::from_millis(1));
    }
    player
}

fn build_segments(dir: &Path) -> bool {
    Command::new("ffmpeg")
        .args(["-hide_banner", "-loglevel", "error", "-y"])
        .args(["-f", "lavfi", "-i", "testsrc=s=320x180:r=25:d=10"])
        .args(["-f", "lavfi", "-i", "sine=f=440:r=48000:d=10"])
        .args(["-c:v", "mpeg2video", "-g", "25", "-c:a", "aac"])
        .args(["-f", "segment", "-segment_time", "1"])
        .arg(dir.join("s%d.ts"))
        .status()
        .is_ok_and(|s| s.success())
}

fn advancing_playlist(hits: usize) -> String {
    let first = hits.min(SEGMENTS - WINDOW);
    let mut body = format!(
        "#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:1\n#EXT-X-MEDIA-SEQUENCE:{first}\n"
    );
    for n in first..first + WINDOW {
        body.push_str(&format!("#EXTINF:1.0,\ns{n}.ts\n"));
    }
    body
}

fn serve_live(dir: PathBuf) -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let port = listener.local_addr().expect("addr").port();
    let hits = AtomicUsize::new(0);
    std::thread::spawn(move || {
        for mut stream in listener.incoming().flatten() {
            let mut request = [0u8; 2048];
            let read = stream.read(&mut request).unwrap_or(0);
            let request = String::from_utf8_lossy(&request[..read]);
            let path = request.split_whitespace().nth(1).unwrap_or("/");
            let body = if path.starts_with("/live.m3u8") {
                advancing_playlist(hits.fetch_add(1, Ordering::SeqCst)).into_bytes()
            } else {
                std::fs::read(dir.join(path.trim_start_matches('/'))).unwrap_or_default()
            };
            let _ = write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            let _ = stream.write_all(&body);
        }
    });
    port
}

#[test]
fn live_sound_joins_the_playlist_where_the_picture_did() {
    if !common::ffmpeg_available() {
        common::fixture_failed("ffmpeg is not installed");
        return;
    }
    let dir = common::scratch_dir("start-together-live");
    if !build_segments(&dir) {
        common::fixture_failed("ffmpeg could not build the segments");
        return;
    }
    let port = serve_live(dir);

    let mut player = open(&format!("http://127.0.0.1:{port}/live.m3u8"));
    player.play();
    let deadline = Instant::now() + Duration::from_secs(20);
    while player.audio_handle().consumed_reading().is_none() {
        assert!(Instant::now() < deadline, "no sound was played");
        player.poll_frame();
        std::thread::sleep(Duration::from_millis(5));
    }

    let lead = player.audio_handle().audio_lead();
    assert!(
        lead < Duration::from_millis(500),
        "the picture plays {lead:?} of silence before the sound starts"
    );
}

#[test]
fn sound_is_already_buffered_when_the_player_reports_it_is_ready() {
    if !common::ffmpeg_available() {
        common::fixture_failed("ffmpeg is not installed");
        return;
    }
    let dir = common::scratch_dir("start-together");
    let clip = common::rich_mp4(&dir);
    let player = open(&format!("file://{}", clip.display()));

    assert!(
        player.audio_handle().audio_base_pts().is_some(),
        "the picture can start before any sound was decoded: {:?}",
        player.state()
    );
}
