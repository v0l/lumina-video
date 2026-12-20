#![cfg(all(feature = "ffmpeg", target_os = "linux"))]

mod common;

use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use lumina_video_core::ffmpeg_media::FfmpegDemuxerProvider;
use lumina_video_core::media_backend::{DemuxerProvider, Packet, StreamKind};
use lumina_video_core::packet_player::{Offer, PacketEvent, PacketPlayer, PacketSink, SinkEvent};

struct LiveServer {
    port: u16,
    published: Arc<AtomicUsize>,
    bytes_per_second: Arc<AtomicUsize>,
    playlist_fetches: Arc<Mutex<Vec<Instant>>>,
    stop: Arc<AtomicBool>,
}

impl LiveServer {
    fn url(&self) -> String {
        format!("http://127.0.0.1:{}/live.m3u8", self.port)
    }
}

impl Drop for LiveServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

fn build_segments(dir: &Path, seconds: u32) -> bool {
    Command::new("ffmpeg")
        .args(["-hide_banner", "-loglevel", "error", "-y"])
        .args(["-f", "lavfi", "-i"])
        .arg(format!("testsrc=s=320x180:r=25:d={seconds}"))
        .args([
            "-c:v", "libx264", "-pix_fmt", "yuv420p", "-g", "25", "-bf", "0",
        ])
        .args(["-f", "hls", "-hls_time", "1", "-hls_list_size", "0"])
        .args(["-hls_segment_filename"])
        .arg(dir.join("seg%d.ts"))
        .arg(dir.join("source.m3u8"))
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

fn live_playlist(published: usize) -> String {
    let mut body = String::from(
        "#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:2\n#EXT-X-MEDIA-SEQUENCE:0\n",
    );
    for i in 0..published {
        body.push_str(&format!("#EXTINF:1.000000,\nseg{i}.ts\n"));
    }
    body
}

fn serve_live(dir: PathBuf, published: usize) -> LiveServer {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = LiveServer {
        port,
        published: Arc::new(AtomicUsize::new(published)),
        bytes_per_second: Arc::new(AtomicUsize::new(0)),
        playlist_fetches: Arc::new(Mutex::new(Vec::new())),
        stop: Arc::new(AtomicBool::new(false)),
    };
    let published = Arc::clone(&server.published);
    let rate = Arc::clone(&server.bytes_per_second);
    let fetches = Arc::clone(&server.playlist_fetches);
    let stop = Arc::clone(&server.stop);
    std::thread::spawn(move || {
        while !stop.load(Ordering::Relaxed) {
            let Ok((mut stream, _)) = listener.accept() else {
                std::thread::sleep(Duration::from_millis(5));
                continue;
            };
            let (dir, published, rate, fetches) = (
                dir.clone(),
                Arc::clone(&published),
                Arc::clone(&rate),
                Arc::clone(&fetches),
            );
            std::thread::spawn(move || {
                stream.set_nonblocking(false).ok();
                let mut buf = [0u8; 2048];
                let n = stream.read(&mut buf).unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]).to_string();
                let path = req
                    .split_whitespace()
                    .nth(1)
                    .unwrap_or("/")
                    .trim_start_matches('/')
                    .to_string();
                let (ctype, body) = if path.ends_with(".m3u8") {
                    fetches.lock().unwrap().push(Instant::now());
                    (
                        "application/vnd.apple.mpegurl",
                        live_playlist(published.load(Ordering::Relaxed)).into_bytes(),
                    )
                } else {
                    let index: usize = path
                        .trim_start_matches("seg")
                        .trim_end_matches(".ts")
                        .parse()
                        .unwrap_or(usize::MAX);
                    match std::fs::read(dir.join(&path)) {
                        Ok(b) if index < published.load(Ordering::Relaxed) => ("video/mp2t", b),
                        _ => {
                            let _ = stream.write_all(
                                b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                            );
                            return;
                        }
                    }
                };
                let head = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = stream.write_all(head.as_bytes());
                let mut sent = 0;
                while sent < body.len() {
                    let limit = rate.load(Ordering::Relaxed);
                    let chunk = if limit == 0 {
                        body.len() - sent
                    } else {
                        (limit / 20).max(1).min(body.len() - sent)
                    };
                    if stream.write_all(&body[sent..sent + chunk]).is_err() {
                        break;
                    }
                    sent += chunk;
                    if limit != 0 {
                        std::thread::sleep(Duration::from_millis(50));
                    }
                }
            });
        }
    });
    server
}

struct PacedSink {
    stream: usize,
    time_base: (i32, i32),
    origin_us: i64,
    first_offer: Option<Instant>,
    pts_us: Vec<i64>,
    started: bool,
}

impl PacketSink for PacedSink {
    fn stream(&self) -> usize {
        self.stream
    }
    fn offer(&mut self, packet: &Packet) -> Result<Offer, String> {
        let ticks = packet.pts.or(packet.dts).ok_or("no pts")?;
        let us = ticks * 1_000_000 * i64::from(self.time_base.0) / i64::from(self.time_base.1)
            - self.origin_us;
        self.first_offer.get_or_insert_with(Instant::now);
        self.pts_us.push(us);
        Ok(Offer::Taken { pts_us: us })
    }
    fn backlog(&self) -> usize {
        let Some(first) = self.first_offer else {
            return 0;
        };
        let played_us = first.elapsed().as_micros() as i64;
        self.pts_us.iter().filter(|p| **p > played_us).count()
    }
    fn set_clock(&mut self, _clock_us: Option<i64>) {}
    fn set_paused(&mut self, _paused: bool) {}
    fn finish(&mut self) -> Result<(), String> {
        Ok(())
    }
    fn reset(&mut self) -> Result<(), String> {
        Ok(())
    }
    fn poll(&mut self) -> Result<Vec<SinkEvent>, String> {
        if !self.pts_us.is_empty() && !self.started {
            self.started = true;
            return Ok(vec![
                SinkEvent::Started,
                SinkEvent::FirstPresented { pts_us: 0 },
            ]);
        }
        Ok(Vec::new())
    }
    fn close(&mut self) {}
}

fn open_player(server: &LiveServer) -> PacketPlayer<PacedSink> {
    let url = server.url();
    let demuxer = Arc::new(FfmpegDemuxerProvider).open(&url).unwrap();
    let info = demuxer.info().clone();
    let video = info.best(StreamKind::Video).unwrap().clone();
    let sink = PacedSink {
        stream: video.index,
        time_base: video.time_base,
        origin_us: info.origin().as_micros() as i64,
        first_offer: None,
        pts_us: Vec::new(),
        started: false,
    };
    let mut player = PacketPlayer::new(demuxer, 0, Some(sink), None);
    player.set_stall_target_duration(lumina_video_core::hls_open::live_target_duration_secs(&url));
    player
}

fn poll_until(
    player: &mut PacketPlayer<PacedSink>,
    limit: Duration,
    mut done: impl FnMut(&[PacketEvent], &Option<String>) -> bool,
) -> (Vec<PacketEvent>, Option<String>) {
    let until = Instant::now() + limit;
    let mut all = Vec::new();
    let mut failure = None;
    while Instant::now() < until {
        match player.poll() {
            Ok(events) => all.extend(events),
            Err(e) => failure = Some(e),
        }
        if done(&all, &failure) {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    (all, failure)
}

fn fixture(name: &str, published: usize) -> (LiveServer, PathBuf) {
    assert!(common::ffmpeg_available(), "ffmpeg missing");
    let dir = common::scratch_dir(name);
    assert!(build_segments(&dir, 14), "cannot build segments");
    (serve_live(dir.clone(), published), dir)
}

fn has_note(events: &[PacketEvent], needle: &str) -> bool {
    events
        .iter()
        .any(|e| matches!(e, PacketEvent::Note(n) if n.contains(needle)))
}

#[test]
fn a_live_hls_stream_that_trickles_then_stalls_shows_buffering_and_recovers_when_data_returns() {
    let (server, _dir) = fixture("live-hls-recover", 3);
    server.bytes_per_second.store(60_000, Ordering::Relaxed);
    let mut player = open_player(&server);

    let (events, failure) = poll_until(&mut player, Duration::from_secs(12), |e, f| {
        f.is_some() || e.contains(&PacketEvent::Buffering(true))
    });
    assert!(failure.is_none(), "{failure:?} {events:?}");
    assert!(
        events.contains(&PacketEvent::Buffering(true)),
        "the picture ran dry with no buffering state: {events:?}"
    );
    assert!(
        has_note(&events, "buffering: no packet from the container"),
        "{events:?}"
    );
    assert!(has_note(&events, "last packet at media time"), "{events:?}");
    assert!(
        !server.playlist_fetches.lock().unwrap().is_empty(),
        "the server never saw a playlist fetch"
    );

    server.bytes_per_second.store(0, Ordering::Relaxed);
    server.published.store(8, Ordering::Relaxed);
    let (events, failure) = poll_until(&mut player, Duration::from_secs(20), |e, f| {
        f.is_some() || e.contains(&PacketEvent::Buffering(false))
    });
    assert!(failure.is_none(), "{failure:?}");
    assert!(
        events.contains(&PacketEvent::Buffering(false)),
        "data returned but buffering never cleared: {events:?}"
    );
    assert!(has_note(&events, "stream data is flowing again"));
}

#[test]
fn a_live_hls_stream_that_never_returns_ends_with_a_reason_after_the_playlist_derived_bound() {
    let (server, _dir) = fixture("live-hls-end", 3);
    let mut player = open_player(&server);
    let began = Instant::now();
    let (events, failure) = poll_until(&mut player, Duration::from_secs(40), |_, f| f.is_some());
    let failure = failure.unwrap_or_else(|| {
        panic!(
            "the player sat silent for {:?} on a stalled stream: {events:?}",
            began.elapsed()
        )
    });
    assert!(
        failure.starts_with("the stream stalled: no packet from the container"),
        "{failure}"
    );
    assert!(failure.contains("last packet at media time"), "{failure}");
    assert!(failure.contains("bound 5.0 s"), "{failure}");
    assert!(events.contains(&PacketEvent::Buffering(true)), "{events:?}");
}
