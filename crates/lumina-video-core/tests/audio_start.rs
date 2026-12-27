#![cfg(all(
    feature = "ffmpeg",
    any(target_os = "linux", target_os = "macos", target_os = "windows")
))]

mod common;

use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use lumina_video_core::media_backend::{default_providers, AudioOutput};
use lumina_video_core::media_decoder::MediaAudioDecoder;

const THROTTLE_TICK: Duration = Duration::from_millis(20);
const CDN_BIG_RANGE_BYTES: usize = 16 * 1024 * 1024;
const CDN_BIG_RANGE_STALL: Duration = Duration::from_millis(800);

type RangeLog = Arc<Mutex<Vec<(usize, Option<usize>)>>>;

struct Served {
    port: u16,
    sent: Arc<AtomicUsize>,
    ranges: RangeLog,
    stop: Arc<AtomicBool>,
}

impl Drop for Served {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

fn serve_capped(path: PathBuf, bytes_per_second: usize) -> Served {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    listener.set_nonblocking(true).expect("nonblocking");
    let port = listener.local_addr().expect("addr").port();
    let body = Arc::new(std::fs::read(&path).expect("read fixture"));
    let sent = Arc::new(AtomicUsize::new(0));
    let ranges = Arc::new(Mutex::new(Vec::new()));
    let stop = Arc::new(AtomicBool::new(false));
    let served = Served {
        port,
        sent: Arc::clone(&sent),
        ranges: Arc::clone(&ranges),
        stop: Arc::clone(&stop),
    };
    let ctype = if path.extension().is_some_and(|e| e == "webm") {
        "audio/webm"
    } else {
        "audio/mp4"
    };
    std::thread::spawn(move || {
        while !stop.load(Ordering::Relaxed) {
            let Ok((mut stream, _)) = listener.accept() else {
                std::thread::sleep(Duration::from_millis(2));
                continue;
            };
            let body = Arc::clone(&body);
            let sent = Arc::clone(&sent);
            let ranges = Arc::clone(&ranges);
            let stop = Arc::clone(&stop);
            std::thread::spawn(move || {
                stream.set_nonblocking(false).ok();
                let mut buf = [0u8; 4096];
                let n = stream.read(&mut buf).unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]).to_lowercase();
                let spec = req
                    .lines()
                    .find_map(|l| l.strip_prefix("range: bytes="))
                    .map(str::trim);
                let total = body.len();
                let (start, end) = match spec.and_then(|s| s.split_once('-')) {
                    Some((a, b)) => (
                        a.trim().parse::<usize>().unwrap_or(0).min(total),
                        b.trim().parse::<usize>().ok(),
                    ),
                    None => (0, None),
                };
                if let Ok(mut r) = ranges.lock() {
                    r.push((start, end));
                }
                let last = end.map_or(total - 1, |e| e.min(total - 1));
                let slice = body.get(start..=last).unwrap_or(&[]);
                if slice.len() > CDN_BIG_RANGE_BYTES {
                    std::thread::sleep(CDN_BIG_RANGE_STALL);
                }
                let head = if spec.is_some() {
                    format!(
                        "HTTP/1.1 206 Partial Content\r\nContent-Type: {ctype}\r\nAccept-Ranges: bytes\r\nContent-Range: bytes {start}-{last}/{total}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        slice.len()
                    )
                } else {
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: {ctype}\r\nAccept-Ranges: bytes\r\nContent-Length: {total}\r\nConnection: close\r\n\r\n"
                    )
                };
                if stream.write_all(head.as_bytes()).is_err() {
                    return;
                }
                let chunk =
                    (bytes_per_second as f64 * THROTTLE_TICK.as_secs_f64()).max(1.0) as usize;
                let began = Instant::now();
                let mut delivered = 0usize;
                for part in slice.chunks(chunk) {
                    let due = Duration::from_secs_f64(delivered as f64 / bytes_per_second as f64);
                    if let Some(wait) = due.checked_sub(began.elapsed()) {
                        std::thread::sleep(wait);
                    }
                    if stop.load(Ordering::Relaxed) || stream.write_all(part).is_err() {
                        break;
                    }
                    sent.fetch_add(part.len(), Ordering::Relaxed);
                    delivered += part.len();
                }
            });
        }
    });
    served
}

#[derive(Clone, Copy, Debug)]
enum Layout {
    OpusWebm,
    AacMp4MoovAtEnd,
    AacMp4MoovAtFront,
}

impl Layout {
    fn name(self) -> &'static str {
        match self {
            Layout::OpusWebm => "opus/webm",
            Layout::AacMp4MoovAtEnd => "aac/m4a moov end",
            Layout::AacMp4MoovAtFront => "aac/m4a moov front",
        }
    }

    fn build(self, dir: &Path, seconds: u32) -> Option<PathBuf> {
        let (ext, codec, movflags): (&str, &str, Option<&str>) = match self {
            Layout::OpusWebm => ("webm", "libopus", None),
            Layout::AacMp4MoovAtEnd => ("m4a", "aac", None),
            Layout::AacMp4MoovAtFront => ("m4a", "aac", Some("+faststart")),
        };
        let out = dir.join(format!(
            "{}-{seconds}.{ext}",
            self.name().replace([' ', '/'], "-")
        ));
        let source = format!("sine=frequency=440:sample_rate=48000:duration={seconds}");
        let mut cmd = Command::new("ffmpeg");
        cmd.args(["-hide_banner", "-loglevel", "error", "-y"])
            .args(["-f", "lavfi", "-i", &source])
            .args(["-c:a", codec, "-b:a", "96k"]);
        if let Some(flags) = movflags {
            cmd.args(["-movflags", flags]);
        }
        let ok = cmd.arg(&out).status().ok()?.success();
        ok.then_some(out)
    }
}

struct FirstSound {
    ms: u128,
    bytes: usize,
    requests: usize,
    file_bytes: usize,
}

fn header_bytes(path: &Path) -> usize {
    let Ok(data) = std::fs::read(path) else {
        return 0;
    };
    let mut at = 0usize;
    let mut header = 0usize;
    while let Some(head) = data.get(at..at + 8) {
        let size = u32::from_be_bytes([head[0], head[1], head[2], head[3]]) as usize;
        let kind = &head[4..8];
        if size < 8 {
            break;
        }
        if kind == b"ftyp" || kind == b"moov" {
            header += size;
        }
        at += size;
    }
    header
}

fn first_sound(path: &Path, bytes_per_second: usize) -> FirstSound {
    let file_bytes = std::fs::metadata(path)
        .map(|m| m.len() as usize)
        .unwrap_or(0);
    let served = serve_capped(path.to_path_buf(), bytes_per_second);
    let url = format!(
        "http://127.0.0.1:{}/{}",
        served.port,
        path.file_name().unwrap().to_string_lossy()
    );
    let started = Instant::now();
    let mut audio = MediaAudioDecoder::open(
        &url,
        Arc::new(default_providers().expect("ffmpeg backend")),
        AudioOutput {
            sample_rate: 48_000,
            channels: 2,
        },
        true,
    )
    .expect("open audio");
    let samples = audio.decode_next().expect("decode").expect("first samples");
    assert!(!samples.data.is_empty());
    let ms = started.elapsed().as_millis();
    let bytes = served.sent.load(Ordering::Relaxed);
    let requests = served.ranges.lock().map(|r| r.len()).unwrap_or(0);
    drop(audio);
    FirstSound {
        ms,
        bytes,
        requests,
        file_bytes,
    }
}

#[test]
fn time_to_first_sound_does_not_grow_with_the_length_of_the_track() {
    if !common::ffmpeg_available() {
        eprintln!("ffmpeg missing, skipping");
        return;
    }
    let dir = common::scratch_dir("audio-start");
    let short_seconds = 4;
    let long_seconds = 3600;
    let rate = 2_000_000usize;
    let mut table = String::from(
        "length_s | layout | file_bytes | requests | bytes_read | ms_to_first_sound\n",
    );
    let mut failures = Vec::new();
    for layout in [
        Layout::OpusWebm,
        Layout::AacMp4MoovAtEnd,
        Layout::AacMp4MoovAtFront,
    ] {
        let (Some(short), Some(long)) = (
            layout.build(&dir, short_seconds),
            layout.build(&dir, long_seconds),
        ) else {
            common::fixture_failed(&format!("ffmpeg could not build {}", layout.name()));
            continue;
        };
        let short_run = first_sound(&short, rate);
        let long_run = first_sound(&long, rate);
        for (seconds, run) in [(short_seconds, &short_run), (long_seconds, &long_run)] {
            table.push_str(&format!(
                "{seconds} | {} | {} | {} | {} | {}\n",
                layout.name(),
                run.file_bytes,
                run.requests,
                run.bytes,
                run.ms
            ));
        }
        let extra_bytes = long_run.bytes.saturating_sub(short_run.bytes);
        let fetch_ms = (extra_bytes as f64 / rate as f64 * 1000.0) as u128;
        let allowed = short_run.ms + fetch_ms + 250;
        if long_run.ms > allowed {
            failures.push(format!(
                "{}: long {} ms > short {} ms + fetch of {} extra bytes {} ms",
                layout.name(),
                long_run.ms,
                short_run.ms,
                extra_bytes,
                fetch_ms
            ));
        }
        let long_cap = match layout {
            Layout::OpusWebm => short_run.bytes * 2,
            _ => header_bytes(&long) + short_run.bytes * 2,
        };
        if long_run.bytes > long_cap {
            failures.push(format!(
                "{}: {} bytes read before first sound of a {} byte file, allowed {} (header plus two short opens)",
                layout.name(),
                long_run.bytes,
                long_run.file_bytes,
                long_cap
            ));
        }
        let window_floor = lumina_video_core::ranged_http::AVIO_BUFFER_BYTES;
        let request_cap = long_run.bytes.div_ceil(window_floor) + 2;
        if long_run.requests > request_cap {
            failures.push(format!(
                "{}: {} requests to open, allowed {} (one per {} byte window)",
                layout.name(),
                long_run.requests,
                request_cap,
                window_floor
            ));
        }
    }
    let _ = std::fs::remove_dir_all(&dir);
    println!("{table}");
    assert!(failures.is_empty(), "{}\n{table}", failures.join("\n"));
}

#[cfg(feature = "device-audio")]
mod thread_entry {
    use super::*;
    use lumina_video_core::frame_queue::AudioThread;

    pub struct FirstCallback {
        pub ms: u128,
        pub bytes: usize,
        pub requests: usize,
    }

    pub fn first_callback(path: &Path, bytes_per_second: usize) -> FirstCallback {
        lumina_video_core::audio_output::set_null_output(true);
        let served = serve_capped(path.to_path_buf(), bytes_per_second);
        let url = format!(
            "http://127.0.0.1:{}/{}",
            served.port,
            path.file_name().unwrap().to_string_lossy()
        );
        let started = Instant::now();
        let thread = AudioThread::new(&url, None, None).expect("audio thread");
        let heard = Arc::new(Mutex::new(None::<Duration>));
        let tap_heard = Arc::clone(&heard);
        thread
            .handle()
            .set_played_tap(Some(Arc::new(move |buffer: &[f32], _| {
                if buffer.iter().any(|s| s.abs() > 1e-4) {
                    if let Ok(mut at) = tap_heard.lock() {
                        at.get_or_insert(started.elapsed());
                    }
                }
            })));
        thread.handle().start_playback_epoch();
        thread.play();
        let deadline = Instant::now() + Duration::from_secs(30);
        while Instant::now() < deadline && heard.lock().map(|h| h.is_none()).unwrap_or(true) {
            std::thread::sleep(Duration::from_millis(1));
        }
        let at = heard.lock().ok().and_then(|h| *h).expect("first sound");
        let bytes = served.sent.load(Ordering::Relaxed);
        let requests = served.ranges.lock().map(|r| r.len()).unwrap_or(0);
        drop(thread);
        FirstCallback {
            ms: at.as_millis(),
            bytes,
            requests,
        }
    }
}

#[cfg(feature = "device-audio")]
#[test]
fn audio_thread_first_callback_does_not_grow_with_the_length_of_the_track() {
    if !common::ffmpeg_available() {
        eprintln!("ffmpeg missing, skipping");
        return;
    }
    let dir = common::scratch_dir("audio-start-thread");
    let rate = 2_000_000usize;
    let mut table =
        String::from("length_s | layout | requests | bytes_read | ms_to_first_callback\n");
    let mut failures = Vec::new();
    for layout in [
        Layout::OpusWebm,
        Layout::AacMp4MoovAtEnd,
        Layout::AacMp4MoovAtFront,
    ] {
        let (Some(short), Some(long)) = (layout.build(&dir, 4), layout.build(&dir, 3600)) else {
            common::fixture_failed(&format!("ffmpeg could not build {}", layout.name()));
            continue;
        };
        let short_run = thread_entry::first_callback(&short, rate);
        let long_run = thread_entry::first_callback(&long, rate);
        for (seconds, run) in [(4, &short_run), (3600, &long_run)] {
            table.push_str(&format!(
                "{seconds} | {} | {} | {} | {}\n",
                layout.name(),
                run.requests,
                run.bytes,
                run.ms
            ));
        }
        let extra_bytes = long_run.bytes.saturating_sub(short_run.bytes);
        let fetch_ms = (extra_bytes as f64 / rate as f64 * 1000.0) as u128;
        let allowed = short_run.ms + fetch_ms + 250;
        if long_run.ms > allowed {
            failures.push(format!(
                "{}: long {} ms > short {} ms + fetch of {} extra bytes {} ms",
                layout.name(),
                long_run.ms,
                short_run.ms,
                extra_bytes,
                fetch_ms
            ));
        }
    }
    let _ = std::fs::remove_dir_all(&dir);
    println!("{table}");
    assert!(failures.is_empty(), "{}\n{table}", failures.join("\n"));
}
