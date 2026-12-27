use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use crate::audio_outlook::{AudioAbility, TrackFacts};
use crate::audio_passthrough::{BitstreamOutput, PlatformOutput};
use crate::audio_policy::OutputPreference;
use crate::decode_open::Pin;
use crate::playback_plan::{OptionState, PlanOption};
use crate::player::CorePlayer;
use crate::player_api::{Aspect, VideoPlane, VideoRect};

pub const ROUTE_STAGE: &str = "Player route";
pub const FRAMES_ROUTE: &str = "Decoded frames drawn by the app";
pub const PRESENTED_ROUTE: &str = "The platform shows the picture on its own layer";

pub type SoundSource = Arc<dyn Fn() -> PlatformOutput + Send + Sync>;
pub type LayerClock = Arc<dyn Fn() -> f64 + Send + Sync>;
#[cfg(any(
    target_os = "macos",
    target_os = "linux",
    target_os = "android",
    target_os = "windows"
))]
pub type LayerAudioOutput = Arc<
    dyn Fn(
            Box<dyn crate::media_backend::AudioDecode>,
            crate::audio::AudioHandle,
        ) -> Result<crate::packet_audio::PacketAudio, String>
        + Send
        + Sync,
>;

#[derive(Clone)]
pub struct PresentedLayer {
    backend: Arc<dyn hwmedia::Backend>,
    plane: Option<Arc<Mutex<Box<dyn VideoPlane>>>>,
    window: Option<String>,
    screen: (u32, u32),
    sound: Option<SoundSource>,
    demuxer: Option<Arc<dyn crate::media_backend::DemuxerProvider>>,
    decoders: Option<Arc<dyn crate::media_backend::AudioDecoderProvider>>,
    #[cfg(any(
        target_os = "macos",
        target_os = "linux",
        target_os = "android",
        target_os = "windows"
    ))]
    audio_output: Option<LayerAudioOutput>,
    clock: Option<LayerClock>,
}

impl PresentedLayer {
    #[cfg(all(
        target_os = "linux",
        ffmpeg_backend,
        any(feature = "hwmedia", feature = "tv-pipeline")
    ))]
    pub fn platform(screen: (u32, u32)) -> Option<PresentedLayer> {
        let layer = PresentedLayer::new(hwmedia::webos::backend(), screen)
            .with_sound(crate::presented::sound_output::tv_sound());
        let offer = layer.offer();
        if offer.state != OptionState::Chosen {
            tracing::info!("no platform layer here: {}", offer.reason);
            return None;
        }
        Some(layer)
    }

    #[cfg(not(all(
        target_os = "linux",
        ffmpeg_backend,
        any(feature = "hwmedia", feature = "tv-pipeline")
    )))]
    pub fn platform(_screen: (u32, u32)) -> Option<PresentedLayer> {
        None
    }

    pub fn new(backend: Arc<dyn hwmedia::Backend>, screen: (u32, u32)) -> PresentedLayer {
        PresentedLayer {
            backend,
            plane: None,
            window: None,
            screen,
            sound: None,
            demuxer: None,
            decoders: None,
            #[cfg(any(
                target_os = "macos",
                target_os = "linux",
                target_os = "android",
                target_os = "windows"
            ))]
            audio_output: None,
            clock: None,
        }
    }

    pub fn with_media(
        mut self,
        demuxer: Arc<dyn crate::media_backend::DemuxerProvider>,
        decoders: Arc<dyn crate::media_backend::AudioDecoderProvider>,
    ) -> PresentedLayer {
        self.demuxer = Some(demuxer);
        self.decoders = Some(decoders);
        self
    }

    #[cfg(any(
        target_os = "macos",
        target_os = "linux",
        target_os = "android",
        target_os = "windows"
    ))]
    pub fn with_audio_output(mut self, output: LayerAudioOutput) -> PresentedLayer {
        self.audio_output = Some(output);
        self
    }

    pub fn with_clock(mut self, clock: LayerClock) -> PresentedLayer {
        self.clock = Some(clock);
        self
    }

    pub fn resized(mut self, screen: (u32, u32)) -> PresentedLayer {
        self.screen = screen;
        self
    }

    pub fn with_plane(mut self, plane: Box<dyn VideoPlane>) -> PresentedLayer {
        self.plane = Some(Arc::new(Mutex::new(plane)));
        self
    }

    pub fn with_window(mut self, window: impl Into<String>) -> PresentedLayer {
        self.window = Some(window.into());
        self
    }

    pub fn with_sound(mut self, sound: SoundSource) -> PresentedLayer {
        self.sound = Some(sound);
        self
    }

    pub fn backend(&self) -> &Arc<dyn hwmedia::Backend> {
        &self.backend
    }

    pub fn screen(&self) -> (u32, u32) {
        self.screen
    }

    pub fn offer(&self) -> RouteOffer {
        presented_offer(self)
    }

    pub fn sound(&self) -> PlatformOutput {
        match &self.sound {
            Some(read) => read(),
            None => PlatformOutput::Unread("no sound output reader was given".into()),
        }
    }
}

struct SharedPlane(Arc<Mutex<Box<dyn VideoPlane>>>);

impl VideoPlane for SharedPlane {
    fn window(&mut self) -> Result<String, String> {
        self.0.lock().unwrap().window()
    }

    fn place(&mut self, video: (u32, u32), rect: VideoRect) {
        self.0.lock().unwrap().place(video, rect)
    }

    fn render_queue(&mut self) -> Option<u32> {
        self.0.lock().unwrap().render_queue()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PlayerRoute {
    Frames,
    Presented,
}

impl PlayerRoute {
    pub fn name(self) -> &'static str {
        match self {
            PlayerRoute::Frames => FRAMES_ROUTE,
            PlayerRoute::Presented => PRESENTED_ROUTE,
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct RouteOffer {
    pub route: PlayerRoute,
    pub state: OptionState,
    pub reason: String,
}

#[derive(Clone)]
pub struct PlayerBuilder {
    url: String,
    start_secs: u32,
    preference: OutputPreference,
    sink_max_channels: Option<u32>,
    bitstream_output: Option<BitstreamOutput>,
    audio_history: Option<PathBuf>,
    pin: Pin,
    deliver_frames: bool,
    audio_after_open: bool,
    layer: Option<PresentedLayer>,
    rect: Option<VideoRect>,
    aspect: Aspect,
    #[cfg(all(target_os = "linux", ffmpeg_backend))]
    gpu: Option<crate::capabilities::GpuSelection>,
}

impl PlayerBuilder {
    pub fn new(url: impl Into<String>) -> PlayerBuilder {
        let url = url.into();
        let url = if url.contains("://") {
            url
        } else {
            format!("file://{url}")
        };
        PlayerBuilder {
            url,
            start_secs: 0,
            preference: OutputPreference::default(),
            sink_max_channels: None,
            bitstream_output: None,
            audio_history: None,
            pin: Pin::Any,
            deliver_frames: false,
            audio_after_open: false,
            layer: None,
            rect: None,
            aspect: Aspect::Fit,
            #[cfg(all(target_os = "linux", ffmpeg_backend))]
            gpu: None,
        }
    }

    #[cfg(all(target_os = "linux", ffmpeg_backend))]
    pub fn gpu(mut self, selection: crate::capabilities::GpuSelection) -> PlayerBuilder {
        self.gpu = Some(selection);
        self
    }

    pub fn start_at(mut self, secs: u32) -> PlayerBuilder {
        self.start_secs = secs;
        self
    }

    pub fn audio_preference(mut self, preference: OutputPreference) -> PlayerBuilder {
        self.preference = preference;
        self
    }

    pub fn bitstream_output(mut self, output: BitstreamOutput) -> PlayerBuilder {
        self.bitstream_output = Some(output);
        self
    }

    pub fn sink_max_channels(mut self, channels: u32) -> PlayerBuilder {
        self.sink_max_channels = Some(channels);
        self
    }

    pub fn audio_history(mut self, file: impl Into<PathBuf>) -> PlayerBuilder {
        self.audio_history = Some(file.into());
        self
    }

    pub fn pin_decoder(mut self, pin: Pin) -> PlayerBuilder {
        self.pin = pin;
        self
    }

    pub fn deliver_frames(mut self) -> PlayerBuilder {
        self.deliver_frames = true;
        self
    }

    pub fn attach_audio_after_open(mut self) -> PlayerBuilder {
        self.audio_after_open = true;
        self
    }

    pub fn with_presented_layer(mut self, layer: PresentedLayer) -> PlayerBuilder {
        self.layer = Some(layer);
        self
    }

    pub fn video_rect(mut self, rect: VideoRect) -> PlayerBuilder {
        self.rect = Some(rect);
        self
    }

    pub fn aspect(mut self, aspect: Aspect) -> PlayerBuilder {
        self.aspect = aspect;
        self
    }

    pub fn negotiate(self) -> PlayerConfig {
        let presented = match &self.layer {
            None => RouteOffer {
                route: PlayerRoute::Presented,
                state: OptionState::Refused,
                reason: "the app gave no platform layer".into(),
            },
            Some(layer) => presented_offer(layer),
        };
        let route = if presented.state == OptionState::Chosen {
            PlayerRoute::Presented
        } else {
            PlayerRoute::Frames
        };
        let frames = RouteOffer {
            route: PlayerRoute::Frames,
            state: if route == PlayerRoute::Frames {
                OptionState::Chosen
            } else {
                OptionState::Alternative
            },
            reason: if route == PlayerRoute::Frames {
                "the app draws the decoded frames".into()
            } else {
                "ranked below the platform layer, which shows the picture without a copy".into()
            },
        };
        tracing::info!(
            "player route: {} ({}); {}: {}",
            route.name(),
            if route == PlayerRoute::Presented {
                &presented.reason
            } else {
                &frames.reason
            },
            if route == PlayerRoute::Presented {
                FRAMES_ROUTE
            } else {
                PRESENTED_ROUTE
            },
            if route == PlayerRoute::Presented {
                &frames.reason
            } else {
                &presented.reason
            },
        );
        PlayerConfig {
            builder: self,
            route,
            offers: vec![presented, frames],
        }
    }
}

#[cfg(all(
    target_os = "linux",
    ffmpeg_backend,
    any(feature = "hwmedia", feature = "tv-pipeline")
))]
fn presented_offer(layer: &PresentedLayer) -> RouteOffer {
    let caps = layer.backend.capabilities();
    let video = caps
        .entries
        .iter()
        .filter(|c| {
            c.media == hwmedia::Media::Video
                && c.direction == hwmedia::Direction::Decode
                && c.output.present.is_some()
        })
        .count();
    if video == 0 {
        return RouteOffer {
            route: PlayerRoute::Presented,
            state: OptionState::Refused,
            reason: format!(
                "the {} backend lists no video codec it can show on a layer",
                layer.backend.name()
            ),
        };
    }
    RouteOffer {
        route: PlayerRoute::Presented,
        state: OptionState::Chosen,
        reason: format!(
            "the {} backend shows {video} video codecs on its own layer",
            layer.backend.name()
        ),
    }
}

#[cfg(not(all(
    target_os = "linux",
    ffmpeg_backend,
    any(feature = "hwmedia", feature = "tv-pipeline")
)))]
fn presented_offer(_layer: &PresentedLayer) -> RouteOffer {
    RouteOffer {
        route: PlayerRoute::Presented,
        state: OptionState::Refused,
        reason: "this build has no platform layer player".into(),
    }
}

#[cfg(all(
    target_os = "linux",
    ffmpeg_backend,
    any(feature = "hwmedia", feature = "tv-pipeline")
))]
fn layer_media(
    layer: &PresentedLayer,
) -> (
    Arc<dyn crate::media_backend::DemuxerProvider>,
    Arc<dyn crate::media_backend::AudioDecoderProvider>,
) {
    (
        layer
            .demuxer
            .clone()
            .unwrap_or_else(|| Arc::new(crate::ffmpeg_media::FfmpegDemuxerProvider)),
        layer
            .decoders
            .clone()
            .unwrap_or_else(|| Arc::new(crate::ffmpeg_media::FfmpegAudioProvider)),
    )
}

#[cfg(all(
    target_os = "linux",
    ffmpeg_backend,
    any(feature = "hwmedia", feature = "tv-pipeline")
))]
fn layer_ability(layer: &PresentedLayer) -> Result<AudioAbility, String> {
    let (_, decoders) = layer_media(layer);
    Ok(AudioAbility::of_layer(
        crate::presented::layer_sink(&layer.backend, &layer.sound()),
        decoders,
    ))
}

#[cfg(not(all(
    target_os = "linux",
    ffmpeg_backend,
    any(feature = "hwmedia", feature = "tv-pipeline")
)))]
fn layer_ability(_layer: &PresentedLayer) -> Result<AudioAbility, String> {
    Err("this build has no platform layer player".into())
}

#[cfg(all(
    any(
        target_os = "linux",
        target_os = "macos",
        all(target_os = "windows", feature = "windows-native-video")
    ),
    ffmpeg_backend
))]
fn frame_ability(
    sink_max_channels: Option<u32>,
    bitstream: Option<&BitstreamOutput>,
) -> Result<AudioAbility, String> {
    crate::probe::frame_ability(&crate::probe::ProbeOptions {
        sink_max_channels,
        bitstream: bitstream.cloned(),
        ..Default::default()
    })
}

#[cfg(target_os = "android")]
fn frame_ability(
    _sink_max_channels: Option<u32>,
    _bitstream: Option<&BitstreamOutput>,
) -> Result<AudioAbility, String> {
    crate::android_video::read_device_audio().map(|audio| audio.ability())
}

#[cfg(not(any(
    target_os = "android",
    all(
        any(
            target_os = "linux",
            target_os = "macos",
            all(target_os = "windows", feature = "windows-native-video")
        ),
        ffmpeg_backend
    )
)))]
fn frame_ability(
    _sink_max_channels: Option<u32>,
    _bitstream: Option<&BitstreamOutput>,
) -> Result<AudioAbility, String> {
    Err("this platform plays the sound inside its own player".into())
}

pub fn audio_ability(
    layer: Option<&PresentedLayer>,
    sink_max_channels: Option<u32>,
    bitstream: Option<&BitstreamOutput>,
) -> Result<AudioAbility, String> {
    let ability = match layer.filter(|l| l.offer().state == OptionState::Chosen) {
        Some(layer) => layer_ability(layer),
        None => frame_ability(sink_max_channels, bitstream),
    }?;
    tracing::info!(
        "audio ability: {} PCM channels, bitstreams {}",
        ability.pcm_channels(),
        ability
            .bitstreams(OutputPreference::Auto)
            .iter()
            .map(|v| match &v.refusal {
                None => format!("{} yes", v.codec.display()),
                Some(why) => format!("{} no ({why})", v.codec.display()),
            })
            .collect::<Vec<_>>()
            .join("; ")
    );
    Ok(ability)
}

pub struct PlayerConfig {
    builder: PlayerBuilder,
    route: PlayerRoute,
    offers: Vec<RouteOffer>,
}

pub enum BuiltPlayer {
    Frames(Box<CorePlayer>),
    Presented(PresentedSession),
}

#[cfg(all(
    target_os = "linux",
    ffmpeg_backend,
    any(feature = "hwmedia", feature = "tv-pipeline")
))]
type Inner = Box<crate::presented::PresentedPlayer>;
#[cfg(not(all(
    target_os = "linux",
    ffmpeg_backend,
    any(feature = "hwmedia", feature = "tv-pipeline")
)))]
type Inner = NoPresentedPlayer;

pub struct PresentedSession(Inner);

#[cfg(not(all(
    target_os = "linux",
    ffmpeg_backend,
    any(feature = "hwmedia", feature = "tv-pipeline")
)))]
mod absent {
    use crate::audio_policy::OutputPreference;
    use crate::player_api::{Aspect, AudioReading, PipelineReading, PlayerEvent, VideoRect};

    pub enum NoPresentedPlayer {}

    impl NoPresentedPlayer {
        pub fn toggle_pause(&mut self) {
            match *self {}
        }
        pub fn seek(&mut self, _delta_secs: f64) {
            match *self {}
        }
        pub fn seek_to(&mut self, _secs: f64) {
            match *self {}
        }
        pub fn set_audio(&mut self, _id: i64) {
            match *self {}
        }
        pub fn stop(&mut self) {
            match *self {}
        }
        pub fn poll(&mut self) -> Vec<PlayerEvent> {
            match *self {}
        }
        pub fn is_running(&self) -> bool {
            match *self {}
        }
        pub fn set_aspect(&mut self, _aspect: Aspect) {
            match *self {}
        }
        pub fn set_video_rect(&mut self, _rect: VideoRect) {
            match *self {}
        }
        pub fn video_size(&self) -> Option<(u32, u32)> {
            match *self {}
        }
        pub fn reading(&self) -> PipelineReading {
            match *self {}
        }
        pub fn audio_reading(&self) -> Option<AudioReading> {
            match *self {}
        }
        pub fn audio_output_changed(&mut self) {
            match *self {}
        }
        pub fn set_audio_preference(&mut self, _preference: OutputPreference) {
            match *self {}
        }
    }
}
#[cfg(not(all(
    target_os = "linux",
    ffmpeg_backend,
    any(feature = "hwmedia", feature = "tv-pipeline")
)))]
use absent::NoPresentedPlayer;

impl PresentedSession {
    pub fn toggle_pause(&mut self) {
        self.0.toggle_pause()
    }
    pub fn seek(&mut self, delta_secs: f64) {
        self.0.seek(delta_secs)
    }
    pub fn seek_to(&mut self, secs: f64) {
        self.0.seek_to(secs)
    }
    pub fn set_audio(&mut self, id: i64) {
        self.0.set_audio(id)
    }
    pub fn stop(&mut self) {
        self.0.stop()
    }
    pub fn poll(&mut self) -> Vec<crate::player_api::PlayerEvent> {
        self.0.poll()
    }
    pub fn is_running(&self) -> bool {
        self.0.is_running()
    }
    pub fn set_aspect(&mut self, aspect: Aspect) {
        self.0.set_aspect(aspect)
    }
    pub fn set_video_rect(&mut self, rect: VideoRect) {
        self.0.set_video_rect(rect)
    }
    pub fn video_size(&self) -> Option<(u32, u32)> {
        self.0.video_size()
    }
    pub fn reading(&self) -> crate::player_api::PipelineReading {
        self.0.reading()
    }
    pub fn audio_reading(&self) -> Option<crate::player_api::AudioReading> {
        self.0.audio_reading()
    }
    pub fn audio_output_changed(&mut self) {
        self.0.audio_output_changed()
    }
    pub fn set_audio_preference(&mut self, preference: OutputPreference) {
        self.0.set_audio_preference(preference)
    }

    #[cfg(all(
        target_os = "linux",
        ffmpeg_backend,
        any(feature = "hwmedia", feature = "tv-pipeline")
    ))]
    pub fn player(&self) -> &crate::presented::PresentedPlayer {
        &self.0
    }
}

impl PlayerConfig {
    pub fn url(&self) -> &str {
        &self.builder.url
    }

    pub fn route(&self) -> PlayerRoute {
        self.route
    }

    pub fn offers(&self) -> &[RouteOffer] {
        &self.offers
    }

    pub fn route_options(&self) -> Vec<PlanOption> {
        self.offers
            .iter()
            .map(|o| PlanOption {
                stage: ROUTE_STAGE.to_string(),
                name: o.route.name().to_string(),
                state: o.state,
                reason: o.reason.clone(),
                cost: None,
            })
            .collect()
    }

    pub fn plan(&self) -> Result<Vec<PlanOption>, String> {
        let mut options = if self.builder.layer.is_some() {
            self.route_options()
        } else {
            Vec::new()
        };
        options.extend(self.source_options()?);
        Ok(options)
    }

    fn source_options(&self) -> Result<Vec<PlanOption>, String> {
        match self.route {
            PlayerRoute::Presented => self.presented_options(),
            PlayerRoute::Frames => self.frame_options(),
        }
    }

    #[cfg(all(target_os = "linux", ffmpeg_backend))]
    fn frame_options(&self) -> Result<Vec<PlanOption>, String> {
        crate::probe::plan_options(
            &self.builder.url,
            &crate::probe::ProbeOptions {
                preference: self.builder.preference,
                sink_max_channels: self.builder.sink_max_channels,
                bitstream: self.builder.bitstream_output.clone(),
                start_secs: f64::from(self.builder.start_secs),
                audio_history: self.builder.audio_history.clone(),
                selection: self.builder.gpu.clone().unwrap_or_default(),
                ..Default::default()
            },
        )
    }

    #[cfg(not(all(target_os = "linux", ffmpeg_backend)))]
    fn frame_options(&self) -> Result<Vec<PlanOption>, String> {
        #[allow(unused_mut)]
        let mut options = vec![PlanOption {
            stage: "Decoder".to_string(),
            name: "The platform's own player".to_string(),
            state: OptionState::Chosen,
            reason: "this platform decodes inside its own player and reports what it chose once it plays".to_string(),
            cost: None,
        }];
        #[cfg(target_os = "android")]
        options.extend(
            crate::android_video::read_device_audio()?
                .options(&self.audio_tracks()?, self.builder.preference),
        );
        Ok(options)
    }

    #[cfg(all(
        target_os = "linux",
        ffmpeg_backend,
        any(feature = "hwmedia", feature = "tv-pipeline")
    ))]
    fn presented_options(&self) -> Result<Vec<PlanOption>, String> {
        let layer = self.builder.layer.as_ref().ok_or("no platform layer")?;
        let (demuxer, decoders) = layer_media(layer);
        let opened = demuxer
            .open(&self.builder.url)
            .map_err(|e| format!("This file cannot be read, the app cannot open it ({e})"))?;
        Ok(crate::presented::options_for(
            &layer.backend,
            decoders.as_ref(),
            opened.info(),
            self.builder.preference,
            &layer.sound(),
        ))
    }

    #[cfg(not(all(
        target_os = "linux",
        ffmpeg_backend,
        any(feature = "hwmedia", feature = "tv-pipeline")
    )))]
    fn presented_options(&self) -> Result<Vec<PlanOption>, String> {
        Err("this build has no platform layer player".to_string())
    }

    #[cfg(target_os = "android")]
    pub fn audio_tracks(&self) -> Result<Vec<TrackFacts>, String> {
        crate::android_video::read_audio_tracks(&self.builder.url)
    }

    #[cfg(not(target_os = "android"))]
    pub fn audio_tracks(&self) -> Result<Vec<TrackFacts>, String> {
        let demuxer = self
            .builder
            .layer
            .as_ref()
            .and_then(|l| l.demuxer.clone())
            .or_else(|| crate::media_backend::default_providers().map(|p| p.demuxer))
            .ok_or("this build has no demuxer")?;
        let opened = demuxer
            .open(&self.builder.url)
            .map_err(|e| format!("This file cannot be read, the app cannot open it ({e})"))?;
        Ok(opened.info().audio_facts())
    }

    pub fn open(self) -> Result<BuiltPlayer, String> {
        match self.route {
            PlayerRoute::Frames => Ok(BuiltPlayer::Frames(Box::new(self.open_frames()))),
            PlayerRoute::Presented => self.open_presented(),
        }
    }

    fn open_frames(self) -> CorePlayer {
        let b = self.builder;
        let mut core = CorePlayer::new(b.url);
        core.pin_decoder(b.pin);
        if b.audio_after_open {
            core.attach_audio_after_open();
        }
        if b.deliver_frames {
            core.deliver_frames();
        }
        core.set_audio_buffer_policy(crate::audio_buffer::AudioBufferPolicy::from_history_file(
            b.audio_history.as_deref(),
        ));
        core.set_audio_preference(b.preference);
        if let Some(output) = b.bitstream_output {
            core.set_bitstream_output(output);
        }
        core.init_decoder();
        core
    }

    #[cfg(all(
        target_os = "linux",
        ffmpeg_backend,
        any(feature = "hwmedia", feature = "tv-pipeline")
    ))]
    fn open_presented(self) -> Result<BuiltPlayer, String> {
        let b = self.builder;
        let layer = b.layer.ok_or("no platform layer")?;
        let (demuxer, decoders) = layer_media(&layer);
        let mut player = crate::presented::PresentedPlayer::new(
            layer.backend.clone(),
            demuxer,
            decoders,
            layer.window.clone(),
            layer.screen,
        );
        if let Some(output) = layer.audio_output.clone() {
            player = player.with_audio_output(Box::new(move |d, h| output(d, h)));
        }
        #[cfg(device_audio_backend)]
        if layer.audio_output.is_none() {
            let policy = crate::audio_buffer::AudioBufferPolicy::from_history_file(
                b.audio_history.as_deref(),
            );
            player = player.with_audio_output(Box::new(move |decoder, handle| {
                crate::packet_audio::PacketAudio::open_device(decoder, handle, &policy)
            }));
        }
        if let Some(clock) = layer.clock.clone() {
            player = player.with_clock(clock);
        }
        if let Some(sound) = layer.sound.clone() {
            player = player.with_sound(sound);
        }
        if let Some(plane) = layer.plane {
            player = player.with_plane(Box::new(SharedPlane(plane)));
        }
        player.set_audio_preference(b.preference);
        player.set_aspect(b.aspect);
        if let Some(rect) = b.rect {
            player.set_video_rect(rect);
        }
        player.start(&b.url, b.start_secs)?;
        Ok(BuiltPlayer::Presented(PresentedSession(Box::new(player))))
    }

    #[cfg(not(all(
        target_os = "linux",
        ffmpeg_backend,
        any(feature = "hwmedia", feature = "tv-pipeline")
    )))]
    fn open_presented(self) -> Result<BuiltPlayer, String> {
        let _ = SharedPlane;
        Err("this build has no platform layer player".to_string())
    }
}
