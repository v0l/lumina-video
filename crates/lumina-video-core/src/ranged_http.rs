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

const CANCEL_POLL: Duration = Duration::from_millis(100);

#[derive(Debug)]
pub enum RangedOpenError {
    Unsupported(String),
    Failed(String),
}

pub const WINDOW_GROWTH: u64 = 4;

const AMORTIZED_FIRST_BYTE_RATIO: u32 = 8;

#[derive(Debug, Clone)]
pub struct WindowPlan {
    next: u64,
    ceiling: Option<u64>,
    best_latency: Option<Duration>,
    last: Option<(u64, Duration)>,
    settled: bool,
}

impl WindowPlan {
    pub fn new(first: u64) -> Self {
        Self {
            next: first.max(1),
            ceiling: None,
            best_latency: None,
            last: None,
            settled: false,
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

    pub fn record(&mut self, window: u64, first_byte: Duration, total: Duration) {
        let best = self.best_latency.map_or(first_byte, |b| b.min(first_byte));
        self.best_latency = Some(best);
        let stalled = self.last.is_some_and(|(_, previous_total)| {
            first_byte > best * 2 && first_byte > previous_total
        });
        if stalled {
            self.settled = true;
            if self.ceiling.is_none() {
                self.ceiling = self.last.map(|(w, _)| w);
            }
            self.next = self.ceiling.unwrap_or(window);
        } else {
            self.last = Some((window, total));
            self.settled = self.settled || total >= first_byte * AMORTIZED_FIRST_BYTE_RATIO;
            self.next = if self.settled {
                window
            } else {
                window.saturating_mul(WINDOW_GROWTH)
            };
        }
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
    pos: u64,
    window: Option<Window>,
    chunk: Bytes,
    plan: WindowPlan,
    read_timeout: Duration,
    cancel: Arc<AtomicBool>,
    requests: u64,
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

impl RangedHttp {
    pub fn open(
        url: &str,
        read_timeout: Duration,
        cancel: Arc<AtomicBool>,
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
            pos: 0,
            window: None,
            chunk: Bytes::new(),
            plan: WindowPlan::new(AVIO_BUFFER_BYTES as u64),
            read_timeout,
            cancel,
            requests: 0,
        };
        reader.open_first_window()?;
        Ok(reader)
    }

    pub fn total(&self) -> u64 {
        self.total
    }

    pub fn requests(&self) -> u64 {
        self.requests
    }

    fn request(&mut self, from: u64, wanted: u64) -> Result<hyper::Response<Incoming>, String> {
        let deadline = self.read_timeout;
        let range = Some((from, wanted));
        let client = &self.client;
        let uri = &mut self.uri;
        let cancel = &self.cancel;
        self.runtime.block_on(async {
            let send = send_following_redirects(client, uri, range);
            let cancelled = async {
                while !cancel.load(Ordering::Acquire) {
                    tokio::time::sleep(CANCEL_POLL).await;
                }
            };
            tokio::select! {
                sent = tokio::time::timeout(deadline, send) => sent
                    .map_err(|_| format!("request timed out after {deadline:?}"))?
                    .map_err(|e| e.to_string()),
                () = cancelled => Err("cancelled".to_string()),
            }
        })
    }

    fn open_first_window(&mut self) -> Result<(), RangedOpenError> {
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
                ))
            }
            (200, _) => {
                return Err(RangedOpenError::Unsupported(
                    "the server ignored the Range header".into(),
                ))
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

    fn open_window_at(&mut self, from: u64) -> io::Result<()> {
        let needed = AVIO_BUFFER_BYTES as u64;
        let wanted = self.plan.window(needed).min(self.total - from);
        let opened = Instant::now();
        let res = self.request(from, wanted).map_err(io_error)?;
        let status = res.status().as_u16();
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
        let deadline = Instant::now() + self.read_timeout;
        let runtime = &self.runtime;
        loop {
            if self.cancel.load(Ordering::Acquire) {
                return Err(io::Error::new(io::ErrorKind::Interrupted, "cancelled"));
            }
            if Instant::now() > deadline {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    format!("no data for {:?}", self.read_timeout),
                ));
            }
            let polled = runtime
                .block_on(async { tokio::time::timeout(CANCEL_POLL, window.body.frame()).await });
            match polled {
                Err(_) => continue,
                Ok(None) => return Ok(None),
                Ok(Some(Err(e))) => return Err(io_error(e.to_string())),
                Ok(Some(Ok(frame))) => {
                    if window.first_byte.is_none() {
                        window.first_byte = Some(window.opened.elapsed());
                    }
                    if let Ok(data) = frame.into_data() {
                        if !data.is_empty() {
                            return Ok(Some(data));
                        }
                    }
                }
            }
        }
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
                self.plan.record(window.requested, first_byte, first_byte);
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
            if !self.chunk.is_empty() {
                let n = self.chunk.len().min(buf.len());
                let Some(head) = buf.get_mut(..n) else {
                    return Ok(0);
                };
                head.copy_from_slice(&self.chunk.split_to(n));
                self.pos += n as u64;
                return Ok(n);
            }
            if self.window.as_ref().is_some_and(|w| self.pos >= w.ends_at) {
                self.finish_window();
            }
            if self.window.is_none() {
                self.open_window_at(self.pos)?;
            }
            match self.next_chunk()? {
                Some(chunk) => self.chunk = chunk,
                None => {
                    let ended_early = self.window.as_ref().is_some_and(|w| self.pos < w.ends_at);
                    self.window = None;
                    if ended_early {
                        return Err(io_error("the connection closed before the range ended"));
                    }
                }
            }
        }
    }
}

impl Seek for RangedHttp {
    fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
        let target = match to {
            SeekFrom::Start(p) => Some(p),
            SeekFrom::Current(d) => self.pos.checked_add_signed(d),
            SeekFrom::End(d) => self.total.checked_add_signed(d),
        }
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "seek before the start"))?;
        if target != self.pos {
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
    fn a_read_larger_than_the_ceiling_still_gets_its_bytes() {
        let mut plan = WindowPlan::new(FIRST);
        plan.record(FIRST, ms(75), ms(100));
        plan.record(FIRST * 4, ms(900), ms(950));
        assert_eq!(plan.ceiling(), Some(FIRST));
        assert_eq!(plan.window(FIRST * 3), FIRST * 3);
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
