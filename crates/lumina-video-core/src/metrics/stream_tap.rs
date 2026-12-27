use std::io::{Read, Write};
use std::net::TcpStream;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::audio_desc::PmtFinder;

use crate::metrics::audio_health::{ByteRate, TsScan};

pub fn is_live_satip(url: &str) -> bool {
    url.starts_with("http://")
        && url.contains("freq=")
        && (url.contains("msys=") || url.contains("sr="))
}

const WINDOW_S: f64 = 10.0;

#[derive(Clone, Debug, Default, PartialEq)]
pub struct TapReading {
    pub errors_per_min: u32,
    pub audio_gap_ms: u32,
    pub silence_ms: u32,
    pub peak_kb_s: Option<u32>,
    pub mean_kb_s: Option<u32>,
}

#[derive(Default)]
struct State {
    scan: TsScan,
    rate: ByteRate,
    finder: PmtFinder,
    silences: Vec<(f64, f64)>,
    last_read: Option<Instant>,
    marks: crate::metrics::zap_stages::StreamMarks,
}

fn note_marks(
    marks: &mut crate::metrics::zap_stages::StreamMarks,
    now: Instant,
    audio_pid: Option<u16>,
    packet: &[u8],
) {
    if packet.len() != 188 || packet[0] != 0x47 {
        return;
    }
    let pid = (((packet[1] & 0x1F) as u16) << 8) | packet[2] as u16;
    let start = packet[1] & 0x40 != 0;
    if pid == 0 && start {
        marks.pat.get_or_insert(now);
    }
    let adaptation = (packet[3] >> 4) & 2 != 0 && packet[4] > 0;
    if pid >= 0x20 && start && adaptation && packet[5] & 0x40 != 0 && Some(pid) != audio_pid {
        marks.key_frame.get_or_insert(now);
    }
}

pub struct StreamTap {
    state: Arc<Mutex<State>>,
    stop: Arc<AtomicBool>,
    started: Instant,
}

pub fn split_http(url: &str) -> Option<(String, u16, String)> {
    let rest = url.strip_prefix("http://")?;
    let (authority, path) = match rest.find('/') {
        Some(i) => (&rest[..i], &rest[i..]),
        None => (rest, "/"),
    };
    let (host, port) = match authority.rsplit_once(':') {
        Some((h, p)) => (h, p.parse().ok()?),
        None => (authority, 80),
    };
    Some((host.to_string(), port, path.to_string()))
}

impl State {
    fn on_bytes(&mut self, started: Instant, data: &[u8]) {
        let now = Instant::now();
        if let Some(prev) = self.last_read {
            let gap = now.duration_since(prev).as_secs_f64() * 1000.0;
            self.silences
                .push((now.duration_since(started).as_secs_f64(), gap));
        }
        self.last_read = Some(now);
        self.marks.first_bytes.get_or_insert(now);
        let t = now.duration_since(started).as_secs_f64();
        self.rate.add(t as u64, data.len() as u64);
        for pkt in data.as_chunks::<188>().0 {
            note_marks(&mut self.marks, now, self.scan.audio_pid, pkt);
            if self.scan.audio_pid.is_none() {
                if let Some(a) = self
                    .finder
                    .push(pkt)
                    .and_then(|audio| audio.first().cloned())
                {
                    self.scan.audio_pid = Some(a.pid);
                    self.marks.pmt.get_or_insert(now);
                }
            }
        }
        self.scan.feed(t, data);
    }
}

impl StreamTap {
    pub fn start(url: &str) -> Option<StreamTap> {
        let (host, port, path) = split_http(url)?;
        let state = Arc::new(Mutex::new(State::default()));
        let stop = Arc::new(AtomicBool::new(false));
        let started = Instant::now();
        let (st, sp) = (state.clone(), stop.clone());
        std::thread::Builder::new()
            .name("stream-tap".into())
            .spawn(move || {
                let _ = run(&host, port, &path, started, &st, &sp);
            })
            .ok()?;
        Some(StreamTap {
            state,
            stop,
            started,
        })
    }

    pub fn marks(&self) -> crate::metrics::zap_stages::StreamMarks {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).marks
    }

    pub fn reading(&self) -> TapReading {
        let mut s = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let now = self.started.elapsed().as_secs_f64();
        s.silences.retain(|(t, _)| now - t <= WINDOW_S);
        let silence = s
            .silences
            .iter()
            .map(|(_, g)| *g)
            .fold(0.0, f64::max)
            .round() as u32;
        TapReading {
            errors_per_min: s.scan.errors_per_min(now),
            audio_gap_ms: s.scan.max_gap_ms(now, WINDOW_S),
            silence_ms: silence,
            peak_kb_s: s.rate.peak_kb_s(),
            mean_kb_s: s.rate.mean_kb_s(),
        }
    }
}

impl Drop for StreamTap {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

fn run(
    host: &str,
    port: u16,
    path: &str,
    started: Instant,
    state: &Mutex<State>,
    stop: &AtomicBool,
) -> std::io::Result<()> {
    let mut sock = TcpStream::connect((host, port))?;
    sock.set_read_timeout(Some(Duration::from_millis(500)))?;
    write!(
        sock,
        "GET {path} HTTP/1.0\r\nHost: {host}:{port}\r\nUser-Agent: tvbench-tap\r\n\r\n"
    )?;
    let mut head = Vec::new();
    let mut byte = [0u8; 1];
    while !head.ends_with(b"\r\n\r\n") && head.len() < 4096 {
        if stop.load(Ordering::Relaxed) {
            return Ok(());
        }
        match sock.read(&mut byte) {
            Ok(0) => return Ok(()),
            Ok(_) => head.push(byte[0]),
            Err(e) if is_timeout(&e) => continue,
            Err(e) => return Err(e),
        }
    }
    let mut buf = vec![0u8; 64 * 1024];
    let mut carry: Vec<u8> = Vec::new();
    while !stop.load(Ordering::Relaxed) {
        let n = match sock.read(&mut buf) {
            Ok(0) => return Ok(()),
            Ok(n) => n,
            Err(e) if is_timeout(&e) => continue,
            Err(e) => return Err(e),
        };
        carry.extend_from_slice(&buf[..n]);
        if carry.first() != Some(&0x47) {
            match carry.iter().position(|b| *b == 0x47) {
                Some(i) => {
                    carry.drain(..i);
                }
                None => {
                    carry.clear();
                    continue;
                }
            }
        }
        let whole = carry.len() / 188 * 188;
        let chunk: Vec<u8> = carry.drain(..whole).collect();
        state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .on_bytes(started, &chunk);
    }
    Ok(())
}

pub fn is_timeout(e: &std::io::Error) -> bool {
    matches!(
        e.kind(),
        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;

    fn packet(pid: u16, cc: u8) -> [u8; 188] {
        let mut p = [0xffu8; 188];
        p[0] = 0x47;
        p[1] = (pid >> 8) as u8 & 0x1f;
        p[2] = pid as u8;
        p[3] = 0x10 | (cc & 0x0f);
        p
    }

    fn serve(script: impl FnOnce(&mut TcpStream) + Send + 'static) -> u16 {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        std::thread::spawn(move || {
            let (mut s, _) = l.accept().unwrap();
            let mut req = [0u8; 512];
            let _ = s.read(&mut req);
            s.write_all(b"HTTP/1.0 200 OK\r\nContent-Type: video/mp2t\r\n\r\n")
                .unwrap();
            script(&mut s);
        });
        port
    }

    fn wait_for(tap: &StreamTap, mut ok: impl FnMut(&TapReading) -> bool) -> TapReading {
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut last = tap.reading();
        while Instant::now() < deadline {
            if ok(&last) {
                return last;
            }
            std::thread::sleep(Duration::from_millis(50));
            let r = tap.reading();
            last = TapReading {
                silence_ms: last.silence_ms.max(r.silence_ms),
                audio_gap_ms: last.audio_gap_ms.max(r.audio_gap_ms),
                ..r
            };
        }
        last
    }

    #[test]
    fn a_stream_delivered_in_bursts_shows_a_long_silence() {
        let port = serve(|s| {
            for burst in 0..3u8 {
                let mut data = Vec::new();
                for i in 0..200u8 {
                    data.extend_from_slice(&packet(0x100, burst.wrapping_mul(200).wrapping_add(i)));
                }
                s.write_all(&data).unwrap();
                std::thread::sleep(Duration::from_millis(400));
            }
        });
        let tap = StreamTap::start(&format!("http://127.0.0.1:{port}/?src=1")).unwrap();
        let r = wait_for(&tap, |r| r.silence_ms >= 350);
        assert!(r.silence_ms >= 350, "{r:?}");
    }

    #[test]
    fn a_steady_stream_shows_short_silences_and_no_errors() {
        let port = serve(|s| {
            for i in 0..100u8 {
                s.write_all(&packet(0x100, i)).unwrap();
                std::thread::sleep(Duration::from_millis(5));
            }
        });
        let tap = StreamTap::start(&format!("http://127.0.0.1:{port}/")).unwrap();
        let r = wait_for(&tap, |r| r.mean_kb_s.is_some() && r.silence_ms > 0);
        assert!(r.silence_ms < 150, "{r:?}");
        assert_eq!(r.errors_per_min, 0);
    }

    #[test]
    fn dropped_packets_from_the_box_show_as_continuity_errors() {
        let port = serve(|s| {
            let mut data = Vec::new();
            for cc in [0u8, 1, 2, 6, 7, 8] {
                data.extend_from_slice(&packet(0x100, cc));
            }
            s.write_all(&data).unwrap();
            std::thread::sleep(Duration::from_millis(300));
        });
        let tap = StreamTap::start(&format!("http://127.0.0.1:{port}/")).unwrap();
        let r = wait_for(&tap, |r| r.errors_per_min > 0);
        assert_eq!(r.errors_per_min, 1);
    }

    #[test]
    fn a_would_block_and_a_timed_out_socket_read_are_both_timeouts() {
        for kind in [std::io::ErrorKind::WouldBlock, std::io::ErrorKind::TimedOut] {
            assert!(is_timeout(&std::io::Error::new(kind, "x")));
        }
        assert!(!is_timeout(&std::io::Error::new(
            std::io::ErrorKind::ConnectionReset,
            "x"
        )));
    }

    #[test]
    fn urls_split_into_host_port_and_path() {
        assert_eq!(
            split_http("http://10.0.0.2:8875/?src=1&freq=10773"),
            Some(("10.0.0.2".into(), 8875, "/?src=1&freq=10773".into()))
        );
        assert_eq!(split_http("file:///a.ts"), None);
    }
}
