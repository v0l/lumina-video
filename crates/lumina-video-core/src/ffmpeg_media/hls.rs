use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use ffmpeg_next::Rescale;

use super::{container_info, ffi, ffmpeg, input_of, NETWORK_READ_TIMEOUT};
use crate::hls_playlist::Rendition;
use crate::hls_stream::{route, HlsSession, Opening, PeriodReader, PeriodStart};
use crate::media_backend::{
    ContainerInfo, MediaError, StreamInfo, StreamKind, VariantStream, REQUEST_DEADLINE,
};
use crate::media_info::{redact_credentials, HlsCounters, VariantControl, BUFFERED_TARGETS};

pub(super) type Stream = (ffmpeg::format::context::Input, ContainerInfo, HlsInput);

type Timeline = Arc<Mutex<BTreeMap<u64, i64>>>;

fn period_offset(timeline: &Timeline, start: &PeriodStart, own_us: i64) -> i64 {
    let mut offsets = timeline.lock().unwrap_or_else(|e| e.into_inner());
    let bound = start.target.saturating_mul(BUFFERED_TARGETS).as_micros();
    let shared = offsets
        .get(&start.period)
        .copied()
        .filter(|shared| u128::from(shared.abs_diff(own_us)) <= bound);
    shared.unwrap_or_else(|| {
        offsets.insert(start.period, own_us);
        own_us
    })
}

pub(super) struct Opened {
    pub(super) main: Stream,
    pub(super) audio: Vec<(Stream, Rendition)>,
}

pub(super) struct HlsInput {
    session: Arc<Mutex<HlsSession>>,
    counters: HlsCounters,
    location: String,
    cancel: Arc<AtomicBool>,
    live: bool,
    origin: Duration,
    published: Vec<usize>,
    extradata: Vec<Vec<u8>>,
    changed: Vec<bool>,
    active: Option<Vec<usize>>,
    offset_us: i64,
    end_us: i64,
    from_us: i64,
    control: Option<VariantControl>,
    variant: Option<Arc<VariantStream>>,
    timeline: Timeline,
}

fn lock(session: &Mutex<HlsSession>) -> MutexGuard<'_, HlsSession> {
    session.lock().unwrap_or_else(|e| e.into_inner())
}

fn stopped(why: &str) -> MediaError {
    MediaError::Decode(format!("hls: {why}"))
}

fn period_input(
    session: &Arc<Mutex<HlsSession>>,
    location: &str,
    cancel: &Arc<AtomicBool>,
) -> Result<ffmpeg::format::context::Input, MediaError> {
    let io = ffmpeg::format::context::StreamIo::from_read_with_capacity(
        PeriodReader(Arc::clone(session)),
        crate::ranged_http::AVIO_BUFFER_BYTES,
    )
    .map_err(|e| MediaError::Open(format!("stream io: {e}")))?;
    input_of(io, location, Arc::clone(cancel)).map_err(|error| match lock(session).failure() {
        Some(why) => MediaError::Open(format!(
            "Failed to open {}: {why}",
            redact_credentials(location)
        )),
        None => error,
    })
}

pub(super) fn open(
    url: &str,
    opening: Opening,
    cancel: &Arc<AtomicBool>,
) -> Result<Opened, MediaError> {
    open_within(url, opening, REQUEST_DEADLINE, cancel)
}

pub(super) fn open_within(
    url: &str,
    opening: Opening,
    budget: Duration,
    cancel: &Arc<AtomicBool>,
) -> Result<Opened, MediaError> {
    let counters = HlsCounters::default();
    let open_error = |why: String| {
        MediaError::Open(format!("Failed to open {}: {why}", redact_credentials(url)))
    };
    let (session, audio) = route(
        url,
        opening,
        NETWORK_READ_TIMEOUT,
        budget,
        Arc::clone(cancel),
        counters.clone(),
    )
    .map_err(open_error)?;
    let timeline = Timeline::default();
    let main = read_session(session, url, cancel, &counters, &timeline)?;
    let audio = audio
        .into_iter()
        .map(|(session, rendition)| {
            let stream = read_session(session, &rendition.uri, cancel, &counters, &timeline)?;
            Ok((stream, rendition))
        })
        .collect::<Result<_, MediaError>>()?;
    Ok(Opened { main, audio })
}

fn read_session(
    mut session: HlsSession,
    url: &str,
    cancel: &Arc<AtomicBool>,
    counters: &HlsCounters,
    timeline: &Timeline,
) -> Result<Stream, MediaError> {
    let open_error = |why: String| {
        MediaError::Open(format!("Failed to open {}: {why}", redact_credentials(url)))
    };
    session.begin_period().map_err(open_error)?;
    let live = session.is_live();
    let duration = session.duration();
    let control = session.control();
    let session = Arc::new(Mutex::new(session));
    let location = url.split('#').next().unwrap_or(url).to_string();
    let input = period_input(&session, &location, cancel)?;
    lock(&session).opened().map_err(open_error)?;
    let mut info = container_info(&input);
    info.duration = duration;
    let hls = HlsInput {
        session,
        counters: counters.clone(),
        location,
        cancel: Arc::clone(cancel),
        live,
        origin: info.origin(),
        published: (0..info.streams.len()).collect(),
        extradata: info.streams.iter().map(|s| s.extradata.clone()).collect(),
        changed: vec![false; info.streams.len()],
        active: None,
        offset_us: 0,
        end_us: 0,
        from_us: i64::MIN,
        control,
        variant: None,
        timeline: Arc::clone(timeline),
    };
    Ok((input, info, hls))
}

fn matching(published: &[StreamInfo], fresh: &[StreamInfo], index: usize) -> Option<usize> {
    let kind = fresh.get(index)?.kind;
    let nth = fresh.iter().take(index).filter(|s| s.kind == kind).count();
    published
        .iter()
        .filter(|s| s.kind == kind)
        .nth(nth)
        .map(|s| s.index)
}

fn attach_extradata(packet: &mut ffmpeg::Packet, extradata: &[u8]) {
    use ffmpeg_next::packet::Mut;
    // SAFETY: packet is a live AVPacket owned here; av_packet_new_side_data returns a buffer
    // of exactly the asked size owned by the packet, or null, and the copy stays inside it.
    unsafe {
        let data = ffi::av_packet_new_side_data(
            packet.as_mut_ptr(),
            ffi::AVPacketSideDataType::AV_PKT_DATA_NEW_EXTRADATA,
            extradata.len(),
        );
        if !data.is_null() {
            std::ptr::copy_nonoverlapping(extradata.as_ptr(), data, extradata.len());
        }
    }
}

impl HlsInput {
    pub(super) fn counters(&self) -> HlsCounters {
        self.counters.clone()
    }

    pub(super) fn control(&self) -> Option<VariantControl> {
        self.control.clone()
    }

    pub(super) fn variant_of(&self, stream: usize) -> Option<Arc<VariantStream>> {
        self.variant
            .as_ref()
            .filter(|v| v.stream.index == stream)
            .cloned()
    }

    pub(super) fn bytes_read(&self) -> u64 {
        self.counters.report().bytes
    }

    pub(super) fn is_live(&self) -> bool {
        self.live
    }

    pub(super) fn select(&mut self, streams: &[usize]) {
        self.active = Some(streams.to_vec());
    }

    pub(super) fn limit(&self, budget: Duration) {
        lock(&self.session).limit(budget);
    }

    pub(super) fn period_ended(&self) -> bool {
        lock(&self.session).period_ended()
    }

    pub(super) fn failure(&self) -> Option<MediaError> {
        lock(&self.session).failure().map(stopped)
    }

    fn replace(
        &mut self,
        input: &mut ffmpeg::format::context::Input,
        info: &ContainerInfo,
        start: PeriodStart,
        at_us: i64,
    ) -> Result<(), MediaError> {
        if self.cancel.load(Ordering::Acquire) {
            return Err(stopped("cancelled"));
        }
        *input = period_input(&self.session, &self.location, &self.cancel)?;
        let fresh = container_info(input);
        self.published = (0..fresh.streams.len())
            .map(|i| matching(&info.streams, &fresh.streams, i).unwrap_or(usize::MAX))
            .collect();
        for (stream, &to) in fresh.streams.iter().zip(&self.published) {
            let Some(known) = info.streams.get(to) else {
                continue;
            };
            let expected = self
                .variant
                .as_ref()
                .filter(|v| v.stream.index == to)
                .map_or(&known.codec, |v| &v.stream.codec);
            if start.variant.is_none() && stream.codec != *expected {
                return Err(stopped(&format!(
                    "the codec changed from {expected} to {} at a discontinuity",
                    stream.codec
                )));
            }
            let (Some(current), Some(changed)) =
                (self.extradata.get_mut(to), self.changed.get_mut(to))
            else {
                continue;
            };
            if !stream.extradata.is_empty() && *current != stream.extradata {
                current.clone_from(&stream.extradata);
                *changed = true;
            }
        }
        let origin_us = fresh.origin().as_micros() as i64;
        let carried_on = start.same_timeline
            && self.control.as_ref().is_some_and(|c| {
                let apart = origin_us.saturating_add(self.offset_us) - at_us;
                u128::from(apart.unsigned_abs()) <= c.target().as_micros()
            });
        if !carried_on {
            self.offset_us = period_offset(&self.timeline, &start, at_us - origin_us);
        }
        self.end_us = at_us;
        if let Some(variant) = start.variant {
            self.variant = self.switched_video(info, &fresh, variant);
        }
        Ok(())
    }

    fn switched_video(
        &self,
        info: &ContainerInfo,
        fresh: &ContainerInfo,
        variant: usize,
    ) -> Option<Arc<VariantStream>> {
        let known = info.best(StreamKind::Video)?;
        let at = self.published.iter().position(|&to| to == known.index)?;
        let mut stream = fresh.streams.get(at)?.clone();
        stream.index = known.index;
        stream.time_base = known.time_base;
        stream.frame_rate = stream.frame_rate.or(known.frame_rate);
        Some(Arc::new(VariantStream { variant, stream }))
    }

    pub(super) fn next_period(
        &mut self,
        input: &mut ffmpeg::format::context::Input,
        info: &ContainerInfo,
    ) -> Result<bool, MediaError> {
        if let Some(error) = self.failure() {
            return Err(error);
        }
        let started = lock(&self.session)
            .begin_period()
            .map_err(|why| stopped(&why))?;
        let Some(start) = started else {
            return Ok(false);
        };
        self.replace(input, info, start, self.end_us)?;
        Ok(true)
    }

    pub(super) fn seek(
        &mut self,
        input: &mut ffmpeg::format::context::Input,
        info: &ContainerInfo,
        position: Duration,
    ) -> Result<(), MediaError> {
        let seek_error = |why: String| MediaError::Seek(format!("hls: {why}"));
        let started = {
            let mut session = lock(&self.session);
            session.seek(position.saturating_sub(self.origin));
            session.begin_period().map_err(seek_error)?
        };
        let start = started.ok_or_else(|| seek_error("nothing to seek to".into()))?;
        let at_us = self.origin.saturating_add(start.at).as_micros() as i64;
        self.from_us = position.as_micros() as i64;
        self.replace(input, info, start, at_us)
    }

    pub(super) fn publish(
        &mut self,
        packet: &mut ffmpeg::Packet,
        input: &ffmpeg::format::context::Input,
        info: &ContainerInfo,
    ) -> bool {
        let from = packet.stream();
        let Some(&to) = self.published.get(from) else {
            return false;
        };
        let (Some(stream), Some(known)) = (input.stream(from), info.streams.get(to)) else {
            return false;
        };
        let base = stream.time_base();
        let target = ffmpeg::Rational::new(known.time_base.0, known.time_base.1);
        let offset = self.offset_us.rescale(ffmpeg::rescale::TIME_BASE, target);
        let shift = |ts: i64| ts.rescale(base, target).saturating_add(offset);
        let (pts, dts) = (packet.pts().map(shift), packet.dts().map(shift));
        let duration = packet.duration().rescale(base, target);
        packet.set_pts(pts);
        packet.set_dts(dts);
        packet.set_duration(duration);
        packet.set_stream(to);
        if let Some(last) = pts.or(dts) {
            let end = last
                .saturating_add(duration)
                .rescale(target, ffmpeg::rescale::TIME_BASE);
            self.end_us = self.end_us.max(end);
            if known.kind != StreamKind::Video && end <= self.from_us {
                return false;
            }
        }
        if self.active.as_ref().is_some_and(|a| !a.contains(&to)) {
            return false;
        }
        if packet.is_key() {
            if let (Some(changed), Some(extradata)) =
                (self.changed.get_mut(to), self.extradata.get(to))
            {
                if std::mem::take(changed) {
                    attach_extradata(packet, extradata);
                }
            }
        }
        true
    }
}
