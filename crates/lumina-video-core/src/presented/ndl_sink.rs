use std::sync::Arc;

use crate::media_backend::Packet;
use crate::packet_player::{Offer, PacketSink, SinkEvent};
use hwmedia::{
    Chunk, Event, FlushId, PresentEvent, PresentTarget, PresentedVideoDecoder, SubmitError,
};

use super::seam::VideoSeam;
use crate::metrics::feed::FeedMeter;
use crate::player_api::PipelineReading;
use crate::presented::video_feed::VideoFeed;

pub type Clock = Arc<dyn Fn() -> f64 + Send + Sync>;

enum Route {
    Direct(Box<PresentedVideoDecoder>),
    Paced(VideoFeed),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FeedMode {
    Inline,
    AppPaced,
    PlatformPaced,
}

pub struct NdlSink {
    seam: VideoSeam,
    route: Route,
    clock: Clock,
    meter: FeedMeter,
    pending: Option<Chunk>,
    flush: Option<FlushId>,
    finishing: bool,
    mode: FeedMode,
}

impl NdlSink {
    pub fn new(
        seam: VideoSeam,
        decoder: Box<PresentedVideoDecoder>,
        mode: FeedMode,
        frame_us: Option<i64>,
        clock: Clock,
    ) -> NdlSink {
        let route = match mode {
            FeedMode::Inline => Route::Direct(decoder),
            FeedMode::AppPaced | FeedMode::PlatformPaced => Route::Paced(VideoFeed::spawn(
                decoder,
                frame_us,
                clock.clone(),
                mode == FeedMode::PlatformPaced,
            )),
        };
        let mut meter = FeedMeter::default();
        meter.set_frame_interval_us(frame_us);
        NdlSink {
            seam,
            route,
            clock,
            meter,
            pending: None,
            flush: None,
            finishing: false,
            mode,
        }
    }

    pub fn mode(&self) -> FeedMode {
        self.mode
    }

    pub fn meter_mut(&mut self) -> &mut FeedMeter {
        &mut self.meter
    }

    pub fn target(&self) -> PresentTarget {
        match &self.route {
            Route::Direct(v) => v.target().clone(),
            Route::Paced(f) => f.with_decoder(|v| v.target().clone()),
        }
    }

    pub fn set_target(&mut self, target: PresentTarget) -> Result<(), hwmedia::Error> {
        match &mut self.route {
            Route::Direct(v) => v.set_target(target),
            Route::Paced(f) => f.with_decoder(|v| v.set_target(target)),
        }
    }

    pub fn displayed_pts_us(&self) -> Option<i64> {
        match &self.route {
            Route::Direct(v) => v.displayed_pts_us(),
            Route::Paced(f) => f.with_decoder(|v| v.displayed_pts_us()),
        }
    }

    pub fn fill(&self, r: &mut PipelineReading) {
        self.meter.fill_sends(r);
        if let Route::Paced(f) = &self.route {
            f.fill(r);
        }
    }

    pub fn pump_reading(&self, r: &mut PipelineReading, now: f64) {
        self.meter.fill_pump(r, now);
    }

    pub fn dropped(&self) -> u64 {
        match &self.route {
            Route::Paced(f) => f.dropped(),
            Route::Direct(_) => 0,
        }
    }

    fn submit(&mut self, chunk: Chunk) -> Result<Offer, String> {
        let pts_us = chunk.pts_us;
        match &mut self.route {
            Route::Paced(feed) => {
                feed.push(chunk);
                Ok(Offer::Taken { pts_us })
            }
            Route::Direct(video) => match video.submit(chunk) {
                Ok(()) => {
                    self.meter.sent((self.clock)(), pts_us, None);
                    Ok(Offer::Taken { pts_us })
                }
                Err(SubmitError::Full(c)) => {
                    self.pending = Some(c);
                    Ok(Offer::Busy)
                }
                Err(SubmitError::Failed(e, _)) => Err(e.to_string()),
            },
        }
    }
}

impl PacketSink for NdlSink {
    fn stream(&self) -> usize {
        self.seam.stream()
    }

    fn offer(&mut self, packet: &Packet) -> Result<Offer, String> {
        let chunk = match self.pending.take() {
            Some(c) => c,
            None => match self.seam.chunk(packet)? {
                Some(c) => c,
                None => return Ok(Offer::Skipped),
            },
        };
        self.submit(chunk)
    }

    fn backlog(&self) -> usize {
        match &self.route {
            Route::Paced(f) => f.waiting(),
            Route::Direct(_) => 0,
        }
    }

    fn set_clock(&mut self, clock_us: Option<i64>) {
        if let Route::Paced(f) = &self.route {
            f.set_clock(clock_us);
        }
    }

    fn set_paused(&mut self, paused: bool) {
        match &mut self.route {
            Route::Paced(f) => f.set_paused(paused),
            Route::Direct(v) => {
                if let Err(e) = v.set_paused(paused) {
                    tracing::warn!("presented: the platform refused pause {paused}: {e}");
                }
            }
        }
    }

    fn finish(&mut self) -> Result<(), String> {
        self.finishing = true;
        if let Route::Direct(v) = &mut self.route {
            self.flush = Some(v.flush().map_err(|e| e.to_string())?);
        }
        Ok(())
    }

    fn reset(&mut self) -> Result<(), String> {
        self.pending = None;
        self.flush = None;
        self.finishing = false;
        self.meter.restart();
        match &mut self.route {
            Route::Direct(v) => v.reset().map_err(|e| e.to_string()),
            Route::Paced(f) => f.reset(),
        }
    }

    fn poll(&mut self) -> Result<Vec<SinkEvent>, String> {
        let mut raw = Vec::new();
        match &mut self.route {
            Route::Direct(v) => {
                while let Some(e) = v.poll() {
                    raw.push(e);
                }
            }
            Route::Paced(f) => {
                raw.extend(f.take_events());
                if self.finishing && self.flush.is_none() && f.waiting() == 0 {
                    self.flush = Some(f.flush()?);
                }
            }
        }
        let mut out = Vec::new();
        for e in raw {
            match e {
                Event::Output(PresentEvent::Started) => out.push(SinkEvent::Started),
                Event::Output(PresentEvent::FirstFramePresented { pts_us }) => {
                    out.push(SinkEvent::FirstPresented { pts_us })
                }
                Event::Output(PresentEvent::Ended) => out.push(SinkEvent::Ended),
                Event::Error(e) => return Err(e.to_string()),
                Event::Flushed(_) | Event::FormatChanged(_) | Event::NeedMoreInput => {}
            }
        }
        Ok(out)
    }

    fn close(&mut self) {
        match &mut self.route {
            Route::Direct(v) => v.close(),
            Route::Paced(f) => f.close(),
        }
    }
}
