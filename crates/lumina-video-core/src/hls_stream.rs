use std::collections::VecDeque;
use std::io::{self, Read};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use base64::Engine;
use hyper::body::{Bytes, Incoming};
use hyper::Uri;

use crate::hls_playlist::{
    parse, Init, MasterPlaylist, MediaPlaylist, Playlist, Rendition, Segment, VariantEntry,
};
use crate::media_info::{
    finish_variants, is_adaptive_url, redact_credentials, HlsCounters, SegmentSample, Variant,
    VariantControl,
};
use crate::network::{https_client, HttpClient, MAX_BODY_BYTES};
use crate::packet_player::{stall_bound, PLAYLIST_PUBLISH_LATEST_TARGETS};
use crate::ranged_http::{
    data_within, request_within, CANCEL_POLL, MAX_CONSECUTIVE_READ_FAILURES, RETRY_PAUSE,
};

const JOIN_SEGMENTS_FROM_EDGE: usize = 3;
const OPEN_END: u64 = i64::MAX as u64;

pub enum Route {
    Lumina(Box<HlsSession>, Vec<(HlsSession, Rendition)>),
    Ffmpeg(String),
}

struct Http {
    runtime: tokio::runtime::Runtime,
    client: HttpClient,
    deadline: Duration,
    open_by: Option<(Instant, Duration)>,
    cancel: Arc<AtomicBool>,
    counters: HlsCounters,
}

impl Http {
    fn new(
        deadline: Duration,
        open_by: (Instant, Duration),
        cancel: Arc<AtomicBool>,
        counters: HlsCounters,
    ) -> Result<Http, String> {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|e| e.to_string())?;
        Ok(Http {
            runtime,
            client: https_client().map_err(|e| e.to_string())?,
            deadline,
            open_by: Some(open_by),
            cancel,
            counters,
        })
    }

    fn cancelled(&self) -> bool {
        self.cancel.load(Ordering::Acquire)
    }

    fn within(&self) -> io::Result<Duration> {
        let Some((by, budget)) = self.open_by else {
            return Ok(self.deadline);
        };
        let left = by.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                format!("the open did not finish within {budget:?}"),
            ));
        }
        Ok(left.min(self.deadline))
    }

    fn pause(&self, how_long: Duration) -> io::Result<()> {
        let until = Instant::now() + how_long;
        loop {
            if self.cancelled() {
                return Err(io::Error::new(io::ErrorKind::Interrupted, "cancelled"));
            }
            let allowed = self.within()?;
            let left = until.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Ok(());
            }
            std::thread::sleep(left.min(CANCEL_POLL).min(allowed));
        }
    }
}

struct Transfer {
    label: String,
    url: String,
    range: Option<(u64, u64)>,
    media: bool,
    sequence: Option<u64>,
    body: Option<Incoming>,
    received: u64,
    skip: u64,
    restarted: bool,
    failures: u32,
    started: Instant,
    waited: Duration,
    length: Duration,
}

impl Transfer {
    fn new(label: String, url: String, range: Option<(u64, u64)>, media: bool) -> Transfer {
        Transfer {
            label,
            url,
            range,
            media,
            sequence: None,
            body: None,
            received: 0,
            skip: 0,
            restarted: false,
            failures: 0,
            started: Instant::now(),
            waited: Duration::ZERO,
            length: Duration::ZERO,
        }
    }

    fn request(&mut self, http: &Http) -> io::Result<()> {
        let mut uri: Uri = self
            .url
            .parse()
            .map_err(|_| io::Error::other("not a valid address"))?;
        let range = match self.range {
            Some((offset, len)) => Some((
                offset.saturating_add(self.received),
                len.saturating_sub(self.received),
            )),
            None => (self.received > 0).then(|| (self.received, OPEN_END - self.received)),
        };
        let response = request_within(
            &http.runtime,
            &http.client,
            &mut uri,
            range,
            http.within()?,
            &http.cancel,
        )?;
        let status = response.status().as_u16();
        self.skip = match (status, range) {
            (206, Some(_)) => 0,
            (200, Some((from, _))) => from,
            (200, None) => 0,
            _ => return Err(io::Error::other(format!("HTTP status {status}"))),
        };
        self.url = uri.to_string();
        self.body = Some(response.into_body());
        Ok(())
    }

    fn chunk(&mut self, http: &Http) -> io::Result<Option<Bytes>> {
        let Some(body) = self.body.as_mut() else {
            self.request(http)?;
            return self.chunk(http);
        };
        loop {
            let left = self.range.map(|(_, len)| len - self.received);
            if left == Some(0) {
                return Ok(None);
            }
            let Some(mut data) = data_within(&http.runtime, body, http.within()?, &http.cancel)?
            else {
                return match left {
                    Some(left) => Err(io::Error::other(format!("{left} bytes short"))),
                    None => Ok(None),
                };
            };
            let skipped = (data.len() as u64).min(self.skip);
            let _ = data.split_to(skipped as usize);
            self.skip -= skipped;
            if let Some(left) = left {
                data.truncate(left.min(data.len() as u64) as usize);
            }
            if !data.is_empty() {
                return Ok(Some(data));
            }
        }
    }

    fn next(&mut self, http: &Http) -> io::Result<Option<Bytes>> {
        loop {
            let asked = Instant::now();
            let got = self.chunk(http);
            self.waited += asked.elapsed();
            let error = match got {
                Ok(Some(data)) => {
                    self.received += data.len() as u64;
                    self.failures = 0;
                    if self.media {
                        http.counters.update(|r| r.bytes += data.len() as u64);
                    }
                    return Ok(Some(data));
                }
                Ok(None) => return Ok(None),
                Err(error) => error,
            };
            if error.kind() == io::ErrorKind::Interrupted {
                return Err(error);
            }
            if error.kind() == io::ErrorKind::TimedOut {
                http.counters.update(|r| r.stalls += 1);
            }
            http.within()?;
            self.body = None;
            if !self.media {
                self.received = 0;
                self.restarted = true;
            }
            self.failures += 1;
            if self.failures >= MAX_CONSECUTIVE_READ_FAILURES {
                return Err(error);
            }
            http.counters.update(|r| r.retries += 1);
            tracing::warn!(
                "hls {} failed after {} bytes, asking again: {error}",
                self.label,
                self.received
            );
            http.pause(RETRY_PAUSE)?;
        }
    }

    fn whole(mut self, http: &Http) -> io::Result<(String, Vec<u8>)> {
        let mut out = Vec::new();
        while let Some(data) = self.next(http)? {
            if std::mem::take(&mut self.restarted) {
                out.clear();
            }
            if out.len() + data.len() > MAX_BODY_BYTES {
                return Err(io::Error::other(format!(
                    "larger than {MAX_BODY_BYTES} bytes"
                )));
            }
            out.extend_from_slice(&data);
        }
        Ok((self.url, out))
    }
}

fn without_query(url: &str) -> String {
    redact_credentials(url.split(['?', '#']).next().unwrap_or(url))
}

fn fetch_playlist(http: &Http, url: &str) -> Result<Playlist, String> {
    let (final_url, body) = match url
        .strip_prefix("data:")
        .and_then(|rest| rest.split_once(";base64,"))
    {
        Some((_, encoded)) => {
            let encoded = encoded.split('#').next().unwrap_or(encoded);
            let body = base64::engine::general_purpose::STANDARD
                .decode(encoded)
                .map_err(|e| format!("the kept master cannot be read: {e}"))?;
            ("http://localhost/".to_string(), body)
        }
        None => {
            let got = Transfer::new("playlist".into(), url.to_string(), None, false)
                .whole(http)
                .map_err(|e| format!("playlist {}: {e}", without_query(url)))?;
            http.counters.update(|r| r.playlists += 1);
            got
        }
    };
    parse(&final_url, &body).map_err(|e| format!("playlist {}: {e}", without_query(url)))
}

struct Period {
    number: u64,
    init: Option<Init>,
    segments: u64,
    skipped: bool,
    restarted: bool,
}

pub struct HlsSession {
    http: Http,
    url: String,
    playlist: MediaPlaylist,
    live: bool,
    next: u64,
    fetched_at: Instant,
    changed: bool,
    advanced_at: Instant,
    stalled: bool,
    period: Option<Period>,
    held: Option<Segment>,
    queue: VecDeque<Transfer>,
    current: Option<Transfer>,
    chunk: Bytes,
    lost_in_a_row: u32,
    failure: Option<String>,
    control: Option<VariantControl>,
    switched: Option<usize>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PeriodStart {
    pub at: Duration,
    pub variant: Option<usize>,
    pub same_timeline: bool,
}

pub fn handles(url: &str) -> bool {
    if url.starts_with("data:") {
        return url.ends_with("#.m3u8");
    }
    let path = url.split(['?', '#']).next().unwrap_or("");
    (url.starts_with("http://") || url.starts_with("https://"))
        && is_adaptive_url(url)
        && !path.to_ascii_lowercase().ends_with(".mpd")
}

fn variants_of(master: &MasterPlaylist) -> Vec<Variant> {
    let pictured = master.variants.iter().any(|v| v.height.is_some());
    let entry = |v: &VariantEntry| Variant {
        index: 0,
        bitrate: v.bandwidth,
        width: v.width,
        height: v.height,
        codecs: v.codecs.clone(),
        uri: Some(v.uri.clone()),
    };
    finish_variants(
        master
            .variants
            .iter()
            .filter(|v| !pictured || v.height.is_some())
            .map(entry)
            .collect(),
    )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Opening {
    Best,
    Cheapest,
}

fn opening_variant(variants: &[Variant], opening: Opening) -> usize {
    let by_rate = variants.iter().enumerate().map(|(i, v)| (v.bitrate, i));
    match opening {
        Opening::Best => by_rate.rev().max_by_key(|(rate, _)| *rate),
        Opening::Cheapest => by_rate.min_by_key(|(rate, _)| *rate),
    }
    .map_or(0, |(_, i)| i)
}

fn join_sequence(playlist: &MediaPlaylist) -> u64 {
    let from = playlist
        .segments
        .len()
        .saturating_sub(JOIN_SEGMENTS_FROM_EDGE);
    playlist.segments.get(from).map_or(0, |s| s.sequence)
}

fn encryption(playlist: &MediaPlaylist) -> Option<String> {
    let method = playlist.segments.iter().find_map(|s| s.key.as_deref())?;
    Some(format!("encrypted with {method}"))
}

fn media_playlist_of(http: &Http, url: &str) -> Result<MediaPlaylist, String> {
    match fetch_playlist(http, url)? {
        Playlist::Media(playlist) => Ok(playlist),
        Playlist::Master(_) => Err("the variant of the master is another master".to_string()),
    }
}

fn start_session(
    http: Http,
    url: String,
    playlist: MediaPlaylist,
    control: Option<VariantControl>,
) -> Result<HlsSession, String> {
    let live = !playlist.ended;
    if !live && playlist.segments.is_empty() {
        return Err("the playlist has no segments".to_string());
    }
    let next = if live {
        join_sequence(&playlist)
    } else {
        playlist.segments.first().map_or(0, |s| s.sequence)
    };
    http.counters.update(|r| r.fetched_by_lumina = true);
    tracing::info!(
        "hls {}: lumina fetches {}, {} segments listed, target {:?}, starting at segment {next}",
        if live { "live" } else { "vod" },
        without_query(&url),
        playlist.segments.len(),
        playlist.target
    );
    Ok(HlsSession {
        http,
        url,
        playlist,
        live,
        next,
        fetched_at: Instant::now(),
        changed: true,
        advanced_at: Instant::now(),
        stalled: false,
        period: None,
        held: None,
        queue: VecDeque::new(),
        current: None,
        chunk: Bytes::new(),
        lost_in_a_row: 0,
        failure: None,
        control,
        switched: None,
    })
}

pub fn route(
    url: &str,
    opening: Opening,
    deadline: Duration,
    open_within: Duration,
    cancel: Arc<AtomicBool>,
    counters: HlsCounters,
) -> Result<Route, String> {
    let open_by = (Instant::now() + open_within, open_within);
    let http = Http::new(deadline, open_by, Arc::clone(&cancel), counters.clone())?;
    let mut url = url.to_string();
    let mut playlist = fetch_playlist(&http, &url)?;
    let mut variants = Vec::new();
    let mut variant = 0;
    let mut renditions = Vec::new();
    if let Playlist::Master(master) = &playlist {
        if master.variants.is_empty() {
            return Err("the master playlist lists no variants".to_string());
        }
        renditions = master.audio_renditions();
        variants = variants_of(master);
        variant = opening_variant(&variants, opening);
        url = variants
            .get(variant)
            .and_then(|v| v.uri.clone())
            .unwrap_or_default();
        playlist = fetch_playlist(&http, &url)?;
    }
    let Playlist::Media(playlist) = playlist else {
        return Err("the variant of the master is another master".to_string());
    };
    if let Some(why) = encryption(&playlist) {
        return Ok(Route::Ffmpeg(why));
    }
    let mut audio = Vec::new();
    for rendition in renditions {
        let http = Http::new(deadline, open_by, Arc::clone(&cancel), counters.clone())?;
        let playlist = media_playlist_of(&http, &rendition.uri)?;
        if let Some(why) = encryption(&playlist) {
            return Ok(Route::Ffmpeg(why));
        }
        let session = start_session(http, rendition.uri.clone(), playlist, None)?;
        audio.push((session, rendition));
    }
    let control =
        (variants.len() > 1).then(|| VariantControl::new(variants, variant, playlist.target));
    let session = start_session(http, url, playlist, control)?;
    Ok(Route::Lumina(Box::new(session), audio))
}

impl HlsSession {
    pub fn is_live(&self) -> bool {
        self.live
    }

    pub fn period_ended(&self) -> bool {
        self.held.is_some()
    }

    pub fn limit(&mut self, budget: Duration) {
        self.http.open_by = Some((Instant::now() + budget, budget));
    }

    pub fn opened(&mut self) -> Result<(), String> {
        if let (Some(why), Err(late)) = (&self.failure, self.http.within()) {
            return Err(format!("{late}: {why}"));
        }
        self.http.open_by = None;
        Ok(())
    }

    pub fn failure(&self) -> Option<&str> {
        self.failure.as_deref()
    }

    pub fn control(&self) -> Option<VariantControl> {
        self.control.clone()
    }

    fn switch_if_wanted(&mut self) {
        let Some(control) = self.control.clone() else {
            return;
        };
        let Some(index) = control.wanted() else {
            return;
        };
        let fresh = control
            .uri(index)
            .ok_or_else(|| format!("no variant {index}"))
            .and_then(|url| match fetch_playlist(&self.http, &url)? {
                Playlist::Media(playlist) if !playlist.segments.is_empty() => Ok((url, playlist)),
                Playlist::Media(_) => Err("the playlist has no segments".to_string()),
                Playlist::Master(_) => Err("the variant of the master is another master".into()),
            });
        match fresh {
            Err(why) => control.refuse(index, why),
            Ok((url, playlist)) => {
                tracing::info!(
                    "hls variant {} -> {index} at segment {}: {}",
                    control.fetching(),
                    self.next,
                    without_query(&url)
                );
                self.url = url;
                self.playlist = playlist;
                self.fetched_at = Instant::now();
                self.changed = true;
                self.switched = Some(index);
                control.switched(index);
                if self.live
                    && self
                        .playlist
                        .segments
                        .first()
                        .is_some_and(|s| s.sequence > self.next)
                {
                    self.skip_to(join_sequence(&self.playlist), "the variant starts later");
                }
            }
        }
    }

    pub fn duration(&self) -> Option<Duration> {
        (!self.live).then(|| self.playlist.segments.iter().map(|s| s.duration).sum())
    }

    fn index_of(&self, sequence: u64) -> Option<usize> {
        let first = self.playlist.segments.first()?.sequence;
        let index = usize::try_from(sequence.checked_sub(first)?).ok()?;
        (index < self.playlist.segments.len()).then_some(index)
    }

    fn time_of(&self, sequence: u64) -> Duration {
        self.playlist
            .segments
            .iter()
            .take_while(|s| s.sequence < sequence)
            .map(|s| s.duration)
            .sum()
    }

    pub fn seek(&mut self, to: Duration) {
        let mut ends = Duration::ZERO;
        let target = self
            .playlist
            .segments
            .iter()
            .find(|s| {
                ends += s.duration;
                ends > to
            })
            .or_else(|| self.playlist.segments.last());
        self.next = target.map_or(self.next, |s| s.sequence);
        self.period = None;
        self.held = None;
        self.queue.clear();
        self.current = None;
        self.chunk = Bytes::new();
        self.failure = None;
    }

    fn skip_to(&mut self, sequence: u64, why: &str) {
        let skipped = sequence.saturating_sub(self.next);
        self.http.counters.update(|r| r.skipped += skipped);
        tracing::warn!(
            "hls {why}: wanted segment {}, going on at {sequence}",
            self.next
        );
        self.next = sequence;
        if let Some(period) = self.period.as_mut() {
            period.skipped = true;
        }
    }

    fn give_up_after(&self) -> Duration {
        stall_bound(Some(self.playlist.target.as_secs_f64()))
            .map_or(self.http.deadline, |bound| bound.max(self.http.deadline))
    }

    fn note_quiet(&mut self) -> Result<(), String> {
        let quiet = self.advanced_at.elapsed();
        if quiet
            > self
                .playlist
                .target
                .mul_f64(PLAYLIST_PUBLISH_LATEST_TARGETS)
            && !self.stalled
        {
            self.stalled = true;
            self.http.counters.update(|r| r.stalls += 1);
            tracing::warn!(
                "hls stall: no new segment for {:.1} s, target {:?}",
                quiet.as_secs_f64(),
                self.playlist.target
            );
        }
        if quiet > self.give_up_after() {
            return Err(format!(
                "no new segment for {:.1} s, bound {:.1} s",
                quiet.as_secs_f64(),
                self.give_up_after().as_secs_f64()
            ));
        }
        Ok(())
    }

    fn reload(&mut self) -> Result<(), String> {
        let asked = Instant::now();
        let fetched = fetch_playlist(&self.http, &self.url);
        self.fetched_at = Instant::now();
        tracing::debug!("hls playlist read in {:?}", asked.elapsed());
        let fresh = match fetched {
            Ok(Playlist::Media(fresh)) => fresh,
            Ok(Playlist::Master(_)) => return Err("the playlist turned into a master".into()),
            Err(why) if self.http.cancelled() => return Err(why),
            Err(why) => {
                tracing::warn!("hls reload failed: {why}");
                self.changed = false;
                return self.note_quiet().map_err(|quiet| format!("{quiet}: {why}"));
            }
        };
        self.changed = fresh != self.playlist;
        let newest = |p: &MediaPlaylist| p.segments.last().map(|s| s.sequence);
        let advanced = newest(&fresh) > newest(&self.playlist);
        self.playlist = fresh;
        if advanced {
            if self.stalled {
                tracing::info!(
                    "hls segments are listed again after {:.1} s",
                    self.advanced_at.elapsed().as_secs_f64()
                );
            }
            self.advanced_at = Instant::now();
            self.stalled = false;
        }
        let listed = self.playlist.segments.len() as u64;
        if let Some(first) = self.playlist.segments.first().map(|s| s.sequence) {
            if first > self.next {
                let to = join_sequence(&self.playlist);
                self.skip_to(to, "fell behind the live window");
            } else if first.saturating_add(listed.saturating_mul(2)) < self.next {
                self.next = join_sequence(&self.playlist);
                if let Some(period) = self.period.as_mut() {
                    period.restarted = true;
                }
                tracing::warn!("hls media sequence went back, rejoining at {}", self.next);
            }
        }
        if !advanced && !self.playlist.ended {
            self.note_quiet()?;
        }
        Ok(())
    }

    fn next_segment(&mut self) -> Result<Option<Segment>, String> {
        loop {
            if self.http.cancelled() {
                return Err("cancelled".to_string());
            }
            self.http.within().map_err(|e| e.to_string())?;
            if let Some(segment) = self
                .index_of(self.next)
                .and_then(|i| self.playlist.segments.get(i))
            {
                return Ok(Some(segment.clone()));
            }
            if self.playlist.ended {
                return Ok(None);
            }
            let interval = if self.changed {
                self.playlist.target
            } else {
                self.playlist.target / 2
            };
            self.http
                .pause(interval.saturating_sub(self.fetched_at.elapsed()))
                .map_err(|e| e.to_string())?;
            self.reload()?;
        }
    }

    fn take(&mut self, segment: Segment) -> Result<(), String> {
        if let Some(method) = &segment.key {
            return Err(format!(
                "segment {} is encrypted with {method}, which lumina does not fetch",
                segment.sequence
            ));
        }
        if let Some(period) = self.period.as_mut() {
            period.segments += 1;
            period.number = segment.period;
            period.skipped = false;
        }
        self.next = segment.sequence + 1;
        let mut transfer = Transfer::new(
            format!("segment {}", segment.sequence),
            segment.uri,
            segment.range,
            true,
        );
        transfer.sequence = Some(segment.sequence);
        transfer.length = segment.duration;
        self.queue.push_back(transfer);
        Ok(())
    }

    fn starts_another_period(&self, segment: &Segment) -> bool {
        self.period.as_ref().is_some_and(|p| {
            self.switched.is_some()
                || segment.init != p.init
                || p.restarted
                || (segment.discontinuity && p.segments > 0)
                || (p.skipped && segment.period != p.number)
        })
    }

    pub fn begin_period(&mut self) -> Result<Option<PeriodStart>, String> {
        let segment = match self.held.take() {
            Some(segment) => segment,
            None => {
                self.switch_if_wanted();
                match self.next_segment()? {
                    Some(segment) => segment,
                    None => return Ok(None),
                }
            }
        };
        let variant = self.switched.take();
        let same_timeline = variant.is_some()
            && self
                .period
                .as_ref()
                .is_some_and(|p| p.number == segment.period && !p.restarted && !p.skipped);
        if self.period.is_some() && !same_timeline {
            self.http.counters.update(|r| r.discontinuities += 1);
            tracing::info!("hls new timeline at segment {}", segment.sequence);
        }
        self.period = Some(Period {
            number: segment.period,
            init: segment.init.clone(),
            segments: 0,
            skipped: false,
            restarted: false,
        });
        self.queue.clear();
        self.current = None;
        self.chunk = Bytes::new();
        if let Some(init) = segment.init.clone() {
            self.queue.push_back(Transfer::new(
                format!("init segment of {}", segment.sequence),
                init.uri,
                init.range,
                true,
            ));
        }
        let at = self.time_of(segment.sequence);
        self.take(segment)?;
        Ok(Some(PeriodStart {
            at,
            variant,
            same_timeline,
        }))
    }

    fn transfer_failed(&mut self, transfer: Transfer, error: io::Error) -> Result<(), String> {
        let why = format!("{}: {error}", transfer.label);
        if !self.live
            || self.http.cancelled()
            || self.http.within().is_err()
            || transfer.sequence.is_none()
        {
            return Err(why);
        }
        self.lost_in_a_row += 1;
        if self.lost_in_a_row >= MAX_CONSECUTIVE_READ_FAILURES {
            return Err(why);
        }
        self.http.counters.update(|r| r.skipped += 1);
        if let Some(period) = self.period.as_mut() {
            period.skipped = true;
            period.restarted |= transfer.received > 0;
        }
        tracing::warn!("hls {why}, left out of the live stream");
        self.reload()
    }

    fn fill(&mut self) -> Result<bool, String> {
        if let Some(mut transfer) = self.current.take() {
            match transfer.next(&self.http) {
                Ok(Some(data)) => {
                    self.chunk = data;
                    self.current = Some(transfer);
                }
                Ok(None) => {
                    if transfer.sequence.is_some() {
                        self.lost_in_a_row = 0;
                        self.http.counters.update(|r| r.segments += 1);
                        if let Some(control) = &self.control {
                            control.add_sample(SegmentSample {
                                variant: control.fetching(),
                                bytes: usize::try_from(transfer.received).unwrap_or(usize::MAX),
                                waited: transfer.waited,
                                media: transfer.length,
                            });
                        }
                        tracing::debug!(
                            "hls {}: {} bytes in {:?}, {:?} of it waiting on the network",
                            transfer.label,
                            transfer.received,
                            transfer.started.elapsed(),
                            transfer.waited
                        );
                    }
                }
                Err(error) => self.transfer_failed(transfer, error)?,
            }
            return Ok(true);
        }
        if let Some(mut transfer) = self.queue.pop_front() {
            transfer.started = Instant::now();
            self.current = Some(transfer);
            return Ok(true);
        }
        if self.held.is_some() {
            return Ok(false);
        }
        self.switch_if_wanted();
        let Some(segment) = self.next_segment()? else {
            return Ok(false);
        };
        if self.starts_another_period(&segment) {
            self.held = Some(segment);
            return Ok(false);
        }
        self.take(segment)?;
        Ok(true)
    }

    fn read_period(&mut self, buf: &mut [u8]) -> usize {
        loop {
            if !self.chunk.is_empty() {
                let n = self.chunk.len().min(buf.len());
                let Some(head) = buf.get_mut(..n) else {
                    return 0;
                };
                head.copy_from_slice(&self.chunk.split_to(n));
                return n;
            }
            if self.failure.is_some() {
                return 0;
            }
            match self.fill() {
                Ok(true) => {}
                Ok(false) => return 0,
                Err(why) => {
                    if !self.http.cancelled() {
                        tracing::error!("hls stream ends: {why}");
                    }
                    self.failure = Some(why);
                }
            }
        }
    }
}

impl Drop for HlsSession {
    fn drop(&mut self) {
        let r = self.http.counters.report();
        tracing::info!(
            "hls closed: {} playlists, {} segments, {} bytes, {} retries, {} stalls, {} skipped, {} discontinuities",
            r.playlists,
            r.segments,
            r.bytes,
            r.retries,
            r.stalls,
            r.skipped,
            r.discontinuities
        );
    }
}

pub struct PeriodReader(pub Arc<Mutex<HlsSession>>);

impl Read for PeriodReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        Ok(self
            .0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .read_period(buf))
    }
}
