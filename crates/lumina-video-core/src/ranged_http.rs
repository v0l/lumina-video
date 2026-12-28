use std::io::{self, Read, Seek, SeekFrom};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use http_body_util::BodyExt;
use hyper::body::{Bytes, Incoming};
use hyper::{header, Uri};
use tokio::runtime::Runtime;

use crate::network::{https_client, send_following_redirects, HttpClient};

pub const AVIO_BUFFER_BYTES: usize = 32 * 1024;

pub(crate) const CANCEL_POLL: Duration = Duration::from_millis(100);

fn cancelled_error() -> io::Error {
    io::Error::new(io::ErrorKind::Interrupted, "cancelled")
}

pub(crate) fn request_within(
    runtime: &Runtime,
    client: &HttpClient,
    uri: &mut Uri,
    range: Option<(u64, u64)>,
    deadline: Duration,
    cancel: &AtomicBool,
) -> io::Result<hyper::Response<Incoming>> {
    runtime.block_on(async {
        let send = send_following_redirects(client, uri, range);
        let cancelled = async {
            while !cancel.load(Ordering::Acquire) {
                tokio::time::sleep(CANCEL_POLL).await;
            }
        };
        tokio::select! {
            sent = tokio::time::timeout(deadline, send) => sent
                .map_err(|_| io::Error::new(
                    io::ErrorKind::TimedOut,
                    format!("request timed out after {deadline:?}"),
                ))?
                .map_err(|e| io::Error::other(e.to_string())),
            () = cancelled => Err(cancelled_error()),
        }
    })
}

pub(crate) fn data_within(
    runtime: &Runtime,
    body: &mut Incoming,
    idle: Duration,
    cancel: &AtomicBool,
) -> io::Result<Option<Bytes>> {
    let deadline = Instant::now() + idle;
    loop {
        if cancel.load(Ordering::Acquire) {
            return Err(cancelled_error());
        }
        if Instant::now() > deadline {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                format!("no data for {idle:?}"),
            ));
        }
        let polled =
            runtime.block_on(async { tokio::time::timeout(CANCEL_POLL, body.frame()).await });
        match polled {
            Err(_) => continue,
            Ok(None) => return Ok(None),
            Ok(Some(Err(e))) => return Err(io::Error::other(e.to_string())),
            Ok(Some(Ok(frame))) => {
                if let Ok(data) = frame.into_data() {
                    if !data.is_empty() {
                        return Ok(Some(data));
                    }
                }
            }
        }
    }
}

pub(crate) const MAX_CONSECUTIVE_READ_FAILURES: u32 = 5;

pub(crate) const RETRY_PAUSE: Duration = Duration::from_millis(200);

#[derive(Debug)]
pub enum RangedOpenError {
    Unsupported(String),
    RangeIgnored,
    Failed(String),
}

pub const WINDOW_GROWTH: u64 = 4;

const AMORTIZED_FIRST_BYTE_RATIO: u32 = 8;

const CEILING_RETRY_WINDOWS: u32 = 2 * AMORTIZED_FIRST_BYTE_RATIO;

#[derive(Debug, Clone)]
pub struct WindowPlan {
    next: u64,
    ceiling: Option<u64>,
    latency: Option<Duration>,
    last_whole: Option<(u64, Duration)>,
    quiet_since_stall: u32,
}

impl WindowPlan {
    pub fn new(first: u64) -> Self {
        Self {
            next: first.max(1),
            ceiling: None,
            latency: None,
            last_whole: None,
            quiet_since_stall: 0,
        }
    }

    pub fn window(&self, needed: u64) -> u64 {
        let wanted = self.next.max(needed);
        match self.ceiling {
            Some(ceiling) => wanted.min(ceiling.max(needed)),
            None => wanted,
        }
    }

    pub fn ceiling(&self) -> Option<u64> {
        self.ceiling
    }

    pub fn record_cut_short(&mut self, first_byte: Duration) {
        self.note_latency(first_byte);
    }

    fn note_latency(&mut self, first_byte: Duration) -> Duration {
        let typical = match self.latency {
            Some(seen) => (seen * 3 + first_byte) / 4,
            None => first_byte,
        };
        self.latency = Some(typical);
        typical
    }

    pub fn record(&mut self, window: u64, first_byte: Duration, total: Duration) {
        let before = self.latency;
        let typical = self.note_latency(first_byte);
        let stalled = match (before, self.last_whole) {
            (Some(usual), Some((previous, previous_total))) => {
                window > previous && first_byte > usual * 2 && first_byte > previous_total
            }
            _ => false,
        };
        if stalled {
            self.latency = before;
            self.ceiling = self.last_whole.map(|(w, _)| w);
            self.next = self.ceiling.unwrap_or(window);
            self.quiet_since_stall = 0;
            return;
        }
        self.quiet_since_stall = self.quiet_since_stall.saturating_add(1);
        if self.ceiling.is_some() && self.quiet_since_stall >= CEILING_RETRY_WINDOWS {
            self.ceiling = None;
        }
        self.last_whole = Some((window, total));
        let download = total.saturating_sub(first_byte);
        let amortized = download >= typical * AMORTIZED_FIRST_BYTE_RATIO;
        self.next = if amortized {
            window
        } else {
            window.saturating_mul(WINDOW_GROWTH)
        };
    }
}

struct Window {
    body: Incoming,
    ends_at: u64,
    opened: Instant,
    first_byte: Option<Duration>,
    requested: u64,
    started_at: u64,
}

pub struct RangedHttp {
    runtime: Runtime,
    client: HttpClient,
    uri: Uri,
    total: u64,
    declared: Option<u64>,
    pos: u64,
    window: Option<Window>,
    chunk: Bytes,
    plan: WindowPlan,
    read_timeout: Duration,
    cancel: Arc<AtomicBool>,
    requests: u64,
    failures: u32,
    in_order: bool,
    skip: u64,
}

fn content_length(res: &hyper::Response<Incoming>) -> Option<u64> {
    res.headers()
        .get(header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.trim().parse().ok())
}

fn parse_content_range(value: &str) -> Option<(u64, u64, u64)> {
    let rest = value.trim().strip_prefix("bytes")?.trim();
    let (span, total) = rest.split_once('/')?;
    let (first, last) = span.split_once('-')?;
    Some((
        first.trim().parse().ok()?,
        last.trim().parse().ok()?,
        total.trim().parse().ok()?,
    ))
}

fn io_error(message: impl Into<String>) -> io::Error {
    io::Error::other(message.into())
}

const LENGTH_UNKNOWN: u64 = u64::MAX;

const REFUSAL_STATUSES: [u16; 3] = [401, 403, 410];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RangeRefused {
    pub status: u16,
    pub pos: u64,
    pub total: u64,
}

impl std::fmt::Display for RangeRefused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "range request at {} of {} bytes refused with HTTP status {}, the url will not serve more",
            self.pos, self.total, self.status
        )
    }
}

impl std::error::Error for RangeRefused {}

impl RangeRefused {
    pub fn from_io(error: &io::Error) -> Option<&RangeRefused> {
        error.get_ref()?.downcast_ref::<RangeRefused>()
    }
}

impl RangedHttp {
    pub fn open(
        url: &str,
        read_timeout: Duration,
        cancel: Arc<AtomicBool>,
    ) -> Result<Self, RangedOpenError> {
        Self::open_with(url, read_timeout, cancel, false)
    }

    pub fn open_in_order(
        url: &str,
        read_timeout: Duration,
        cancel: Arc<AtomicBool>,
    ) -> Result<Self, RangedOpenError> {
        Self::open_with(url, read_timeout, cancel, true)
    }

    fn open_with(
        url: &str,
        read_timeout: Duration,
        cancel: Arc<AtomicBool>,
        whole_body: bool,
    ) -> Result<Self, RangedOpenError> {
        let uri: Uri = url
            .parse()
            .map_err(|_| RangedOpenError::Unsupported("not a valid http uri".into()))?;
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|e| RangedOpenError::Failed(e.to_string()))?;
        let client = https_client().map_err(|e| RangedOpenError::Failed(e.to_string()))?;
        let mut reader = Self {
            runtime,
            client,
            uri,
            total: 0,
            declared: None,
            pos: 0,
            window: None,
            chunk: Bytes::new(),
            plan: WindowPlan::new(AVIO_BUFFER_BYTES as u64),
            read_timeout,
            cancel,
            requests: 0,
            failures: 0,
            in_order: false,
            skip: 0,
        };
        reader.open_first_window(whole_body)?;
        Ok(reader)
    }

    pub fn total(&self) -> u64 {
        self.total
    }

    pub fn requests(&self) -> u64 {
        self.requests
    }

    fn request(&mut self, from: u64, wanted: u64) -> Result<hyper::Response<Incoming>, String> {
        request_within(
            &self.runtime,
            &self.client,
            &mut self.uri,
            Some((from, wanted)),
            self.read_timeout,
            &self.cancel,
        )
        .map_err(|e| e.to_string())
    }

    fn open_first_window(&mut self, whole_body: bool) -> Result<(), RangedOpenError> {
        let opened = Instant::now();
        let wanted = self.plan.window(0);
        let res = self.request(0, wanted).map_err(RangedOpenError::Failed)?;
        let status = res.status().as_u16();
        let range = res
            .headers()
            .get(header::CONTENT_RANGE)
            .and_then(|v| v.to_str().ok())
            .and_then(parse_content_range);
        let (first, last, total) = match (status, range) {
            (206, Some(range)) => range,
            (206, None) => {
                return Err(RangedOpenError::Unsupported(
                    "partial response without a usable Content-Range".into(),
                ));
            }
            (200, _) => {
                if !whole_body {
                    let further = self.request(1, 1).map_err(RangedOpenError::Failed)?;
                    return Err(if further.status().as_u16() == 206 {
                        RangedOpenError::Unsupported(
                            "the server ignored the Range header only from the start".into(),
                        )
                    } else {
                        RangedOpenError::RangeIgnored
                    });
                }
                self.declared = content_length(&res).filter(|n| *n > 0);
                let total = self.declared.unwrap_or(LENGTH_UNKNOWN);
                tracing::info!(
                    "ranged http host {} ignores Range, reading in order and asking again to go back, length {:?}",
                    self.uri.host().unwrap_or("unknown"),
                    self.declared
                );
                self.in_order = true;
                (0, total - 1, total)
            }
            (other, _) => return Err(RangedOpenError::Failed(format!("HTTP status {other}"))),
        };
        if first != 0 || total == 0 {
            return Err(RangedOpenError::Unsupported(
                "the server answered a different range".into(),
            ));
        }
        self.total = total;
        self.requests += 1;
        self.window = Some(Window {
            body: res.into_body(),
            ends_at: last + 1,
            opened,
            first_byte: None,
            requested: wanted,
            started_at: 0,
        });
        Ok(())
    }

    fn open_whole_body_for(&mut self, from: u64) -> io::Result<()> {
        let opened = Instant::now();
        let res = request_within(
            &self.runtime,
            &self.client,
            &mut self.uri,
            None,
            self.read_timeout,
            &self.cancel,
        )?;
        let status = res.status().as_u16();
        if REFUSAL_STATUSES.contains(&status) {
            return Err(io::Error::other(RangeRefused {
                status,
                pos: from,
                total: self.total,
            }));
        }
        if status != 200 || content_length(&res).filter(|n| *n > 0) != self.declared {
            return Err(io_error(format!(
                "asking again to reach byte {from} answered HTTP status {status} with length {:?}, was {:?}",
                content_length(&res),
                self.declared
            )));
        }
        self.requests += 1;
        self.skip = from;
        self.window = Some(Window {
            body: res.into_body(),
            ends_at: self.total,
            opened,
            first_byte: None,
            requested: self.total,
            started_at: 0,
        });
        Ok(())
    }

    fn open_window_at(&mut self, from: u64) -> io::Result<()> {
        if self.in_order {
            return self.open_whole_body_for(from);
        }
        let needed = AVIO_BUFFER_BYTES as u64;
        let wanted = self.plan.window(needed).min(self.total - from);
        let opened = Instant::now();
        let res = self.request(from, wanted).map_err(io_error)?;
        let status = res.status().as_u16();
        if from > 0 && REFUSAL_STATUSES.contains(&status) {
            return Err(io::Error::other(RangeRefused {
                status,
                pos: from,
                total: self.total,
            }));
        }
        if status != 206 {
            return Err(io_error(format!(
                "range request at {from} answered HTTP status {status}"
            )));
        }
        let ends_at = res
            .headers()
            .get(header::CONTENT_RANGE)
            .and_then(|v| v.to_str().ok())
            .and_then(parse_content_range)
            .map_or(
                from + wanted,
                |(first, last, _)| {
                    if first == from {
                        last + 1
                    } else {
                        from
                    }
                },
            );
        if ends_at <= from {
            return Err(io_error("the server answered a different range"));
        }
        self.requests += 1;
        self.window = Some(Window {
            body: res.into_body(),
            ends_at,
            opened,
            first_byte: None,
            requested: wanted,
            started_at: from,
        });
        Ok(())
    }

    fn next_chunk(&mut self) -> io::Result<Option<Bytes>> {
        let Some(window) = self.window.as_mut() else {
            return Ok(None);
        };
        let chunk = data_within(
            &self.runtime,
            &mut window.body,
            self.read_timeout,
            &self.cancel,
        )?;
        if chunk.is_some() && window.first_byte.is_none() {
            window.first_byte = Some(window.opened.elapsed());
        }
        Ok(chunk)
    }

    fn finish_window(&mut self) {
        self.close_window();
    }

    fn close_window(&mut self) {
        if let Some(window) = self.window.take() {
            let total = window.opened.elapsed();
            let first_byte = window.first_byte.unwrap_or(total);
            tracing::debug!(
                "ranged http window at {} requested {} bytes: first byte {:?}, whole {:?}",
                window.started_at,
                window.requested,
                first_byte,
                total
            );
            if self.pos >= window.ends_at {
                self.plan.record(window.requested, first_byte, total);
            } else if window.first_byte.is_some() {
                self.plan.record_cut_short(first_byte);
            }
        }
    }
}

impl Read for RangedHttp {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() || self.pos >= self.total {
            return Ok(0);
        }
        loop {
            if !self.chunk.is_empty() && self.skip > 0 {
                let passed = self.skip.min(self.chunk.len() as u64);
                drop(self.chunk.split_to(passed as usize));
                self.skip -= passed;
                continue;
            }
            if !self.chunk.is_empty() {
                let n = self.chunk.len().min(buf.len());
                let Some(head) = buf.get_mut(..n) else {
                    return Ok(0);
                };
                head.copy_from_slice(&self.chunk.split_to(n));
                self.pos += n as u64;
                if self.in_order {
                    self.failures = 0;
                }
                return Ok(n);
            }
            if self.window.as_ref().is_some_and(|w| self.pos >= w.ends_at) {
                self.failures = 0;
                self.finish_window();
            }
            if let Err(e) = self.fill_chunk() {
                self.recover(e)?;
            }
            if self.pos >= self.total && self.chunk.is_empty() {
                return Ok(0);
            }
        }
    }
}

impl RangedHttp {
    fn fill_chunk(&mut self) -> io::Result<()> {
        if self.window.is_none() {
            self.open_window_at(self.pos)?;
        }
        match self.next_chunk()? {
            Some(chunk) => {
                self.chunk = chunk;
            }
            None => {
                let ended_early = self.window.as_ref().is_some_and(|w| self.pos < w.ends_at);
                self.window = None;
                if self.total == LENGTH_UNKNOWN {
                    self.total = self.pos - self.skip;
                    self.skip = 0;
                } else if ended_early {
                    return Err(io_error("the connection closed before the range ended"));
                }
            }
        }
        Ok(())
    }

    fn recover(&mut self, error: io::Error) -> io::Result<()> {
        if error.kind() == io::ErrorKind::Interrupted || self.cancel.load(Ordering::Acquire) {
            return Err(error);
        }
        if let Some(refused) = RangeRefused::from_io(&error) {
            tracing::error!(
                "ranged http host {} refused {} at {} of {} bytes, not retrying this url",
                self.uri.host().unwrap_or("unknown"),
                refused.status,
                refused.pos,
                refused.total
            );
            return Err(error);
        }
        self.failures += 1;
        if self.failures > MAX_CONSECUTIVE_READ_FAILURES {
            tracing::error!(
                "ranged http read at {} of {} bytes gave up after {} consecutive failures: {error}",
                self.pos,
                self.total,
                self.failures - 1
            );
            return Err(error);
        }
        tracing::warn!(
            "ranged http read failed at {} of {} bytes ({error}), retry {} of {}",
            self.pos,
            self.total,
            self.failures,
            MAX_CONSECUTIVE_READ_FAILURES
        );
        self.close_window();
        let pause = RETRY_PAUSE * self.failures;
        let resume = Instant::now() + pause;
        while Instant::now() < resume {
            if self.cancel.load(Ordering::Acquire) {
                return Err(io::Error::new(io::ErrorKind::Interrupted, "cancelled"));
            }
            std::thread::sleep(CANCEL_POLL.min(pause));
        }
        Ok(())
    }
}

impl Seek for RangedHttp {
    fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
        let target = match to {
            SeekFrom::Start(p) => Some(p),
            SeekFrom::Current(d) => self.pos.checked_add_signed(d),
            SeekFrom::End(d) => Some(self.total)
                .filter(|total| *total != LENGTH_UNKNOWN)
                .and_then(|total| total.checked_add_signed(d)),
        }
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "seek before the start"))?;
        if self.in_order && self.window.is_some() && target >= self.pos {
            self.skip += target - self.pos;
            self.pos = target;
        } else if target != self.pos {
            self.skip = 0;
            self.chunk = Bytes::new();
            self.close_window();
            self.pos = target;
        }
        Ok(self.pos)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn serve_whole(body: Vec<u8>, sized: bool) -> u16 {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            for mut socket in listener.incoming().flatten() {
                let body = body.clone();
                std::thread::spawn(move || {
                    let _ = std::io::Read::read(&mut socket, &mut [0; 4096]);
                    let length = if sized {
                        format!("Content-Length: {}\r\n", body.len())
                    } else {
                        String::new()
                    };
                    let head = format!("HTTP/1.1 200 OK\r\n{length}Connection: close\r\n\r\n");
                    let _ = std::io::Write::write_all(&mut socket, head.as_bytes());
                    let _ = std::io::Write::write_all(&mut socket, &body);
                });
            }
        });
        port
    }

    #[test]
    fn a_server_that_ignores_range_still_seeks_both_ways() {
        let body: Vec<u8> = (0..200_000u32).map(|i| (i % 251) as u8).collect();
        for sized in [true, false] {
            let port = serve_whole(body.clone(), sized);
            let mut reader = RangedHttp::open_in_order(
                &format!("http://127.0.0.1:{port}/a"),
                Duration::from_secs(5),
                Arc::new(AtomicBool::new(false)),
            )
            .unwrap();
            for at in [0, 150_000, 10, 199_990, 0] {
                reader.seek(SeekFrom::Start(at)).unwrap();
                let mut got = [0; 10];
                reader.read_exact(&mut got).unwrap();
                assert_eq!(
                    Some(&got[..]),
                    body.get(at as usize..at as usize + 10),
                    "sized {sized} at {at}"
                );
            }
            let mut rest = Vec::new();
            reader.read_to_end(&mut rest).unwrap();
            assert_eq!(rest.len(), body.len() - 10, "sized {sized}");
        }
    }

    const FIRST: u64 = 32 * 1024;

    fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    #[test]
    fn the_window_doubles_while_the_first_byte_stays_quick() {
        let mut plan = WindowPlan::new(FIRST);
        assert_eq!(plan.window(0), FIRST);
        plan.record(FIRST, ms(75), ms(100));
        assert_eq!(plan.window(0), FIRST * 4);
        plan.record(FIRST * 4, ms(70), ms(110));
        assert_eq!(plan.window(0), FIRST * 16);
        assert_eq!(plan.ceiling(), None);
    }

    #[test]
    fn a_window_that_waits_longer_than_the_last_whole_download_becomes_the_ceiling() {
        let mut plan = WindowPlan::new(FIRST);
        plan.record(FIRST, ms(75), ms(100));
        plan.record(FIRST * 4, ms(72), ms(120));
        plan.record(FIRST * 16, ms(830), ms(900));
        assert_eq!(plan.ceiling(), Some(FIRST * 4));
        assert_eq!(plan.window(0), FIRST * 4);
        plan.record(FIRST * 4, ms(70), ms(120));
        assert_eq!(plan.window(0), FIRST * 4);
    }

    #[test]
    fn a_slow_first_request_on_a_low_latency_link_does_not_pin_the_window_at_its_first_size() {
        let us = Duration::from_micros;
        let mut plan = WindowPlan::new(FIRST);
        let seen_on_the_tv = [
            (FIRST, us(38_956), us(39_144)),
            (2_247, us(22_408), us(22_507)),
            (FIRST, us(54_202), us(60_059)),
            (FIRST, us(6_765), us(9_800)),
            (FIRST, us(6_614), us(10_467)),
            (FIRST, us(6_331), us(12_214)),
            (5_175, us(6_200), us(6_325)),
            (FIRST, us(6_573), us(9_533)),
        ];
        for (window, first_byte, total) in seen_on_the_tv {
            plan.record(window, first_byte, total);
        }
        let mut window = plan.window(FIRST);
        for _ in 0..6 {
            let download = us(3_000 * window / FIRST);
            plan.record(window, us(7_000), us(7_000) + download);
            window = plan.window(FIRST);
        }
        assert!(
            window >= FIRST * 16,
            "after 14 windows on a 7 ms link the window is still {window} bytes: each one pays a round trip"
        );
    }

    #[test]
    fn every_link_shape_reaches_a_window_that_amortizes_its_round_trip_and_stays_there() {
        let us = Duration::from_micros;
        let mut stuck = Vec::new();
        for latency_us in [500u64, 2_000, 7_000, 30_000, 120_000, 400_000] {
            for mbit in [1u64, 8, 25, 48, 200, 1_000, 10_000] {
                for slow_open in [false, true] {
                    let bytes_per_sec = mbit * 125_000;
                    let mut plan = WindowPlan::new(FIRST);
                    if slow_open {
                        plan.record(FIRST, us(latency_us * 6), us(latency_us * 6 + 500));
                        plan.record_cut_short(us(latency_us * 3));
                    }
                    let mut sizes = Vec::new();
                    for _ in 0..40 {
                        let window = plan.window(FIRST);
                        let download = us(window * 1_000_000 / bytes_per_sec);
                        plan.record(window, us(latency_us), us(latency_us) + download);
                        sizes.push(window);
                    }
                    let last = *sizes.last().unwrap();
                    let download_us = last * 1_000_000 / bytes_per_sec;
                    let amortized = download_us >= latency_us * 2;
                    let settled = sizes[30..].iter().all(|w| *w == last);
                    if !amortized || !settled {
                        stuck.push(format!(
                            "{latency_us} us, {mbit} Mbit/s, slow open {slow_open}: window {last}, download {download_us} us, tail {:?}",
                            &sizes[34..]
                        ));
                    }
                }
            }
        }
        assert!(stuck.is_empty(), "{stuck:#?}");
    }

    #[test]
    fn a_ceiling_from_one_stall_is_tried_again_after_a_run_of_good_windows() {
        let mut plan = WindowPlan::new(FIRST);
        plan.record(FIRST, ms(75), ms(100));
        plan.record(FIRST * 4, ms(72), ms(120));
        plan.record(FIRST * 16, ms(830), ms(900));
        assert_eq!(plan.ceiling(), Some(FIRST * 4));
        for _ in 0..CEILING_RETRY_WINDOWS - 1 {
            plan.record(FIRST * 4, ms(72), ms(120));
            assert_eq!(plan.window(0), FIRST * 4);
        }
        plan.record(FIRST * 4, ms(72), ms(120));
        assert_eq!(plan.ceiling(), None);
        assert_eq!(plan.window(0), FIRST * 16);
    }

    #[test]
    fn a_read_larger_than_the_ceiling_still_gets_its_bytes() {
        let mut plan = WindowPlan::new(FIRST);
        plan.record(FIRST, ms(75), ms(100));
        plan.record(FIRST * 4, ms(900), ms(950));
        assert_eq!(plan.ceiling(), Some(FIRST));
        assert_eq!(plan.window(FIRST * 3), FIRST * 3);
    }

    fn serve_ranges(body: Vec<u8>, cut_requests: Vec<usize>) -> u16 {
        use std::io::Write;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let port = listener.local_addr().expect("addr").port();
        std::thread::spawn(move || {
            let mut count = 0usize;
            for stream in listener.incoming() {
                let Ok(mut socket) = stream else { continue };
                let mut request = Vec::new();
                let mut byte = [0u8; 1];
                while !request.ends_with(b"\r\n\r\n") {
                    if socket.read(&mut byte).unwrap_or(0) == 0 {
                        break;
                    }
                    request.push(byte[0]);
                }
                let text = String::from_utf8_lossy(&request).to_string();
                let Some(range) = text.lines().find_map(|l| {
                    l.to_ascii_lowercase()
                        .strip_prefix("range: bytes=")
                        .map(str::to_string)
                }) else {
                    continue;
                };
                let (a, b) = range.split_once('-').unwrap_or(("0", "0"));
                let first: usize = a.trim().parse().unwrap_or(0);
                let last: usize = b.trim().parse().unwrap_or(0).min(body.len() - 1);
                let slice = &body[first..=last];
                let head = format!(
                    "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {first}-{last}/{}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len(),
                    slice.len()
                );
                count += 1;
                let _ = socket.write_all(head.as_bytes());
                if cut_requests.contains(&count) {
                    let _ = socket.write_all(&slice[..slice.len() / 2]);
                } else {
                    let _ = socket.write_all(slice);
                }
            }
        });
        port
    }

    #[test]
    fn a_connection_cut_mid_window_does_not_end_the_read() {
        let body: Vec<u8> = (0..900_000u32).map(|i| (i % 251) as u8).collect();
        let port = serve_ranges(body.clone(), vec![4, 6, 7]);
        let mut reader = RangedHttp::open(
            &format!("http://127.0.0.1:{port}/a.mp3"),
            Duration::from_secs(5),
            Arc::new(AtomicBool::new(false)),
        )
        .expect("open");
        let mut got = Vec::new();
        reader.read_to_end(&mut got).expect("read to the end");
        assert_eq!(got.len(), body.len());
        assert!(got == body);
    }

    #[test]
    fn a_connection_that_always_fails_ends_the_read_with_an_error() {
        let body: Vec<u8> = vec![7; 900_000];
        let port = serve_ranges(body, (2..200).collect());
        let mut reader = RangedHttp::open(
            &format!("http://127.0.0.1:{port}/a.mp3"),
            Duration::from_secs(5),
            Arc::new(AtomicBool::new(false)),
        )
        .expect("open");
        let mut got = Vec::new();
        assert!(reader.read_to_end(&mut got).is_err());
    }

    fn serve_until(
        body: Vec<u8>,
        serve_below: usize,
        refusal: u16,
    ) -> (u16, Arc<std::sync::atomic::AtomicUsize>) {
        use std::io::Write;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let port = listener.local_addr().expect("addr").port();
        let refused = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = Arc::clone(&refused);
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut socket) = stream else { continue };
                let mut request = Vec::new();
                let mut byte = [0u8; 1];
                while !request.ends_with(b"\r\n\r\n") {
                    if socket.read(&mut byte).unwrap_or(0) == 0 {
                        break;
                    }
                    request.push(byte[0]);
                }
                let text = String::from_utf8_lossy(&request).to_string();
                let Some(range) = text.lines().find_map(|l| {
                    l.to_ascii_lowercase()
                        .strip_prefix("range: bytes=")
                        .map(str::to_string)
                }) else {
                    continue;
                };
                let (a, b) = range.split_once('-').unwrap_or(("0", "0"));
                let first: usize = a.trim().parse().unwrap_or(0);
                let last: usize = b.trim().parse().unwrap_or(0).min(body.len() - 1);
                if first >= serve_below {
                    counter.fetch_add(1, Ordering::SeqCst);
                    let head = format!(
                        "HTTP/1.1 {refusal} Refused\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    );
                    let _ = socket.write_all(head.as_bytes());
                    continue;
                }
                let slice = &body[first..=last];
                let head = format!(
                    "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {first}-{last}/{}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len(),
                    slice.len()
                );
                let _ = socket.write_all(head.as_bytes());
                let _ = socket.write_all(slice);
            }
        });
        (port, refused)
    }

    fn open_local(port: u16, query: &str) -> RangedHttp {
        RangedHttp::open(
            &format!("http://127.0.0.1:{port}/a.mp3{query}"),
            Duration::from_secs(5),
            Arc::new(AtomicBool::new(false)),
        )
        .expect("open")
    }

    static REFUSAL_LOG: std::sync::Mutex<()> = std::sync::Mutex::new(());

    #[test]
    fn a_refused_range_after_bytes_were_read_is_reported_and_not_retried() {
        let _serial = REFUSAL_LOG.lock().unwrap_or_else(|e| e.into_inner());
        for status in [401u16, 403, 410] {
            let body: Vec<u8> = (0..900_000u32).map(|i| (i % 251) as u8).collect();
            let (port, refusals) = serve_until(body, 100_000, status);
            let mut reader = open_local(port, "");
            let mut got = Vec::new();
            let error = reader.read_to_end(&mut got).expect_err("read must fail");
            let refused = RangeRefused::from_io(&error).expect("typed refusal");
            assert_eq!(refused.status, status);
            assert_eq!(refused.pos, got.len() as u64);
            assert!(refused.pos >= 100_000);
            assert_eq!(refused.total, 900_000);
            assert!(error.to_string().contains(&status.to_string()));
            assert_eq!(refusals.load(Ordering::SeqCst), 1);
        }
    }

    #[test]
    fn a_refused_range_log_line_has_no_query_string() {
        let _serial = REFUSAL_LOG.lock().unwrap_or_else(|e| e.into_inner());
        #[derive(Clone, Default)]
        struct Sink(Arc<std::sync::Mutex<Vec<u8>>>);
        impl io::Write for Sink {
            fn write(&mut self, data: &[u8]) -> io::Result<usize> {
                if let Ok(mut buf) = self.0.lock() {
                    buf.extend_from_slice(data);
                }
                Ok(data.len())
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for Sink {
            type Writer = Sink;
            fn make_writer(&'a self) -> Sink {
                self.clone()
            }
        }
        let sink = Sink::default();
        let subscriber = tracing_subscriber::fmt()
            .with_writer(sink.clone())
            .with_ansi(false)
            .finish();
        let body: Vec<u8> = vec![3; 900_000];
        let (port, _) = serve_until(body, 100_000, 403);
        tracing::subscriber::with_default(subscriber, || {
            tracing::callsite::rebuild_interest_cache();
            let mut reader = open_local(port, "?sig=SECRETVALUE&expire=1");
            let mut got = Vec::new();
            assert!(reader.read_to_end(&mut got).is_err());
        });
        let logged = String::from_utf8_lossy(&sink.0.lock().expect("log")).to_string();
        assert!(logged.contains("refused 403"), "{logged}");
        assert!(logged.contains("127.0.0.1"), "{logged}");
        assert!(!logged.contains("SECRETVALUE"), "{logged}");
        assert!(!logged.contains("sig="), "{logged}");
        assert!(!logged.contains('?'), "{logged}");
    }

    #[test]
    fn content_range_headers_parse() {
        assert_eq!(
            parse_content_range("bytes 0-32767/271651470"),
            Some((0, 32767, 271651470))
        );
        assert_eq!(parse_content_range("bytes 0-9/*"), None);
        assert_eq!(parse_content_range("items 0-9/10"), None);
    }
}
