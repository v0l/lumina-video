use std::collections::VecDeque;
use std::sync::Arc;

use crate::audio::AudioHandle;
use crate::audio_policy::{OutputPreference, Route};
use crate::media_backend::{
    AudioDecode, AudioDecoderProvider, AudioOutput, ContainerInfo, DemuxerProvider, StreamInfo,
    StreamKind,
};
use crate::packet_audio::{PacketAudio, OUTPUT_CHANNELS, OUTPUT_RATE};
use crate::packet_player::{PacketEvent, PacketPlayer};
use crate::presented::audio_plan::{
    audio_route_playing, failure_text, try_in_order, AudioPlanReading,
};
use crate::read_ahead::READ_AHEAD_BYTES;
use hwmedia::{Backend, ClockOwner, Codec, Media, PresentTarget, PresentedVideoDecoderConfig};

use super::ndl_sink::{FeedMode, NdlSink};
use super::platform_pcm::PlatformPcm;
use super::seam::VideoSeam;
use super::{PresentedReading, VideoPlane, VideoRect};
use crate::player_api::{Aspect, AudioReading, PipelineReading, PlayerEvent, Track};

pub use super::ndl_sink::Clock;

pub type AudioOutputFactory =
    Box<dyn Fn(Box<dyn AudioDecode>, AudioHandle) -> Result<PacketAudio, String> + Send>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SyncRoute {
    pub audio: bool,
    pub video: bool,
    pub platform_owns_the_clock: bool,
    pub feed: Option<FeedMode>,
}

impl SyncRoute {
    pub fn clocks(&self) -> usize {
        match (self.audio, self.video, self.platform_owns_the_clock) {
            (true, true, false) => 2,
            _ => 1,
        }
    }
}

const SLOW_POLL: std::time::Duration = std::time::Duration::from_millis(30);
const SLOW_POLL_LOG_LIMIT: u32 = 120;

fn monotonic() -> Clock {
    let start = std::time::Instant::now();
    Arc::new(move || start.elapsed().as_secs_f64())
}

fn layer(window: &Option<String>, r: VideoRect) -> PresentTarget {
    PresentTarget::Layer {
        window: window.clone(),
        x: r.x,
        y: r.y,
        width: r.width,
        height: r.height,
    }
}

pub struct PresentedPlayer {
    backend: Arc<dyn Backend>,
    demuxer: Arc<dyn DemuxerProvider>,
    decoders: Arc<dyn AudioDecoderProvider>,
    preference: OutputPreference,
    current_url: Option<String>,
    output: Option<AudioOutputFactory>,
    window: Option<String>,
    rect: VideoRect,
    aspect: Aspect,
    open: Option<PacketPlayer<NdlSink>>,
    events: VecDeque<PlayerEvent>,
    reading: PipelineReading,
    running: bool,
    log: Vec<String>,
    watch: Arc<std::sync::Mutex<VideoRect>>,
    plane: Option<Box<dyn VideoPlane>>,
    clock: Clock,
    platform_audio: std::cell::Cell<bool>,
    passthrough: std::cell::Cell<bool>,
    slow_polls: u32,
    sound: super::sound_output::SoundSource,
}

impl PresentedPlayer {
    pub fn new(
        backend: Arc<dyn Backend>,
        demuxer: Arc<dyn DemuxerProvider>,
        decoders: Arc<dyn AudioDecoderProvider>,
        window: Option<String>,
        screen: (u32, u32),
    ) -> PresentedPlayer {
        PresentedPlayer {
            backend,
            demuxer,
            decoders,
            preference: OutputPreference::default(),
            current_url: None,
            output: None,
            window,
            rect: VideoRect::full(screen),
            aspect: Aspect::Fit,
            open: None,
            events: VecDeque::new(),
            reading: PipelineReading::default(),
            running: false,
            log: Vec::new(),
            watch: Arc::new(std::sync::Mutex::new(VideoRect::full(screen))),
            plane: None,
            clock: monotonic(),
            platform_audio: std::cell::Cell::new(false),
            passthrough: std::cell::Cell::new(false),
            slow_polls: 0,
            sound: Arc::new(|| {
                crate::audio_passthrough::PlatformOutput::Unread(
                    "no sound output reader was given".into(),
                )
            }),
        }
    }

    pub fn with_clock(mut self, clock: Clock) -> PresentedPlayer {
        self.clock = clock;
        self
    }

    pub fn with_plane(mut self, plane: Box<dyn VideoPlane>) -> PresentedPlayer {
        self.plane = Some(plane);
        self
    }

    pub fn with_audio_output(mut self, factory: AudioOutputFactory) -> PresentedPlayer {
        self.output = Some(factory);
        self
    }

    pub fn rect_watch(&self) -> Arc<std::sync::Mutex<VideoRect>> {
        self.watch.clone()
    }

    pub fn sync_route(&self) -> Option<SyncRoute> {
        let p = self.open.as_ref()?;
        Some(SyncRoute {
            audio: p.audio().is_some(),
            video: p.sink().is_some(),
            platform_owns_the_clock: self.platform_audio.get(),
            feed: p.sink().map(|s| s.mode()),
        })
    }

    pub fn with_sound(mut self, sound: super::sound_output::SoundSource) -> PresentedPlayer {
        self.sound = sound;
        self
    }

    pub fn passes_audio_through(&self) -> bool {
        self.open.is_some() && self.passthrough.get()
    }

    pub fn video_target(&self) -> Option<PresentTarget> {
        self.open.as_ref()?.sink().map(|s| s.target())
    }

    pub fn rect(&self) -> VideoRect {
        self.rect
    }

    pub fn log(&self) -> &[String] {
        &self.log
    }

    fn note(&mut self, line: impl Into<String>) {
        let line = line.into();
        tracing::info!("presented: {line}");
        self.log.push(line);
    }

    fn check_video(
        &self,
        video: Option<&StreamInfo>,
        has_audio: bool,
    ) -> Result<Option<Codec>, String> {
        super::options::video_codec_or_refusal(&self.backend, video, has_audio)
    }

    fn open_planned_audio(
        &self,
        info: &ContainerInfo,
    ) -> Result<(Option<StreamInfo>, Option<PacketAudio>, AudioPlanReading), String> {
        let Some(planning) = super::options::plan_tracks(
            &self.backend,
            self.decoders.as_ref(),
            info,
            self.preference,
            &(self.sound)(),
        ) else {
            return Ok((None, None, AudioPlanReading::default()));
        };
        for v in planning
            .route
            .formats
            .iter()
            .filter(|v| !v.format.object_audio())
        {
            tracing::info!(
                "presented: passthrough of {} on {}: {}{}",
                v.format.label(),
                planning.route.name,
                v.support.word(),
                v.support
                    .reason()
                    .map(|r| format!(" ({r})"))
                    .unwrap_or_default()
            );
        }
        let outcome = try_in_order(&planning.candidates, |c| {
            let stream = info
                .streams_of(StreamKind::Audio)
                .find(|s| s.index as u32 == c.track)
                .ok_or_else(|| "the track is gone".to_string())?;
            self.open_audio(stream, c.route)
                .map(|a| (stream.clone(), a))
        });
        let mut tried = outcome.tried;
        tried.extend(planning.undecodable.into_iter().map(|(_, row)| row));
        match outcome.opened {
            Some((candidate, (stream, audio))) => Ok((
                Some(stream),
                Some(audio),
                AudioPlanReading {
                    playing: Some(audio_route_playing(&candidate)),
                    tried,
                },
            )),
            None => Err(failure_text(&tried)),
        }
    }

    fn open_passthrough(&self, stream: &StreamInfo) -> Result<PacketAudio, String> {
        let name = crate::media_names::audio_codec_name(&stream.codec);
        let channels = u16::try_from(stream.channels)
            .map_err(|_| format!("{name} has {} channels", stream.channels))?;
        let sink = PlatformPcm::open_stream(
            &self.backend,
            Codec::Other(stream.codec.clone()),
            stream.sample_rate,
            channels,
            stream.object_audio(),
        )
        .map_err(|why| format!("the TV pipeline refused the {name} bitstream ({why})"))?;
        self.platform_audio.set(true);
        self.passthrough.set(true);
        tracing::info!(
            "presented: audio goes to the platform pipeline as a {name}{} bitstream, {} channels at {} Hz, the platform keeps A/V sync",
            if stream.object_audio() { " Atmos" } else { "" },
            stream.channels,
            stream.sample_rate
        );
        Ok(PacketAudio::open_platform_bitstream(
            stream.time_base,
            stream.sample_rate,
            AudioHandle::new(),
            Box::new(sink),
        ))
    }

    fn open_audio(&self, stream: &StreamInfo, route: Route) -> Result<PacketAudio, String> {
        if route == Route::Passthrough {
            return self.open_passthrough(stream);
        }
        let name = crate::media_names::audio_codec_name(&stream.codec);
        if self.decoders.supports(stream).is_err() {
            return Err(format!(
                "No decoder for {name} audio on this TV, pick another audio track"
            ));
        }
        let open_decoder = || {
            self.decoders
                .open(
                    stream,
                    AudioOutput {
                        sample_rate: OUTPUT_RATE,
                        channels: OUTPUT_CHANNELS,
                    },
                )
                .map_err(|e| format!("No decoder for {name} audio on this TV ({e})"))
        };
        match PlatformPcm::open(&self.backend, OUTPUT_RATE, OUTPUT_CHANNELS) {
            Ok(sink) => {
                self.platform_audio.set(true);
                tracing::info!(
                    "presented: audio goes to the platform pipeline as PCM, the platform keeps A/V sync"
                );
                return Ok(PacketAudio::open_platform(
                    open_decoder()?,
                    AudioHandle::new(),
                    Box::new(sink),
                ));
            }
            Err(why) => {
                self.platform_audio.set(false);
                tracing::warn!(
                    "presented: TWO CLOCKS: the platform refused PCM audio ({why}), audio plays on the audio device and can drift from the picture"
                );
            }
        }
        let output = self.output.as_ref().ok_or_else(|| {
            format!("This TV cannot play {name} audio itself and the app has no audio output here")
        })?;
        output(open_decoder()?, AudioHandle::new())
    }

    fn tracks(info: &ContainerInfo, selected: Option<usize>) -> Vec<Track> {
        info.streams_of(StreamKind::Audio)
            .map(|a| {
                let mut t = Track::new(a.index as i64, "audio");
                t.lang = a.language.clone();
                t.title = a.title.clone();
                t.codec = Some(a.codec.clone());
                t.channels = Some(a.channels);
                t.sample_rate = Some(a.sample_rate);
                t.atmos = a.object_audio();
                t.selected = selected == Some(a.index);
                t
            })
            .collect()
    }

    fn video_window(&mut self) -> Result<String, String> {
        match self.plane.as_mut() {
            Some(plane) => plane.window().map_err(|e| {
                format!("This TV gave the app no video window to show the picture in ({e})")
            }),
            None => self.window.clone().ok_or_else(|| {
                "This TV gave the app no video window to show the picture in".to_string()
            }),
        }
    }

    fn begin(&mut self, url: &str, start_secs: u32) -> Result<(), String> {
        self.platform_audio.set(false);
        self.passthrough.set(false);
        let inner = self
            .demuxer
            .open(url)
            .map_err(|e| format!("This file cannot be played, the app cannot open it ({e})"))?;
        let info = inner.info().clone();
        let video_info = info.best(StreamKind::Video).cloned();
        let has_audio = info.best(StreamKind::Audio).is_some();
        let vc = self.check_video(video_info.as_ref(), has_audio)?;
        if video_info.is_some() {
            self.window = Some(self.video_window()?);
        }
        if let (Some(plane), Some(v)) = (self.plane.as_mut(), video_info.as_ref()) {
            plane.place((v.width, v.height), self.rect);
        }
        let opened = match (&vc, &video_info) {
            (Some(_), Some(v)) => {
                let seam = VideoSeam::new(v, info.origin());
                let decoder = self
                    .backend
                    .open_presented_video_decoder(PresentedVideoDecoderConfig {
                        decoder: seam.config().clone(),
                        target: layer(&self.window, self.rect),
                        clock: ClockOwner::Platform,
                    })
                    .map_err(|e| e.to_string())?;
                if let Some(why) = hwmedia::webos::last_starfish_refusal() {
                    tracing::warn!(
                        "presented: the Starfish video pipeline was refused, using NDL direct: {why}"
                    );
                }
                Some((seam, decoder))
            }
            _ => None,
        };
        let (audio_info, audio, audio_plan) = self.open_planned_audio(&info)?;
        let frame_us = video_info
            .as_ref()
            .and_then(|v| v.frame_rate)
            .filter(|r| *r > 0.0)
            .map(|r| (1_000_000.0 / r as f64) as i64);
        let platform_clock = self.platform_audio.get();
        let mode = match (audio.is_some(), platform_clock) {
            (false, _) => FeedMode::Inline,
            (true, false) => FeedMode::AppPaced,
            (true, true) => FeedMode::PlatformPaced,
        };
        let sink = opened
            .map(|(seam, decoder)| NdlSink::new(seam, decoder, mode, frame_us, self.clock.clone()));
        let size = video_info.as_ref().map(|v| (v.width, v.height));
        let dolby_vision = video_info.as_ref().and_then(|v| {
            super::seam::dolby_vision_option(&self.backend, v).map(|o| {
                let text = format!("{}: {}", o.name, o.reason);
                let sent = o.state == crate::playback_plan::OptionState::Chosen;
                tracing::info!(
                    "presented: {} {}",
                    if sent {
                        "Dolby Vision signalled to the TV:"
                    } else {
                        "Dolby Vision not signalled:"
                    },
                    text
                );
                if sent {
                    format!("signalled to the TV as {}", o.reason)
                } else {
                    format!("not signalled: {}", o.reason)
                }
            })
        });
        let audio_out = audio_info.as_ref().map(|a| {
            let passthrough = self.passthrough.get();
            crate::player_api::AudioOut {
                passthrough,
                codec: crate::audio_policy::AudioCodec::classify(&a.codec)
                    .display()
                    .to_string(),
                channels: if passthrough {
                    a.channels
                } else {
                    u32::from(crate::packet_audio::OUTPUT_CHANNELS)
                },
                atmos: a.object_audio(),
            }
        });
        let audio_note = audio_info.as_ref().map(|a| {
            let codec = crate::media_names::audio_codec_name(&a.codec);
            let atmos = if a.object_audio() { " Atmos" } else { "" };
            if self.passthrough.get() {
                format!(
                    "passed through as a {codec}{atmos} bitstream to the TV pipeline in sync with the picture, {} channels at {} Hz",
                    a.channels, a.sample_rate
                )
            } else if platform_clock {
                format!("decoded by the app ({codec}), played by the TV pipeline in sync with the picture, {OUTPUT_RATE} Hz stereo")
            } else {
                format!("decoded by the app ({codec}), output {OUTPUT_RATE} Hz stereo")
            }
        });
        let hardware = vc.as_ref().is_some_and(|c| {
            self.backend
                .capabilities()
                .find(Media::Video, hwmedia::Direction::Decode, c)
                .iter()
                .any(|e| e.implementation == hwmedia::Implementation::Hardware)
        });
        self.reading = PipelineReading {
            decoded_size: size,
            presented: video_info.as_ref().map(|v| PresentedReading {
                audio_codec: audio_info.as_ref().map(|a| a.codec.clone()),
                audio_out: audio_out.clone(),
                audio_plan: audio_plan.clone(),
                dolby_vision: dolby_vision.clone(),
                ..PresentedReading::describe(
                    self.backend.name(),
                    hardware,
                    &v.codec,
                    (v.width, v.height),
                    v.frame_rate,
                    crate::ffmpeg_media::video_format(v).unwrap_or_default(),
                )
            }),
            ..PipelineReading::default()
        };
        self.events.clear();
        self.events.push_back(PlayerEvent::Duration(
            info.duration.map(|d| d.as_secs_f64()).unwrap_or(0.0),
        ));
        self.events.push_back(PlayerEvent::Tracks(Self::tracks(
            &info,
            audio_info.as_ref().map(|a| a.index),
        )));
        let audio_index = audio_info.as_ref().map(|a| a.index);
        self.open = Some(PacketPlayer::new(
            inner,
            start_secs,
            sink,
            audio_index.zip(audio),
        ));
        if let Some(p) = self.open.as_mut() {
            p.set_stall_target_duration(crate::hls_open::live_target_duration_secs(url));
        }
        self.running = true;
        if let Some(n) = &audio_note {
            self.note(format!("audio: {n}"));
        }
        match &video_info {
            Some(v) => self.note(format!(
                "opened {} {}x{} on layer {:?}",
                v.codec, v.width, v.height, self.rect
            )),
            None => self.note("opened audio only"),
        }
        Ok(())
    }

    fn close(&mut self) {
        if let Some(mut p) = self.open.take() {
            p.close();
            if let Some(a) = p.audio() {
                let m = a.metrics();
                tracing::info!(
                    "audio closed: read {} samples, underruns {}, dropped video {}",
                    m.total_read,
                    m.stall_count,
                    p.sink().map(|s| s.dropped()).unwrap_or(0)
                );
            }
        }
        self.running = false;
    }

    fn fail(&mut self, message: String) {
        self.note(format!("failed: {message}"));
        self.events.push_back(PlayerEvent::Failed(message));
        self.close();
    }

    fn step(&mut self) -> Result<(), String> {
        let now = (self.clock)();
        let queue = self.plane.as_mut().and_then(|p| p.render_queue());
        let Some(p) = self.open.as_mut() else {
            return Ok(());
        };
        let read_bytes = p.fill().read_bytes;
        if let (false, Some(s)) = (p.is_paused(), p.sink_mut()) {
            let m = s.meter_mut();
            m.feed(now);
            m.queue(queue);
            m.read_total(now, read_bytes);
        }
        let out = p.poll()?;
        let cost = p.last_poll_cost();
        if cost.total > SLOW_POLL {
            self.slow_polls += 1;
            if self.slow_polls <= SLOW_POLL_LOG_LIMIT {
                tracing::info!(
                    "presented: slow poll {} ms: pump {} ms, audio decode {} ms for {} packets, {} video packets, sink events {} ms",
                    cost.total.as_millis(),
                    cost.pump.as_millis(),
                    cost.audio_decode.as_millis(),
                    cost.audio_packets,
                    cost.video_packets,
                    (cost.total - cost.pump).as_millis()
                );
            }
        }
        let finished = p.is_finished();
        for e in out {
            match e {
                PacketEvent::Position(s) => self.events.push_back(PlayerEvent::Position(s)),
                PacketEvent::Note(n) => {
                    if n.starts_with("audio ended") {
                        tracing::info!("presented: {n}");
                    } else {
                        self.note(n);
                    }
                }
                PacketEvent::Ended => self.events.push_back(PlayerEvent::Ended { finished: true }),
                PacketEvent::Buffering(on) => {
                    tracing::info!("presented: buffering {on}");
                    self.events
                        .push_back(PlayerEvent::Buffering(if on { 0 } else { 100 }));
                }
            }
        }
        if finished {
            self.close();
        }
        Ok(())
    }

    fn position_secs(&self) -> f64 {
        self.open.as_ref().map(|p| p.position_secs()).unwrap_or(0.0)
    }

    fn duration_secs(&self) -> f64 {
        self.open.as_ref().map(|p| p.duration_secs()).unwrap_or(0.0)
    }

    fn restart(&mut self, secs: f64) {
        let Some(p) = self.open.as_mut() else {
            return;
        };
        if let Err(e) = p.seek(secs) {
            self.fail(e);
        }
    }

    fn audio_reading_of(p: &PacketPlayer<NdlSink>, r: &mut PipelineReading) {
        let Some(a) = p.audio() else {
            return;
        };
        let m = a.metrics();
        let per_ms = (OUTPUT_RATE as usize * OUTPUT_CHANNELS as usize) / 1000;
        let h = r.audio_health.get_or_insert_with(Default::default);
        h.underruns = Some(m.stall_count);
        h.buffer_ms = Some((m.fill_samples / per_ms.max(1)) as u32);
        let f = r.feed.get_or_insert_with(Default::default);
        f.sink_delay_ms = Some(a.handle().output_delay().as_secs_f32() * 1000.0);
    }
}

impl PresentedPlayer {
    pub fn start(&mut self, url: &str, start_secs: u32) -> Result<(), String> {
        self.close();
        self.current_url = Some(url.to_string());
        self.begin(url, start_secs).inspect_err(|e| {
            self.log.push(format!("refused: {e}"));
        })
    }

    pub fn set_audio_preference(&mut self, preference: OutputPreference) {
        let changed = self.preference != preference;
        self.preference = preference;
        if !changed || self.open.is_none() {
            return;
        }
        let Some(url) = self.current_url.clone() else {
            return;
        };
        let at = self.position_secs().max(0.0);
        tracing::info!(
            "presented: audio preference is now {}, reopening the audio route at {at:.1} s",
            preference.label()
        );
        self.close();
        if let Err(e) = self.begin(&url, at as u32) {
            self.fail(e);
        }
    }

    pub fn toggle_pause(&mut self) {
        let Some(p) = self.open.as_mut() else {
            return;
        };
        let paused = !p.is_paused();
        p.set_paused(paused);
        self.events.push_back(PlayerEvent::Paused(paused));
    }

    pub fn seek(&mut self, delta_secs: f64) {
        let to = (self.position_secs() + delta_secs).clamp(0.0, self.duration_secs().max(0.0));
        self.restart(to);
    }

    pub fn seek_to(&mut self, secs: f64) {
        self.restart(secs);
    }

    pub fn set_audio(&mut self, id: i64) {
        let Some(p) = self.open.as_ref() else {
            return;
        };
        let Some(stream) = p
            .info()
            .streams_of(StreamKind::Audio)
            .find(|s| s.index as i64 == id)
            .cloned()
        else {
            return;
        };
        let audio = match self.open_audio(&stream, Route::DecodeNative) {
            Ok(a) => a,
            Err(e) => {
                self.events.push_back(PlayerEvent::Failed(e));
                return;
            }
        };
        let Some(p) = self.open.as_mut() else {
            return;
        };
        let tracks = Self::tracks(p.info(), Some(stream.index));
        match p.switch_audio(stream.index, audio) {
            Ok(()) => self.events.push_back(PlayerEvent::Tracks(tracks)),
            Err(e) => self.fail(e),
        }
    }

    pub fn set_subtitle(&mut self, _id: Option<i64>) {}

    pub fn stop(&mut self) {
        self.close();
    }

    pub fn poll(&mut self) -> Vec<PlayerEvent> {
        if self.open.is_some() {
            if let Err(e) = self.step() {
                self.fail(e);
            }
        }
        self.events.drain(..).collect()
    }

    pub fn is_running(&self) -> bool {
        self.running
    }

    pub fn set_aspect(&mut self, aspect: Aspect) {
        self.aspect = aspect;
    }

    pub fn set_video_rect(&mut self, rect: VideoRect) {
        if rect == self.rect {
            return;
        }
        self.rect = rect;
        *self.watch.lock().unwrap_or_else(|e| e.into_inner()) = rect;
        let target = layer(&self.window, rect);
        let open = self.open.is_some();
        if let (true, Some(plane), Some(size)) =
            (open, self.plane.as_mut(), self.reading.decoded_size)
        {
            plane.place(size, rect);
        }
        if let Some(Err(e)) = self
            .open
            .as_mut()
            .and_then(|p| p.sink_mut())
            .map(|s| s.set_target(target))
        {
            self.note(format!("set_target refused: {e}"));
        }
    }

    pub fn video_size(&self) -> Option<(u32, u32)> {
        self.reading.decoded_size
    }

    pub fn reading(&self) -> PipelineReading {
        let mut r = self.reading.clone();
        let Some(p) = self.open.as_ref() else {
            return r;
        };
        let now = (self.clock)();
        if let Some(s) = p.sink() {
            s.fill(&mut r);
            s.pump_reading(&mut r, now);
        }
        Self::audio_reading_of(p, &mut r);
        let d = p.fill();
        r.buffer_percent = Some((d.buffered_bytes * 100 / READ_AHEAD_BYTES as u64).min(100) as i32);
        let f = r.feed.get_or_insert_with(Default::default);
        f.read_ahead_kb = Some(d.buffered_bytes / 1024);
        f.read_ahead_dry = d.dry;
        f.position_secs = p.position_secs();
        r
    }

    pub fn audio_reading(&self) -> Option<AudioReading> {
        let m = self.open.as_ref()?.audio()?.metrics();
        Some(AudioReading {
            frames: m.total_read / OUTPUT_CHANNELS as u64,
            rms: 0.0,
            peak: 0.0,
        })
    }
}
