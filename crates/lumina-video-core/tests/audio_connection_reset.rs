#![cfg(all(feature = "ffmpeg", feature = "device-audio", target_os = "linux"))]

mod common;

use std::io::{Read, Write};
use std::net::TcpListener;
use std::os::fd::AsRawFd;
use std::process::Command;
use std::sync::{Mutex, Once, OnceLock};
use std::time::{Duration, Instant};

use lumina_video_core::frame_queue::{AudioThread, VideoTimeline};

const SECONDS: u32 = 10;

struct ErrorLines(std::sync::Arc<Mutex<Vec<String>>>);

impl tracing::Subscriber for ErrorLines {
    fn enabled(&self, _: &tracing::Metadata<'_>) -> bool {
        true
    }

    fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        tracing::span::Id::from_u64(0)
    }

    fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}

    fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}

    fn event(&self, event: &tracing::Event<'_>) {
        if *event.metadata().level() <= tracing::Level::ERROR {
            let mut visitor = Text(Vec::new());
            event.record(&mut visitor);
            self.0
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(visitor.0.join(" "));
        }
    }

    fn enter(&self, _: &tracing::span::Id) {}

    fn exit(&self, _: &tracing::span::Id) {}
}

struct Text(Vec<String>);

impl tracing::field::Visit for Text {
    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        if field.name() == "message" {
            self.0.push(format!("{value:?}"));
        }
    }
}

fn error_lines() -> std::sync::Arc<Mutex<Vec<String>>> {
    static INIT: Once = Once::new();
    static LINES: OnceLock<std::sync::Arc<Mutex<Vec<String>>>> = OnceLock::new();
    if let Some(existing) = LINES.get() {
        return std::sync::Arc::clone(existing);
    }
    let lines = std::sync::Arc::new(Mutex::new(Vec::new()));
    INIT.call_once(|| {
        let shared = std::sync::Arc::clone(&lines);
        tracing::subscriber::set_global_default(ErrorLines(shared)).ok();
    });
    let _ = LINES.set(std::sync::Arc::clone(&lines));
    lines
}

fn serial() -> std::sync::MutexGuard<'static, ()> {
    static LOCK: Mutex<()> = Mutex::new(());
    LOCK.lock().unwrap_or_else(|e| e.into_inner())
}

fn opus_webm(dir: &std::path::Path) -> std::path::PathBuf {
    let out = dir.join("audio.webm");
    let ok = Command::new("ffmpeg")
        .args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-y",
            "-f",
            "lavfi",
            "-i",
        ])
        .arg(format!(
            "sine=frequency=440:sample_rate=48000:duration={SECONDS}"
        ))
        .args(["-c:a", "libopus", "-b:a", "64k"])
        .arg(&out)
        .status()
        .ok()
        .filter(|s| s.success());
    assert!(ok.is_some(), "the opus fixture could not be made");
    out
}

fn packet_period(path: &std::path::Path) -> Option<Duration> {
    let output = Command::new("ffprobe")
        .args(["-v", "error", "-select_streams", "a:0"])
        .args(["-show_entries", "packet=duration_time", "-of", "csv=p=0"])
        .arg(path)
        .output()
        .ok()?;
    let durations: Vec<f64> = String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter_map(|l| l.trim().parse::<f64>().ok())
        .filter(|d| *d > 0.0)
        .collect();
    let mut durations = durations;
    durations.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let middle = durations.len() / 2;
    durations.get(middle).map(|d| Duration::from_secs_f64(*d))
}

fn reset_socket(socket: &std::net::TcpStream) {
    let linger = libc::linger {
        l_onoff: 1,
        l_linger: 0,
    };
    let fd = socket.as_raw_fd();
    // SAFETY: fd is the socket of this live owned TcpStream, still open, and linger is a valid SO_LINGER value.
    unsafe {
        libc::setsockopt(
            fd,
            libc::SOL_SOCKET,
            libc::SO_LINGER,
            &linger as *const _ as *const libc::c_void,
            std::mem::size_of::<libc::linger>() as libc::socklen_t,
        );
    }
}

fn read_request(socket: &mut std::net::TcpStream) -> String {
    let mut buf = vec![0u8; 4096];
    let n = socket.read(&mut buf).unwrap_or(0);
    String::from_utf8_lossy(&buf[..n]).to_lowercase()
}

fn serve_reset_half(body: Vec<u8>) -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut socket) = stream else { continue };
            let body = body.clone();
            std::thread::spawn(move || {
                let request = read_request(&mut socket);
                let start = request
                    .lines()
                    .find_map(|l| l.strip_prefix("range: bytes="))
                    .and_then(|r| r.split('-').next())
                    .and_then(|s| s.trim().parse::<usize>().ok())
                    .unwrap_or(0)
                    .min(body.len());
                let head = if start > 0 {
                    format!(
                        "HTTP/1.1 206 Partial Content\r\nContent-Type: audio/webm\r\nContent-Range: bytes {start}-/{total}\r\nConnection: close\r\n\r\n",
                        total = body.len()
                    )
                } else {
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: audio/webm\r\nContent-Length: {total}\r\nConnection: close\r\n\r\n",
                        total = body.len()
                    )
                };
                let _ = socket.write_all(head.as_bytes());
                let part = body.get(start..).unwrap_or(&[]);
                let _ = socket.write_all(&part[..part.len() / 2]);
                let _ = socket.flush();
                reset_socket(&socket);
            });
        }
    });
    port
}

fn serve_live_chunked(body: Vec<u8>) -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut socket) = stream else { continue };
            let body = body.clone();
            std::thread::spawn(move || {
                let _ = read_request(&mut socket);
                let _ = socket.write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Type: audio/webm\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n",
                );
                let mut sent = 0;
                while sent < body.len() {
                    let part = &body[sent..(sent + 4096).min(body.len())];
                    let head = format!("{:x}\r\n", part.len());
                    if socket.write_all(head.as_bytes()).is_err()
                        || socket.write_all(part).is_err()
                        || socket.write_all(b"\r\n").is_err()
                    {
                        break;
                    }
                    sent += part.len();
                    std::thread::sleep(Duration::from_millis(2));
                }
                let tail = vec![0u8; 4096];
                let head = format!("{:x}\r\n", tail.len());
                let _ = socket.write_all(head.as_bytes());
                let _ = socket.write_all(&tail);
                let _ = socket.write_all(b"\r\n");
                std::thread::sleep(Duration::from_millis(200));
                reset_socket(&socket);
            });
        }
    });
    port
}

fn start_thread(url: &str, video_start_time: Option<Duration>) -> (AudioThread, Instant) {
    error_lines()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clear();
    let started = Instant::now();
    let thread = AudioThread::on_timeline(
        url,
        VideoTimeline {
            start_time: video_start_time,
            origin: None,
        },
        None,
        Default::default(),
        None,
        lumina_video_core::audio_buffer::AudioBufferPolicy::from_environment(),
    )
    .expect("the audio thread did not start");
    let handle = thread.handle();
    handle.enable_playback_epoch();
    thread.play();
    (thread, started)
}

fn wait_for_error(
    handle: &lumina_video_core::audio::AudioHandle,
    bound: Duration,
    started: Instant,
) -> String {
    let deadline = started + bound;
    loop {
        if let Some(error) = handle.status().error {
            return error;
        }
        if Instant::now() >= deadline {
            let logged = error_lines()
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone();
            panic!(
                "the connection reset was not reported within {bound:?} of starting, and the log holds {} error lines: {:?}",
                logged.len(),
                logged.iter().take(3).collect::<Vec<_>>()
            );
        }
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn assert_reported_once(thread: &AudioThread, error: &str, period: Duration) {
    assert!(
        error.contains("reset") || error.contains("104") || error.contains("Input/output error"),
        "the reported error does not name the connection reset: {error}"
    );
    let lines = error_lines()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .filter(|line| {
            line.contains("reset") || line.contains("104") || line.contains("Input/output error")
        })
        .count();
    assert_eq!(
        lines, 1,
        "the connection reset was logged {lines} times, once per loop iteration"
    );
    let bound = period * 100;
    let deadline = Instant::now() + bound;
    while Instant::now() < deadline && !thread.exited() {
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(
        thread.exited(),
        "the audio decode loop is still running {bound:?} after the error was reported"
    );
}

#[test]
fn a_connection_reset_mid_track_is_reported_once_and_stops_the_audio_thread() {
    let _serial = serial();
    if !common::ffmpeg_available() {
        return;
    }
    let dir = common::scratch_dir("audio-reset");
    let path = opus_webm(&dir);
    let Some(period) = packet_period(&path) else {
        common::fixture_failed("ffprobe cannot read the opus fixture");
        return;
    };
    let body = std::fs::read(&path).unwrap();
    let half = Duration::from_secs(SECONDS as u64 / 2);
    let bound = half + period * 100;
    lumina_video_core::audio_output::set_null_output(true);
    std::env::set_var("LUMINA_VIDEO_BACKEND", "ffmpeg");
    let port = serve_reset_half(body);
    let url = format!("http://127.0.0.1:{port}/audio.webm");

    let (thread, started) = start_thread(&url, None);
    let error = wait_for_error(&thread.handle(), bound, started);
    assert_reported_once(&thread, &error, period);
    drop(thread);
    std::fs::remove_dir_all(dir).ok();
}

#[test]
fn a_live_stream_reset_is_reported_once_and_stops_the_audio_thread() {
    let _serial = serial();
    if !common::ffmpeg_available() {
        return;
    }
    let dir = common::scratch_dir("audio-reset-live");
    let path = opus_webm(&dir);
    let Some(period) = packet_period(&path) else {
        common::fixture_failed("ffprobe cannot read the opus fixture");
        return;
    };
    let body = std::fs::read(&path).unwrap();
    let bound = Duration::from_secs(SECONDS as u64) + period * 100;
    lumina_video_core::audio_output::set_null_output(true);
    std::env::set_var("LUMINA_VIDEO_BACKEND", "ffmpeg");
    let port = serve_live_chunked(body);
    let url = format!("http://127.0.0.1:{port}/live.webm");

    let (thread, started) = start_thread(&url, None);
    let error = wait_for_error(&thread.handle(), bound, started);
    assert_reported_once(&thread, &error, period);
    drop(thread);
    std::fs::remove_dir_all(dir).ok();
}

#[test]
fn a_connection_reset_after_a_seek_is_reported_once_and_stops_the_audio_thread() {
    let _serial = serial();
    if !common::ffmpeg_available() {
        return;
    }
    let dir = common::scratch_dir("audio-reset-seek");
    let path = opus_webm(&dir);
    let Some(period) = packet_period(&path) else {
        common::fixture_failed("ffprobe cannot read the opus fixture");
        return;
    };
    let body = std::fs::read(&path).unwrap();
    let seek_target = Duration::from_secs((SECONDS / 2) as u64);
    let bound = Duration::from_secs(SECONDS as u64) + period * 100;
    lumina_video_core::audio_output::set_null_output(true);
    std::env::set_var("LUMINA_VIDEO_BACKEND", "ffmpeg");
    let port = serve_reset_half(body);
    let url = format!("http://127.0.0.1:{port}/audio.webm");

    let (thread, started) = start_thread(&url, None);
    thread.seek(seek_target);
    let error = wait_for_error(&thread.handle(), bound, started);
    assert_reported_once(&thread, &error, period);
    drop(thread);
    std::fs::remove_dir_all(dir).ok();
}
