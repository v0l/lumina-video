use std::time::Duration;

use crate::hls_playlist::Rendition;
use crate::media_backend::{ticks_to_us, ContainerInfo, Demuxer, MediaError, Packet, StreamInfo};
use crate::media_info::{HlsCounters, VariantControl};

struct Part {
    demuxer: Box<dyn Demuxer>,
    first: usize,
    count: usize,
    active: bool,
    ended: bool,
    skip_until_us: Option<i64>,
    next_us: i64,
    head: Option<(i64, Packet)>,
}

impl Part {
    fn reset(&mut self) {
        self.ended = false;
        self.head = None;
        self.skip_until_us = None;
        self.next_us = i64::MIN;
    }

    fn fill(&mut self) -> Result<(), MediaError> {
        while self.active && !self.ended && self.head.is_none() {
            let Some(mut packet) = self.demuxer.read()? else {
                self.ended = true;
                break;
            };
            let base = self.demuxer.info().streams.get(packet.stream);
            let us = |ticks| base.and_then(|s: &StreamInfo| ticks_to_us(ticks, s.time_base));
            let at = packet
                .dts
                .or(packet.pts)
                .and_then(us)
                .unwrap_or(self.next_us);
            let end = at.saturating_add(us(packet.duration).unwrap_or(0));
            self.next_us = end;
            if self.skip_until_us.is_some_and(|until| end <= until) {
                continue;
            }
            self.skip_until_us = None;
            packet.stream += self.first;
            self.head = Some((at, packet));
        }
        Ok(())
    }
}

pub struct MergedDemuxer {
    info: ContainerInfo,
    parts: Vec<Part>,
    position_us: Option<i64>,
}

impl MergedDemuxer {
    pub fn new(main: Box<dyn Demuxer>, others: Vec<(Box<dyn Demuxer>, Rendition)>) -> Self {
        let mut info = main.info().clone();
        let part = |demuxer: Box<dyn Demuxer>, first: usize| Part {
            count: demuxer.info().streams.len(),
            demuxer,
            first,
            active: true,
            ended: false,
            skip_until_us: None,
            next_us: i64::MIN,
            head: None,
        };
        let mut parts = vec![part(main, 0)];
        for (demuxer, described) in others {
            let first = info.streams.len();
            for stream in &demuxer.info().streams {
                let mut stream = stream.clone();
                stream.index += first;
                stream.language.clone_from(&described.language);
                stream.title = Some(described.name.clone());
                stream.default = described.default;
                info.streams.push(stream);
            }
            parts.push(part(demuxer, first));
        }
        Self {
            info,
            parts,
            position_us: None,
        }
    }
}

impl Demuxer for MergedDemuxer {
    fn info(&self) -> &ContainerInfo {
        &self.info
    }

    fn read(&mut self) -> Result<Option<Packet>, MediaError> {
        for part in &mut self.parts {
            part.fill()?;
        }
        let next = self
            .parts
            .iter_mut()
            .filter(|p| p.head.is_some())
            .min_by_key(|p| p.head.as_ref().map(|(at, _)| *at))
            .and_then(|p| p.head.take());
        Ok(next.map(|(at, packet)| {
            if at != i64::MIN {
                self.position_us = Some(at);
            }
            packet
        }))
    }

    fn seek(&mut self, position: Duration) -> Result<(), MediaError> {
        for part in &mut self.parts {
            if part.active {
                part.demuxer.seek(position)?;
                part.reset();
            }
        }
        self.position_us = i64::try_from(position.as_micros()).ok();
        Ok(())
    }

    fn set_active_streams(&mut self, streams: &[usize]) -> Result<(), MediaError> {
        for part in &mut self.parts {
            let local: Vec<usize> = streams
                .iter()
                .filter_map(|s| s.checked_sub(part.first))
                .filter(|s| *s < part.count)
                .collect();
            let joins = !part.active && !local.is_empty();
            part.active = !local.is_empty();
            part.demuxer.set_active_streams(&local)?;
            if !part.active {
                part.head = None;
                continue;
            }
            let Some(at) = self.position_us.filter(|_| joins) else {
                continue;
            };
            part.reset();
            if part.demuxer.can_seek() {
                part.demuxer
                    .seek(Duration::from_micros(at.max(0).unsigned_abs()))?;
            } else {
                part.skip_until_us = Some(at);
            }
        }
        Ok(())
    }

    fn can_seek(&self) -> bool {
        self.parts.first().is_some_and(|p| p.demuxer.can_seek())
    }

    fn is_live(&self) -> bool {
        self.parts.first().is_some_and(|p| p.demuxer.is_live())
    }

    fn bytes_read(&self) -> Option<u64> {
        self.parts.first()?.demuxer.bytes_read()
    }

    fn hls(&self) -> Option<HlsCounters> {
        self.parts.first()?.demuxer.hls()
    }

    fn variants(&self) -> Option<VariantControl> {
        self.parts.first()?.demuxer.variants()
    }
}
