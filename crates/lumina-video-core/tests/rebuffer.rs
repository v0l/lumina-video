#![cfg(all(feature = "ffmpeg", target_os = "linux"))]

mod common;

use std::cell::Cell;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::process::Command;
use std::time::{Duration, Instant};

use lumina_video_core::ffmpeg_media::FfmpegDemuxerProvider;
use lumina_video_core::media_backend::{DemuxerProvider, Packet, StreamKind};
use lumina_video_core::packet_player::{Offer, PacketEvent, PacketPlayer, PacketSink, SinkEvent};

const SECONDS: u32 = 12;
const TICK: Duration = Duration::from_millis(20);
const TICKS_PER_GAP: u32 = 20;
const GAP: Duration = Duration::from_millis(100);
const LINK_SHARE: f64 = 0.9;

struct RealTimeSink {
    stream: usize,
    time_base: (i32, i32),
    offered_us: i64,
    played_us: Cell<i64>,
    at: Cell<Instant>,
    started: bool,
    finishing: bool,
}

impl RealTimeSink {
    fn play(&self) {
        let now = Instant::now();
        let step = now.duration_since(self.at.replace(now)).as_micros() as i64;
        self.played_us
            .set((self.played_us.get() + step).min(self.offered_us));
    }
}

impl PacketSink for RealTimeSink {
    fn stream(&self) -> usize {
        self.stream
    }
    fn offer(&mut self, packet: &Packet) -> Result<Offer, String> {
        self.play();
        let ticks = packet.pts.or(packet.dts).ok_or("no pts")?;
        let us = ticks * 1_000_000 * i64::from(self.time_base.0) / i64::from(self.time_base.1);
        self.offered_us = self.offered_us.max(us);
        Ok(Offer::Taken { pts_us: us })
    }
    fn backlog(&self) -> usize {
        self.play();
        ((self.offered_us - self.played_us.get()) / 40_000) as usize
    }
    fn set_clock(&mut self, _clock_us: Option<i64>) {}
    fn set_paused(&mut self, _paused: bool) {}
    fn finish(&mut self) -> Result<(), String> {
        self.finishing = true;
        Ok(())
    }
    fn reset(&mut self) -> Result<(), String> {
        Ok(())
    }
    fn poll(&mut self) -> Result<Vec<SinkEvent>, String> {
        self.play();
        if self.offered_us > 0 && !self.started {
            self.started = true;
            return Ok(vec![SinkEvent::Started]);
        }
        if self.finishing && self.played_us.get() >= self.offered_us {
            self.finishing = false;
            return Ok(vec![SinkEvent::Ended]);
        }
        Ok(vec![])
    }
    fn close(&mut self) {}
}

fn serve_slowly(body: Vec<u8>) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/film.mkv", listener.local_addr().unwrap());
    let rate = body.len() as f64 / f64::from(SECONDS) * LINK_SHARE;
    let gap_share = 1.0 + GAP.as_secs_f64() / (TICK * TICKS_PER_GAP).as_secs_f64();
    let chunk = (rate * gap_share * TICK.as_secs_f64()) as usize;
    std::thread::spawn(move || {
        while let Ok((mut stream, _)) = listener.accept() {
            let mut buf = [0u8; 2048];
            let _ = stream.read(&mut buf);
            let head = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: video/x-matroska\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            if stream.write_all(head.as_bytes()).is_err() {
                continue;
            }
            let mut due = Instant::now();
            for (i, part) in body.chunks(chunk).enumerate() {
                if stream.write_all(part).is_err() {
                    break;
                }
                due += TICK;
                if i as u32 % TICKS_PER_GAP == TICKS_PER_GAP - 1 {
                    due += GAP;
                }
                std::thread::sleep(due.saturating_duration_since(Instant::now()));
            }
        }
    });
    url
}

fn film() -> Option<Vec<u8>> {
    if !common::ffmpeg_available() {
        return None;
    }
    let path = common::scratch_dir("rebuffer").join("film.mkv");
    let made = Command::new("ffmpeg")
        .args(["-hide_banner", "-loglevel", "error", "-y", "-f", "lavfi"])
        .arg("-i")
        .arg(format!("testsrc2=s=320x180:r=25:d={SECONDS}"))
        .args(["-vf", "noise=alls=40:allf=t", "-c:v", "libx264"])
        .args(["-pix_fmt", "yuv420p", "-g", "25", "-bf", "0"])
        .args(["-b:v", "2M", "-minrate", "2M", "-maxrate", "2M"])
        .args(["-bufsize", "200k"])
        .arg(&path)
        .status()
        .is_ok_and(|s| s.success());
    let body = made.then(|| std::fs::read(&path).ok()).flatten();
    if body.is_none() {
        common::fixture_failed("the film fixture could not be made");
    }
    body
}

#[test]
fn a_link_slower_than_the_film_with_gaps_does_not_stutter_over_and_over() {
    let Some(body) = film() else {
        return;
    };
    let url = serve_slowly(body);
    let demuxer = FfmpegDemuxerProvider.open(&url).unwrap();
    let info = demuxer.info().clone();
    let video = info.best(StreamKind::Video).unwrap();
    let sink = RealTimeSink {
        stream: video.index,
        time_base: video.time_base,
        offered_us: 0,
        played_us: Cell::new(0),
        at: Cell::new(Instant::now()),
        started: false,
        finishing: false,
    };
    let mut player = PacketPlayer::new(demuxer, 0, Some(sink), None);

    let began = Instant::now();
    let mut rebuffers = 0;
    let mut waiting_since = None;
    let mut waited = Duration::ZERO;
    let mut ended = false;
    while !ended && began.elapsed() < Duration::from_secs(u64::from(SECONDS) * 4) {
        for event in player.poll().unwrap() {
            match event {
                PacketEvent::Buffering(true) => {
                    rebuffers += 1;
                    waiting_since = Some(Instant::now());
                }
                PacketEvent::Buffering(false) => {
                    waited += waiting_since.take().map_or(Duration::ZERO, |s| s.elapsed());
                }
                PacketEvent::Ended => ended = true,
                _ => {}
            }
        }
        std::thread::sleep(Duration::from_millis(5));
    }

    println!(
        "{rebuffers} rebuffers, {waited:?} waiting, {:?} total",
        began.elapsed()
    );
    assert!(ended, "the film did not end");
    assert!(rebuffers <= 3, "{rebuffers} rebuffers, {waited:?} waiting");
}
