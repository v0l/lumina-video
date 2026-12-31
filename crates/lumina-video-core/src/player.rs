//! Headless video player (decoder-agnostic, egui-free).
//!
//! [`CorePlayer`] encapsulates the decode pipeline, frame queue, A/V sync,
//! and playback state machine. It is consumed by:
//!
//! - `lumina-video::VideoPlayer` (egui widget wrapper)
//! - `lumina-video-ios` (C FFI for iOS/Swift)
//!
//! CorePlayer is MoQ-agnostic: callers choose the decoder (platform default
//! or MoqDecoder) and pass it via [`CorePlayer::with_decoder`].

use std::sync::Arc;
use std::time::Duration;

use parking_lot::Mutex;
use poll_promise::Promise;

use crate::audio::AudioHandle;
#[cfg(all(
    ffmpeg_backend,
    any(
        all(target_os = "linux", feature = "device-audio"),
        target_os = "macos",
        target_os = "windows"
    )
))]
use crate::frame_queue::AudioThread;
use crate::frame_queue::{DecodeThread, FrameQueue};
use crate::frame_scheduler::FrameScheduler;
#[cfg(target_os = "ios")]
use crate::macos_video::MacOSVideoDecoder;
use crate::sync_metrics::{SyncMetrics, SyncMetricsSnapshot};
use crate::video::{VideoDecoderBackend, VideoError, VideoFrame, VideoMetadata, VideoState};

#[cfg(all(
    ffmpeg_backend,
    any(
        all(target_os = "linux", feature = "device-audio"),
        target_os = "macos",
        target_os = "windows"
    )
))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AudioSelectionRoute {
    AudioWorker,
    Dropped,
    VideoDecoder,
}

#[cfg(all(
    ffmpeg_backend,
    any(
        all(target_os = "linux", feature = "device-audio"),
        target_os = "macos",
        target_os = "windows"
    )
))]
pub(crate) fn audio_selection_route(
    has_audio_worker: bool,
    audio_available: bool,
) -> AudioSelectionRoute {
    match (has_audio_worker, audio_available) {
        (true, true) => AudioSelectionRoute::AudioWorker,
        (true, false) => AudioSelectionRoute::Dropped,
        (false, _) => AudioSelectionRoute::VideoDecoder,
    }
}

#[cfg(all(
    ffmpeg_backend,
    any(
        all(target_os = "linux", feature = "device-audio"),
        target_os = "macos",
        target_os = "windows"
    )
))]
#[cfg(all(
    ffmpeg_backend,
    any(
        all(target_os = "linux", feature = "device-audio"),
        target_os = "macos",
        target_os = "windows"
    )
))]
struct AudioPlan {
    pull: Option<crate::pcm_pull::PcmPull>,
    caps: crate::audio_passthrough::AudioOutputCaps,
    bitstreaming: Option<crate::audio_passthrough::Bitstreaming>,
    policy: crate::audio_buffer::AudioBufferPolicy,
}

#[cfg(all(
    ffmpeg_backend,
    any(
        all(target_os = "linux", feature = "device-audio"),
        target_os = "macos",
        target_os = "windows"
    )
))]
impl AudioPlan {
    fn spawn(
        &self,
        url: &str,
        timeline: crate::frame_queue::VideoTimeline,
        media: Option<crate::media_info::MediaInfoHandle>,
    ) -> Option<AudioThread> {
        match self.pull.clone() {
            Some(pull) => AudioThread::pulled(url, timeline, media, self.policy.clone(), pull),
            None => AudioThread::on_timeline(
                url,
                timeline,
                media,
                self.caps.clone(),
                self.bitstreaming.clone(),
                self.policy.clone(),
            ),
        }
    }
}

#[cfg(all(
    ffmpeg_backend,
    any(
        all(target_os = "linux", feature = "device-audio"),
        target_os = "macos",
        target_os = "windows"
    )
))]
fn transfer_gain(from: &AudioHandle, to: &AudioHandle) {
    to.set_volume(from.volume());
    to.set_muted(from.is_muted());
    to.set_user_delay_ms(from.user_delay_ms());
}

pub(crate) fn ffmpeg_requested(value: Option<&str>) -> bool {
    value.is_some_and(|v| v.eq_ignore_ascii_case("ffmpeg"))
}

/// Returns true if the URL points to a container format supported by AVFoundation.
#[cfg(target_os = "ios")]
fn is_avfoundation_supported_container(url: &str) -> bool {
    let path = url.split('?').next().unwrap_or(url);
    let ext = path
        .rsplit('.')
        .next()
        .map(|e| e.to_lowercase())
        .unwrap_or_default();
    matches!(
        ext.as_str(),
        "mp4" | "m4v" | "mov" | "m4a" | "m3u8" | "ts" | "avi" | "aac" | "mp3" | "wav" | "aiff"
    )
}

/// Headless, egui-free video player.
///
/// Manages the decode pipeline, frame queue, A/V synchronization, and
/// playback state machine. Does NOT handle GPU texture upload or UI —
/// that belongs in the egui layer (`VideoPlayer`).
///
/// # State Machine
///
/// ```text
/// new(url) / with_decoder(decoder)
///   → Loading
///
/// init completes successfully → Ready
/// init fails                  → Error (terminal)
///
/// play()  [Ready/Paused/Ended] → Playing
/// pause() [Playing]            → Paused
/// seek()  [Playing/Paused/Ended] → stays in current state
///
/// EOS detected → Ended
/// ```
pub struct CorePlayer {
    media_info: Option<crate::media_info::MediaInfoHandle>,
    decode_path: Option<crate::decode_path::DecodePathInfo>,
    decode_path_handle: Option<crate::decode_path::DecodePathHandle>,
    speed: f32,
    /// Current playback state
    state: VideoState,
    /// Video metadata (populated after init)
    metadata: Option<VideoMetadata>,
    timeline_origin: Option<Duration>,
    /// Frame queue for decoded frames
    frame_queue: Arc<FrameQueue>,
    /// Background decode thread
    decode_thread: Option<DecodeThread>,
    /// Frame timing and A/V sync
    scheduler: FrameScheduler,
    /// Audio handle for volume/mute control
    audio_handle: AudioHandle,
    /// Audio decode/playback thread (macOS FFmpeg audio)
    #[cfg(all(
        ffmpeg_backend,
        any(
            all(target_os = "linux", feature = "device-audio"),
            target_os = "macos",
            target_os = "windows"
        )
    ))]
    audio_thread: Option<AudioThread>,
    #[cfg(all(
        ffmpeg_backend,
        any(
            all(target_os = "linux", feature = "device-audio"),
            target_os = "macos",
            target_os = "windows"
        )
    ))]
    audio_pull: Option<crate::pcm_pull::PcmPull>,
    #[cfg(all(
        ffmpeg_backend,
        any(
            all(target_os = "linux", feature = "device-audio"),
            target_os = "macos",
            target_os = "windows"
        )
    ))]
    early_audio: Arc<Mutex<Option<AudioThread>>>,
    #[allow(dead_code)]
    audio_settings_changed: bool,
    audio_output: crate::audio_passthrough::AudioOutputCaps,
    audio_preference: crate::audio_policy::OutputPreference,
    audio_buffer_policy: crate::audio_buffer::AudioBufferPolicy,
    #[cfg_attr(
        not(all(
            ffmpeg_backend,
            any(
                all(target_os = "linux", feature = "device-audio"),
                target_os = "macos",
                target_os = "windows"
            )
        )),
        allow(dead_code)
    )]
    bitstream_output: Option<crate::audio_passthrough::BitstreamOutput>,
    /// Whether the player has completed initialization
    initialized: bool,
    /// The URL being played
    url: String,
    variant_height: Option<u32>,
    opened_url: Arc<Mutex<Option<String>>>,
    /// Background thread for async initialization
    init_thread: Option<std::thread::JoinHandle<()>>,
    init_cancel: Arc<std::sync::atomic::AtomicBool>,
    /// Promise for async initialization result
    init_promise: Option<Promise<Result<Box<dyn VideoDecoderBackend + Send>, VideoError>>>,
    decode_pin: crate::decode_open::Pin,
    audio_attached_by_caller: bool,
    pictureless: bool,
    deliver_frames: bool,
    stream_colour: Option<crate::colour::ColourInfo>,
    decode_attempts: Arc<Mutex<Option<Arc<crate::decode_open::Attempts>>>>,
    /// Android player ID for multi-player frame isolation
    #[cfg(target_os = "android")]
    android_player_id: u64,
    /// Linux zero-copy metrics
    #[cfg(target_os = "linux")]
    linux_zero_copy_metrics: Arc<Mutex<Option<Arc<crate::linux_video::ZeroCopyMetrics>>>>,
}

impl CorePlayer {
    /// Creates a new player for the given URL.
    ///
    /// The player starts in [`VideoState::Loading`]. Call [`init_decoder`] to
    /// begin async initialization, then poll with [`check_init_complete`].
    pub fn new(url: impl Into<String>) -> Self {
        let audio_handle = AudioHandle::new();
        let scheduler = FrameScheduler::with_audio_handle(audio_handle.clone());
        Self {
            state: VideoState::Loading,
            media_info: None,
            decode_path: None,
            decode_path_handle: None,
            speed: 1.0,
            metadata: None,
            timeline_origin: None,
            frame_queue: Arc::new(FrameQueue::with_default_capacity()),
            decode_thread: None,
            scheduler,
            audio_handle,
            #[cfg(all(
                ffmpeg_backend,
                any(
                    all(target_os = "linux", feature = "device-audio"),
                    target_os = "macos",
                    target_os = "windows"
                )
            ))]
            audio_thread: None,
            #[cfg(all(
                ffmpeg_backend,
                any(
                    all(target_os = "linux", feature = "device-audio"),
                    target_os = "macos",
                    target_os = "windows"
                )
            ))]
            audio_pull: None,
            #[cfg(all(
                ffmpeg_backend,
                any(
                    all(target_os = "linux", feature = "device-audio"),
                    target_os = "macos",
                    target_os = "windows"
                )
            ))]
            early_audio: Arc::default(),
            audio_settings_changed: false,
            audio_output: crate::audio_passthrough::AudioOutputCaps::default(),
            audio_preference: Default::default(),
            audio_buffer_policy: crate::audio_buffer::AudioBufferPolicy::from_environment(),
            bitstream_output: None,
            initialized: false,
            url: url.into(),
            variant_height: None,
            opened_url: Arc::default(),
            init_thread: None,
            init_cancel: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            init_promise: None,
            decode_pin: crate::decode_open::Pin::Any,
            audio_attached_by_caller: false,
            pictureless: false,
            deliver_frames: false,
            stream_colour: None,
            decode_attempts: Arc::default(),
            #[cfg(target_os = "android")]
            android_player_id: 0,
            #[cfg(target_os = "linux")]
            linux_zero_copy_metrics: Arc::new(Mutex::new(None)),
        }
    }

    /// Creates a player with a pre-created decoder.
    ///
    /// Use this when the caller manages decoder creation (e.g., MoQ).
    /// The player transitions directly to [`VideoState::Ready`].
    pub fn with_decoder(
        url: impl Into<String>,
        decoder: Box<dyn VideoDecoderBackend + Send>,
    ) -> Self {
        let audio_handle = AudioHandle::new();
        let scheduler = FrameScheduler::with_audio_handle(audio_handle.clone());
        let metadata = decoder.metadata().clone();
        let timeline_origin = decoder.timeline_origin();
        let media_info = decoder.media_info();
        let decode_path = Some(decoder.decode_path());
        let decode_path_handle = decoder.decode_path_handle();
        let frame_queue = Arc::new(FrameQueue::with_default_capacity());

        let decode_thread = DecodeThread::new(decoder, Arc::clone(&frame_queue));

        Self {
            state: VideoState::Ready,
            media_info,
            decode_path,
            decode_path_handle,
            speed: 1.0,
            metadata: Some(metadata),
            timeline_origin,
            frame_queue,
            decode_thread: Some(decode_thread),
            scheduler,
            audio_handle,
            #[cfg(all(
                ffmpeg_backend,
                any(
                    all(target_os = "linux", feature = "device-audio"),
                    target_os = "macos",
                    target_os = "windows"
                )
            ))]
            audio_thread: None,
            #[cfg(all(
                ffmpeg_backend,
                any(
                    all(target_os = "linux", feature = "device-audio"),
                    target_os = "macos",
                    target_os = "windows"
                )
            ))]
            audio_pull: None,
            #[cfg(all(
                ffmpeg_backend,
                any(
                    all(target_os = "linux", feature = "device-audio"),
                    target_os = "macos",
                    target_os = "windows"
                )
            ))]
            early_audio: Arc::default(),
            audio_settings_changed: false,
            audio_output: crate::audio_passthrough::AudioOutputCaps::default(),
            audio_preference: Default::default(),
            audio_buffer_policy: crate::audio_buffer::AudioBufferPolicy::from_environment(),
            bitstream_output: None,
            initialized: true,
            url: url.into(),
            variant_height: None,
            opened_url: Arc::default(),
            init_thread: None,
            init_cancel: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            init_promise: None,
            decode_pin: crate::decode_open::Pin::Any,
            audio_attached_by_caller: false,
            pictureless: false,
            deliver_frames: false,
            stream_colour: None,
            decode_attempts: Arc::default(),
            #[cfg(target_os = "android")]
            android_player_id: 0,
            #[cfg(target_os = "linux")]
            linux_zero_copy_metrics: Arc::new(Mutex::new(None)),
        }
    }

    #[cfg(all(
        ffmpeg_backend,
        any(
            all(target_os = "linux", feature = "device-audio"),
            target_os = "macos",
            target_os = "windows"
        )
    ))]
    pub fn set_audio_pull(&mut self, pull: crate::pcm_pull::PcmPull) {
        self.audio_settings_changed = true;
        self.audio_pull = Some(pull);
    }

    pub fn set_audio_output(&mut self, caps: crate::audio_passthrough::AudioOutputCaps) {
        self.audio_settings_changed = true;
        self.audio_output = caps;
    }

    pub fn set_audio_buffer_policy(&mut self, policy: crate::audio_buffer::AudioBufferPolicy) {
        self.audio_settings_changed = true;
        self.audio_buffer_policy = policy;
    }

    pub fn set_bitstream_output(&mut self, output: crate::audio_passthrough::BitstreamOutput) {
        self.audio_settings_changed = true;
        self.bitstream_output = Some(output);
    }

    #[cfg(all(
        ffmpeg_backend,
        any(
            all(target_os = "linux", feature = "device-audio"),
            target_os = "macos",
            target_os = "windows"
        )
    ))]
    fn bitstreaming(&self) -> Option<crate::audio_passthrough::Bitstreaming> {
        self.bitstream_output
            .clone()
            .map(|output| crate::audio_passthrough::Bitstreaming {
                output,
                preference: self.audio_preference,
            })
    }

    pub fn audio_output(&self) -> &crate::audio_passthrough::AudioOutputCaps {
        &self.audio_output
    }

    #[cfg(all(
        ffmpeg_backend,
        any(
            all(target_os = "linux", feature = "device-audio"),
            target_os = "macos",
            target_os = "windows"
        )
    ))]
    pub fn attach_audio(&mut self) -> bool {
        if self.audio_thread.is_some() {
            return true;
        }
        let early = self
            .early_audio
            .lock()
            .take()
            .filter(|_| !self.audio_settings_changed);
        let audio_thread = early.or_else(|| {
            let timeline = crate::frame_queue::VideoTimeline {
                start_time: self.metadata.as_ref().and_then(|m| m.start_time),
                origin: self.timeline_origin,
            };
            self.audio_plan()
                .spawn(&self.audio_url(), timeline, self.media_info.clone())
        });
        let Some(audio_thread) = audio_thread else {
            return false;
        };
        transfer_gain(&self.audio_handle, &audio_thread.handle());
        audio_thread.set_speed(self.speed);
        self.audio_handle = audio_thread.handle();
        self.scheduler.set_audio_handle(self.audio_handle.clone());
        self.audio_thread = Some(audio_thread);
        true
    }

    #[cfg(all(
        ffmpeg_backend,
        any(
            all(target_os = "linux", feature = "device-audio"),
            target_os = "macos",
            target_os = "windows"
        )
    ))]
    fn audio_plan(&self) -> AudioPlan {
        AudioPlan {
            pull: self.audio_pull.clone(),
            caps: self.audio_output.clone(),
            bitstreaming: self.bitstreaming(),
            policy: self.audio_buffer_policy.clone(),
        }
    }

    #[cfg(not(all(
        ffmpeg_backend,
        any(
            all(target_os = "linux", feature = "device-audio"),
            target_os = "macos",
            target_os = "windows"
        )
    )))]
    pub fn attach_audio(&mut self) -> bool {
        self.audio_handle.is_available()
    }

    pub fn stream_colour(&self) -> Option<crate::colour::ColourInfo> {
        self.stream_colour.clone()
    }

    /// Starts async initialization of the decoder.
    ///
    /// Spawns a background thread to open the video and prepare for playback.
    /// Poll with [`check_init_complete`] to detect when init finishes.
    ///
    /// On macOS, AVPlayer requires main thread initialization, so the macOS
    /// decoder is created synchronously before spawning the background thread.
    pub fn init_decoder(&mut self) {
        if self.initialized || self.init_thread.is_some() {
            return;
        }

        let url = self.url.clone();
        let variant_height = self.variant_height;
        let opened_url = Arc::clone(&self.opened_url);
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        let _ = (&variant_height, &opened_url);
        #[cfg(all(
            ffmpeg_backend,
            any(
                all(target_os = "linux", feature = "device-audio"),
                target_os = "macos"
            )
        ))]
        let early_audio = (!self.audio_attached_by_caller).then(|| {
            self.audio_settings_changed = false;
            (self.audio_plan(), Arc::clone(&self.early_audio))
        });
        let init_cancel = Arc::clone(&self.init_cancel);
        let decode_pin = self.decode_pin.clone();
        let decode_attempts = Arc::clone(&self.decode_attempts);
        let deliver_frames = self.deliver_frames;
        let audio_preference = self.audio_preference;
        let _ = (deliver_frames, audio_preference);
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        let _ = (&init_cancel, &decode_pin, &decode_attempts);
        #[cfg(all(
            ffmpeg_backend,
            any(
                all(target_os = "linux", feature = "device-audio"),
                target_os = "macos",
                target_os = "windows"
            )
        ))]
        let pictureless_cancel = Arc::clone(&init_cancel);
        let (sender, promise) = Promise::new();
        self.init_promise = Some(promise);

        #[cfg(target_os = "ios")]
        let ios_decoder_result: Option<Result<MacOSVideoDecoder, VideoError>> = {
            if is_avfoundation_supported_container(&url) {
                tracing::info!("Initializing iOS VideoToolbox decoder (dispatching to main queue)");
                let url_clone = url.clone();
                Some(dispatch2::run_on_main(move |_mtm| {
                    MacOSVideoDecoder::new(&url_clone)
                }))
            } else {
                None
            }
        };

        let handle = std::thread::spawn(move || {
            #[cfg(target_os = "ios")]
            let result: Result<Box<dyn VideoDecoderBackend + Send>, VideoError> = {
                match ios_decoder_result {
                    Some(Ok(d)) => {
                        tracing::info!("Using iOS VideoToolbox hardware decoder");
                        Ok(Box::new(d) as Box<dyn VideoDecoderBackend + Send>)
                    }
                    Some(Err(e)) => Err(e),
                    None => Err(VideoError::DecoderInit(format!(
                        "Unsupported container format on iOS: {}",
                        url
                    ))),
                }
            };

            #[cfg(target_os = "android")]
            let result: Result<Box<dyn VideoDecoderBackend + Send>, VideoError> = {
                use crate::android_video::AndroidVideoDecoder;
                tracing::info!(
                    "Using Android ExoPlayer decoder for {}",
                    crate::media_info::redact_credentials(&url)
                );
                AndroidVideoDecoder::with_audio_preference(&url, audio_preference)
                    .map(|d| {
                        if deliver_frames {
                            d.delivering_frames()
                        } else {
                            d
                        }
                    })
                    .map(|d| Box::new(d) as Box<dyn VideoDecoderBackend + Send>)
            };

            #[cfg(any(target_os = "linux", target_os = "macos"))]
            let result: Result<Box<dyn VideoDecoderBackend + Send>, VideoError> = {
                #[cfg(ffmpeg_backend)]
                let url = crate::hls_stream::keep_master(
                    &url,
                    crate::media_backend::REQUEST_DEADLINE,
                    Arc::clone(&init_cancel),
                );
                let url = crate::hls_open::with_wanted_height(&url, variant_height);
                *opened_url.lock() = Some(url.clone());
                let demuxed = |_video: &crate::media_decoder::Demuxed| {
                    #[cfg(all(
                        ffmpeg_backend,
                        any(
                            all(target_os = "linux", feature = "device-audio"),
                            target_os = "macos"
                        )
                    ))]
                    if let Some((plan, slot)) = early_audio
                        .as_ref()
                        .filter(|_| !_video.media.snapshot().audio_tracks.is_empty())
                    {
                        let timeline = crate::frame_queue::VideoTimeline {
                            start_time: None,
                            origin: Some(_video.origin),
                        };
                        *slot.lock() = plan.spawn(
                            &crate::hls_open::with_join(&url, _video.joined),
                            timeline,
                            Some(_video.media.clone()),
                        );
                    }
                };
                match crate::decode_open::open_session_announcing(
                    &url,
                    &decode_pin,
                    Arc::clone(&init_cancel),
                    demuxed,
                ) {
                    Ok(opened) => {
                        #[cfg(all(
                            ffmpeg_backend,
                            any(
                                all(target_os = "linux", feature = "device-audio"),
                                target_os = "macos"
                            )
                        ))]
                        if let Some((_, slot)) = &early_audio {
                            if let Some(audio) = slot.lock().as_ref() {
                                audio.wait_until_audible(&init_cancel);
                            }
                        }
                        *decode_attempts.lock() = Some(opened.attempts);
                        Ok(Box::new(opened.decoder) as Box<dyn VideoDecoderBackend + Send>)
                    }
                    Err(e) => {
                        #[cfg(all(
                            ffmpeg_backend,
                            any(
                                all(target_os = "linux", feature = "device-audio"),
                                target_os = "macos"
                            )
                        ))]
                        if let Some((_, slot)) = &early_audio {
                            slot.lock().take();
                        }
                        Err(VideoError::DecoderInit(e))
                    }
                }
            };

            #[cfg(target_os = "windows")]
            let result: Result<Box<dyn VideoDecoderBackend + Send>, VideoError> = {
                let force_ffmpeg =
                    ffmpeg_requested(std::env::var("LUMINA_VIDEO_BACKEND").ok().as_deref());
                let ffmpeg =
                    |reason: &str| -> Result<Box<dyn VideoDecoderBackend + Send>, VideoError> {
                        tracing::info!("Using FFmpeg on Windows: {reason}");
                        #[cfg(ffmpeg_backend)]
                        {
                            crate::video_decoder::FfmpegDecoder::new(&url)
                                .map(|d| Box::new(d) as Box<dyn VideoDecoderBackend + Send>)
                        }
                        #[cfg(not(ffmpeg_backend))]
                        {
                            Err(VideoError::DecoderInit(format!(
                                "no FFmpeg backend built: {reason}"
                            )))
                        }
                    };
                #[cfg(feature = "windows-native-video")]
                {
                    use crate::windows_video::WindowsVideoDecoder;
                    if force_ffmpeg {
                        ffmpeg("requested by LUMINA_VIDEO_BACKEND")
                    } else {
                        match WindowsVideoDecoder::open(&url) {
                            Ok(d) => Ok(Box::new(d) as Box<dyn VideoDecoderBackend + Send>),
                            Err(e) => ffmpeg(&format!("Media Foundation failed: {e}")),
                        }
                    }
                }
                #[cfg(not(feature = "windows-native-video"))]
                {
                    let _ = force_ffmpeg;
                    ffmpeg("windows-native-video is not enabled")
                }
            };

            #[cfg(not(any(
                target_os = "android",
                target_os = "ios",
                target_os = "linux",
                target_os = "macos",
                target_os = "windows",
            )))]
            let result: Result<Box<dyn VideoDecoderBackend + Send>, VideoError> = {
                let _ = &url;
                Err(VideoError::DecoderInit(
                    "No video decoder available for this platform".to_string(),
                ))
            };

            #[cfg(all(
                ffmpeg_backend,
                any(
                    all(target_os = "linux", feature = "device-audio"),
                    target_os = "macos",
                    target_os = "windows"
                )
            ))]
            let result = result.or_else(|e| {
                crate::audio_only::Pictureless::probe(&url, pictureless_cancel)
                    .map(|d| Box::new(d) as Box<dyn VideoDecoderBackend + Send>)
                    .ok_or(e)
            });

            sender.send(result);
        });

        self.init_thread = Some(handle);
    }

    /// Checks if async initialization is complete and finishes setup.
    ///
    /// Returns `true` if initialization is complete (success or error).
    pub fn check_init_complete(&mut self) -> bool {
        if self.initialized {
            return true;
        }

        let is_ready = self
            .init_promise
            .as_ref()
            .is_some_and(|p| p.ready().is_some());

        if !is_ready {
            return false;
        }

        let Some(promise) = self.init_promise.take() else {
            return false;
        };

        let Ok(result) = promise.try_take() else {
            self.state = VideoState::Error(VideoError::Generic("Init thread crashed".into()));
            self.init_thread = None;
            return true;
        };

        match result {
            Ok(decoder) => {
                let metadata = decoder.metadata().clone();
                self.timeline_origin = decoder.timeline_origin();
                self.media_info = decoder.media_info();
                self.decode_path = Some(decoder.decode_path());
                self.decode_path_handle = decoder.decode_path_handle();
                self.stream_colour = decoder.stream_colour();
                self.metadata = Some(metadata.clone());
                self.pictureless = decoder.is_pictureless();
                self.scheduler.set_pictureless(self.pictureless);

                let uses_native_audio = decoder.handles_audio_internally();

                #[cfg(target_os = "android")]
                {
                    self.android_player_id = decoder.android_player_id();
                }

                let decoder_audio_handle = decoder.audio_handle();

                if uses_native_audio {
                    if let Some(ref ah) = decoder_audio_handle {
                        self.audio_handle = ah.clone();
                    }
                    self.audio_handle.set_available(true);
                    self.scheduler.set_audio_handle(self.audio_handle.clone());
                    self.scheduler
                        .set_player_paced(cfg!(any(target_os = "android", target_os = "ios")));
                    tracing::info!("Native audio enabled (decoder handles audio internally)");
                }

                let frame_queue = Arc::clone(&self.frame_queue);

                #[cfg(any(
                    target_os = "android",
                    target_os = "macos",
                    target_os = "ios",
                    target_os = "linux"
                ))]
                let decode_thread = if uses_native_audio {
                    DecodeThread::with_audio_handle(
                        decoder,
                        frame_queue,
                        Some(self.audio_handle.clone()),
                    )
                } else {
                    DecodeThread::new(decoder, frame_queue)
                };

                #[cfg(not(any(
                    target_os = "android",
                    target_os = "macos",
                    target_os = "ios",
                    target_os = "linux"
                )))]
                let decode_thread = DecodeThread::new(decoder, frame_queue);

                self.decode_thread = Some(decode_thread);

                // Start FFmpeg audio thread on macOS if decoder doesn't handle audio
                #[cfg(all(
                    ffmpeg_backend,
                    any(
                        all(target_os = "linux", feature = "device-audio"),
                        target_os = "macos",
                        target_os = "windows"
                    )
                ))]
                if !uses_native_audio && !self.audio_attached_by_caller && self.attach_audio() {
                    tracing::info!(
                        "FFmpeg audio playback initialized for {}",
                        crate::media_info::redact_credentials(&self.url)
                    );
                }

                self.state = VideoState::Ready;
                self.initialized = true;
                self.init_thread = None;
                true
            }
            Err(e) => {
                self.state = VideoState::Error(e);
                self.init_thread = None;
                self.initialized = true;
                true
            }
        }
    }

    pub fn is_pictureless(&self) -> bool {
        self.pictureless
    }

    /// Returns whether the player has completed initialization.
    pub fn is_initialized(&self) -> bool {
        self.initialized
    }

    /// Returns whether initialization is in progress.
    pub fn is_init_pending(&self) -> bool {
        self.init_thread.is_some()
    }

    // =========================================================================
    // Playback control
    // =========================================================================

    /// Starts or resumes playback.
    ///
    /// Preserves the current mute state. Use [`play_with_muted`] to set an
    /// explicit mute state at the same time.
    fn restart_if_ended(&mut self) {
        if matches!(self.state, VideoState::Ended) {
            self.seek(Duration::ZERO);
        }
    }

    pub fn play(&mut self) {
        self.restart_if_ended();
        if let Some(ref thread) = self.decode_thread {
            #[cfg(any(
                target_os = "android",
                target_os = "ios",
                target_os = "linux",
                target_os = "macos",
                target_os = "windows"
            ))]
            thread.set_muted(self.audio_handle.is_muted());
            thread.play();
            self.scheduler.start();
            self.state = VideoState::Playing {
                position: self.scheduler.position(),
            };
            #[cfg(all(
                ffmpeg_backend,
                any(
                    all(target_os = "linux", feature = "device-audio"),
                    target_os = "macos",
                    target_os = "windows"
                )
            ))]
            if let Some(ref audio_thread) = self.audio_thread {
                audio_thread.play();
            }
        }
    }

    /// Starts playback with a specific mute state.
    pub fn play_with_muted(&mut self, muted: bool) {
        self.restart_if_ended();
        self.audio_handle.set_muted(muted);
        if let Some(ref thread) = self.decode_thread {
            #[cfg(any(
                target_os = "android",
                target_os = "ios",
                target_os = "linux",
                target_os = "macos",
                target_os = "windows"
            ))]
            thread.set_muted(muted);
            thread.play();
            self.scheduler.start();
            self.state = VideoState::Playing {
                position: self.scheduler.position(),
            };
            #[cfg(all(
                ffmpeg_backend,
                any(
                    all(target_os = "linux", feature = "device-audio"),
                    target_os = "macos",
                    target_os = "windows"
                )
            ))]
            if let Some(ref audio_thread) = self.audio_thread {
                audio_thread.play();
            }
        }
    }

    /// Pauses playback.
    pub fn pause(&mut self) {
        if let Some(ref thread) = self.decode_thread {
            thread.pause();
            self.scheduler.pause();
            self.state = VideoState::Paused {
                position: self.scheduler.position(),
            };
            #[cfg(all(
                ffmpeg_backend,
                any(
                    all(target_os = "linux", feature = "device-audio"),
                    target_os = "macos",
                    target_os = "windows"
                )
            ))]
            if let Some(ref audio_thread) = self.audio_thread {
                audio_thread.pause();
            }
        }
    }

    /// Seeks to a specific position.
    pub fn seek(&mut self, position: Duration) {
        if self.media_info().seek_refused {
            tracing::info!("seek to {position:?} refused: a live stream cannot seek");
            return;
        }
        if position == Duration::ZERO {
            tracing::debug!("Seek to ZERO requested from state={:?}", self.state,);
        }

        if matches!(self.state, VideoState::Ended) {
            self.pause();
        }

        if let Some(ref thread) = self.decode_thread {
            thread.seek(position);
            self.scheduler.seek(position);
            if self.is_pictureless() {
                self.audio_handle.update_status(|s| s.ended = false);
                self.audio_handle.set_audio_stalled(false);
            }

            #[cfg(all(
                ffmpeg_backend,
                any(
                    all(target_os = "linux", feature = "device-audio"),
                    target_os = "macos",
                    target_os = "windows"
                )
            ))]
            if let Some(ref audio_thread) = self.audio_thread {
                audio_thread.seek(position);
            }

            match self.state {
                VideoState::Playing { .. } => {
                    self.state = VideoState::Playing { position };
                }
                VideoState::Paused { .. } => {
                    self.state = VideoState::Paused { position };
                }
                VideoState::Ended => {
                    self.state = VideoState::Paused { position };
                }
                _ => {}
            }
        }
    }

    /// Toggles between play and pause.
    pub fn toggle_playback(&mut self) {
        match self.state {
            VideoState::Playing { .. } => self.pause(),
            VideoState::Paused { .. } | VideoState::Ready | VideoState::Ended => self.play(),
            _ => {}
        }
    }

    // =========================================================================
    // State queries
    // =========================================================================

    /// Returns the current playback state.
    pub fn state(&self) -> &VideoState {
        &self.state
    }

    /// Sets the state (used by the egui layer for EOS/loop handling).
    pub fn set_state(&mut self, state: VideoState) {
        if matches!(state, VideoState::Ended) {
            self.pause();
        }
        self.state = state;
    }

    /// Returns the video metadata if available.
    pub fn metadata(&self) -> Option<&VideoMetadata> {
        self.metadata.as_ref()
    }

    /// Returns the current playback position.
    pub fn position(&self) -> Duration {
        self.scheduler.position()
    }

    /// Returns the video duration if known.
    pub fn duration(&self) -> Option<Duration> {
        if let Some(ref thread) = self.decode_thread {
            if let Some(dur) = thread.duration() {
                return Some(dur);
            }
        }
        self.metadata.as_ref().and_then(|m| m.duration)
    }

    /// Returns true if the video is currently playing.
    pub fn is_playing(&self) -> bool {
        self.scheduler.is_playing()
    }

    /// Returns true if playback has been requested (even if waiting for first frame).
    pub fn is_playback_requested(&self) -> bool {
        self.scheduler.is_playback_requested()
    }

    /// Returns the A/V sync metrics tracker.
    pub fn sync_metrics(&self) -> &SyncMetrics {
        self.scheduler.sync_metrics()
    }

    /// Returns a snapshot of current A/V sync metrics.
    pub fn sync_metrics_snapshot(&self) -> SyncMetricsSnapshot {
        self.scheduler.sync_metrics().snapshot()
    }

    /// Returns the audio handle for volume/mute control.
    pub fn audio_handle(&self) -> &AudioHandle {
        &self.audio_handle
    }

    pub fn audio_tap(&self, capacity_frames: usize) -> crate::audio_tap::AudioTap {
        self.audio_handle.audio_tap(capacity_frames)
    }

    /// Swaps the audio handle (used by MoQ late-binding in VideoPlayer).
    pub fn set_audio_handle(&mut self, ah: AudioHandle) {
        self.audio_handle = ah;
    }

    /// Returns the frame scheduler (for audio handle binding).
    pub fn scheduler(&self) -> &FrameScheduler {
        &self.scheduler
    }

    /// Returns a mutable reference to the frame scheduler.
    pub fn scheduler_mut(&mut self) -> &mut FrameScheduler {
        &mut self.scheduler
    }

    /// Returns the frame queue.
    pub fn frame_queue(&self) -> &Arc<FrameQueue> {
        &self.frame_queue
    }

    pub fn stop_and_join_threads(&mut self) {
        if let Some(ref mut thread) = self.decode_thread {
            thread.stop();
        }
        #[cfg(all(
            ffmpeg_backend,
            any(
                all(target_os = "linux", feature = "device-audio"),
                target_os = "macos",
                target_os = "windows"
            )
        ))]
        if let Some(mut audio_thread) = self.audio_thread.take() {
            audio_thread.stop_and_join();
        }
        if let Some(handle) = self.init_thread.take() {
            self.init_cancel
                .store(true, std::sync::atomic::Ordering::Release);
            let _ = handle.join();
        }
    }

    /// Returns the decode thread if active.
    pub fn decode_thread(&self) -> Option<&DecodeThread> {
        self.decode_thread.as_ref()
    }

    /// Returns the URL being played.
    pub fn url(&self) -> &str {
        &self.url
    }

    pub fn set_variant_height(&mut self, height: Option<u32>) {
        self.variant_height = height;
    }

    #[cfg(any(target_os = "android", target_os = "ios"))]
    fn apply_wanted_height(&mut self) {
        let Some(wanted) = self.variant_height else {
            return;
        };
        let variants = self.media_info().variants;
        let Some(i) = crate::media_info::variant_of_height(&variants, wanted) else {
            return;
        };
        self.variant_height = None;
        self.select_variant(Some(variants[i].index));
    }

    #[cfg(all(
        ffmpeg_backend,
        any(
            all(target_os = "linux", feature = "device-audio"),
            target_os = "macos",
            target_os = "windows"
        )
    ))]
    fn audio_url(&self) -> String {
        self.opened_url
            .lock()
            .clone()
            .unwrap_or_else(|| crate::hls_open::with_wanted_height(&self.url, self.variant_height))
    }

    // =========================================================================
    // Frame retrieval
    // =========================================================================

    /// Gets the next frame to display from the scheduler.
    ///
    /// Returns `None` if no frame is ready. Updates internal position tracking.
    pub fn poll_frame(&mut self) -> Option<Arc<VideoFrame>> {
        self.sync_speed();
        self.scheduler.set_frame_period(self.frame_rate());
        let frame = self.scheduler.get_next_frame(&self.frame_queue);
        self.track_position(frame.as_deref());
        frame.filter(|f| !f.is_placeholder())
    }

    pub fn poll_new_frame(&mut self) -> Option<Arc<VideoFrame>> {
        self.sync_speed();
        self.scheduler.set_frame_period(self.frame_rate());
        let frame = self.scheduler.next_new_frame(&self.frame_queue);
        self.track_position(frame.as_deref());
        frame.filter(|f| !f.is_placeholder())
    }

    fn track_position(&mut self, frame: Option<&VideoFrame>) {
        if let Some(f) = frame {
            match self.state {
                VideoState::Playing { .. } => {
                    self.state = VideoState::Playing { position: f.pts };
                }
                VideoState::Paused { .. } => {
                    self.state = VideoState::Paused { position: f.pts };
                }
                VideoState::Ready | VideoState::Buffering { .. } | VideoState::Loading => {
                    self.state = VideoState::Playing { position: f.pts };
                }
                VideoState::Ended | VideoState::Error(_) => {}
            }
        }
    }

    /// Peeks at the next frame without removing it from the queue.
    pub fn peek_frame(&self) -> Option<VideoFrame> {
        self.frame_queue.peek()
    }

    /// Returns true if the frame queue has reached end-of-stream.
    pub fn is_eos(&self) -> bool {
        if self.is_pictureless() {
            return self.audio_handle.status().ended && self.audio_handle.is_audio_stalled();
        }
        self.frame_queue.is_eos()
    }

    /// Returns true if the frame queue is empty.
    pub fn is_queue_empty(&self) -> bool {
        self.frame_queue.is_empty()
    }

    // =========================================================================
    // Metadata sync
    // =========================================================================

    /// Syncs metadata from the decode thread (dynamic values like lazy macOS AVPlayer metadata).
    pub fn sync_metadata_from_decode_thread(&mut self) {
        self.sync_speed();
        #[cfg(any(target_os = "android", target_os = "ios"))]
        self.apply_wanted_height();
        let Some(ref thread) = self.decode_thread else {
            return;
        };
        let Some(ref mut metadata) = self.metadata else {
            return;
        };

        if let Some(dur) = thread.duration() {
            metadata.duration = Some(dur);
        }
        if let Some((w, h)) = thread.dimensions() {
            if w > 1 && h > 1 {
                metadata.width = w;
                metadata.height = h;
            }
        }
        if let Some(fps) = thread.frame_rate() {
            if fps > 0.0 {
                metadata.frame_rate = fps;
            }
        }
    }

    /// Returns the video dimensions (width, height).
    pub fn dimensions(&self) -> Option<(u32, u32)> {
        if let Some(ref thread) = self.decode_thread {
            if let Some(dims) = thread.dimensions() {
                return Some(dims);
            }
        }
        self.metadata.as_ref().map(|m| (m.width, m.height))
    }

    /// Returns the video frame rate.
    pub fn frame_rate(&self) -> Option<f32> {
        if let Some(ref thread) = self.decode_thread {
            if let Some(fps) = thread.frame_rate() {
                return Some(fps);
            }
        }
        self.metadata.as_ref().map(|m| m.frame_rate)
    }

    /// Returns the current buffering percentage (0-100).
    pub fn buffering_percent(&self) -> i32 {
        if self.is_pictureless() {
            return 100;
        }
        if let Some(ref thread) = self.decode_thread {
            thread.buffering_percent()
        } else {
            100
        }
    }

    /// Returns whether there's an audio stall.
    pub fn is_audio_stall(&self) -> bool {
        self.scheduler.is_audio_stall()
    }

    // =========================================================================
    // Platform-specific accessors
    // =========================================================================

    /// Returns the Android player ID.
    #[cfg(target_os = "android")]
    pub fn android_player_id(&self) -> u64 {
        self.android_player_id
    }

    /// Returns Linux zero-copy metrics snapshot.
    #[cfg(target_os = "linux")]
    pub fn linux_zero_copy_metrics(
        &self,
    ) -> Option<crate::linux_video::LinuxZeroCopyMetricsSnapshot> {
        self.linux_zero_copy_metrics
            .lock()
            .as_ref()
            .map(|metrics| metrics.snapshot())
    }

    // =========================================================================
    // Audio control
    // =========================================================================

    /// Sets the muted state and syncs to the decode thread.
    pub fn set_muted(&mut self, muted: bool) {
        self.audio_handle.set_muted(muted);
        #[cfg(any(
            target_os = "android",
            target_os = "ios",
            target_os = "linux",
            target_os = "macos",
            target_os = "windows"
        ))]
        if let Some(ref thread) = self.decode_thread {
            thread.set_muted(muted);
        }
    }

    pub fn decode_path(&self) -> Option<crate::decode_path::DecodePathInfo> {
        match &self.decode_path_handle {
            Some(handle) => Some(handle.get()),
            None => self.decode_path.clone(),
        }
    }

    pub fn pin_decoder(&mut self, pin: crate::decode_open::Pin) {
        self.decode_pin = pin;
    }

    pub fn attach_audio_after_open(&mut self) {
        self.audio_attached_by_caller = true;
    }

    pub fn deliver_frames(&mut self) {
        self.deliver_frames = true;
    }

    pub fn decoder_pick(&self) -> Option<crate::decode_open::DecoderPick> {
        let info = self.decode_path()?;
        let attempts = self
            .decode_attempts
            .lock()
            .as_ref()
            .map(|a| a.list())
            .unwrap_or_default();
        Some(crate::decode_open::pick_of(&info, attempts))
    }

    pub fn media_info(&self) -> crate::media_info::MediaInfo {
        self.media_info
            .as_ref()
            .map(|m| m.snapshot())
            .unwrap_or_default()
    }

    pub fn variant_switches(&self) -> crate::media_info::VariantSwitches {
        self.media_info
            .as_ref()
            .map(|m| m.variant_switches())
            .unwrap_or_default()
    }

    pub fn embedded_cues_at(&self, position: Duration) -> Vec<crate::media_info::EmbeddedCue> {
        self.media_info
            .as_ref()
            .map(|m| m.cues_at(position))
            .unwrap_or_default()
    }

    pub fn embedded_subtitle_at(&self, position: Duration) -> Option<String> {
        self.media_info.as_ref().and_then(|m| m.cue_at(position))
    }

    pub fn select_audio_track(&mut self, index: u32) {
        #[cfg(all(
            ffmpeg_backend,
            any(
                all(target_os = "linux", feature = "device-audio"),
                target_os = "macos",
                target_os = "windows"
            )
        ))]
        if let Some(ref audio_thread) = self.audio_thread {
            if audio_selection_route(true, self.audio_handle.is_available())
                == AudioSelectionRoute::AudioWorker
            {
                audio_thread.select_audio(index);
            }
            return;
        }
        if let Some(ref thread) = self.decode_thread {
            thread.select_audio(index);
        }
    }

    pub fn select_subtitle_track(&mut self, index: Option<u32>) {
        if let Some(ref thread) = self.decode_thread {
            thread.select_subtitle(index);
        }
    }

    pub fn select_variant(&mut self, index: Option<u32>) {
        if let Some(ref thread) = self.decode_thread {
            thread.select_variant(index);
        }
    }

    pub fn set_speed(&mut self, speed: f32) {
        if !speed.is_finite() || !(0.25..=4.0).contains(&speed) {
            return;
        }
        if let Some(ref thread) = self.decode_thread {
            thread.set_speed(speed);
        }
        #[cfg(all(
            ffmpeg_backend,
            any(
                all(target_os = "linux", feature = "device-audio"),
                target_os = "macos",
                target_os = "windows"
            )
        ))]
        if let Some(ref audio_thread) = self.audio_thread {
            audio_thread.set_speed(speed);
        }
    }

    pub fn sync_speed(&mut self) {
        let Some(ref thread) = self.decode_thread else {
            return;
        };
        let accepted = thread.accepted_speed();
        if accepted != self.speed && self.scheduler.set_rate(accepted) {
            self.speed = accepted;
            #[cfg(all(
                ffmpeg_backend,
                any(
                    all(target_os = "linux", feature = "device-audio"),
                    target_os = "macos",
                    target_os = "windows"
                )
            ))]
            if let Some(ref audio_thread) = self.audio_thread {
                audio_thread.set_speed(accepted);
            }
        }
    }

    pub fn speed(&self) -> f32 {
        self.speed
    }

    pub fn audio_out(&self) -> Option<crate::player_api::AudioOut> {
        self.media_info
            .as_ref()
            .and_then(|m| m.audio_out())
            .or_else(|| self.audio_handle.pcm_out())
    }

    pub fn player_error(&self) -> Option<String> {
        self.media_info.as_ref().and_then(|m| m.player_error())
    }

    pub fn set_audio_preference(&mut self, preference: crate::audio_policy::OutputPreference) {
        self.audio_settings_changed = true;
        self.audio_preference = preference;
        if let Some(ref decode_thread) = self.decode_thread {
            decode_thread.set_audio_preference(preference);
        }
    }

    /// Sets volume and syncs to the decode thread.
    pub fn set_volume(&mut self, volume: u32) {
        self.audio_handle.set_volume(volume);
        #[cfg(any(
            target_os = "android",
            target_os = "ios",
            target_os = "linux",
            target_os = "macos",
            target_os = "windows"
        ))]
        if let Some(ref decode_thread) = self.decode_thread {
            decode_thread.set_volume(volume as f32 / 100.0);
        }
    }

    fn stop(&mut self) {
        self.stop_and_join_threads();
    }
}

impl Drop for CorePlayer {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::media_info::MediaInfoHandle;
    use crate::video::{
        CpuFrame, DecodedFrame, PixelFormat, Plane, VideoDecoderBackend, VideoError, VideoMetadata,
    };
    use std::time::Instant;

    struct FakeDecoder {
        metadata: VideoMetadata,
        info: Option<MediaInfoHandle>,
        max_speed: Option<f32>,
        preference: Arc<Mutex<Option<crate::audio_policy::OutputPreference>>>,
    }

    impl FakeDecoder {
        fn new(info: Option<MediaInfoHandle>, max_speed: Option<f32>) -> Self {
            Self {
                metadata: VideoMetadata {
                    width: 10,
                    height: 10,
                    duration: Some(Duration::from_secs(10)),
                    frame_rate: 25.0,
                    codec: "fake".into(),
                    pixel_aspect_ratio: 1.0,
                    start_time: None,
                },
                info,
                max_speed,
                preference: Default::default(),
            }
        }
    }

    impl VideoDecoderBackend for FakeDecoder {
        fn open(_url: &str) -> Result<Self, VideoError> {
            Ok(Self::new(None, None))
        }

        fn decode_next(&mut self) -> Result<Option<crate::video::VideoFrame>, VideoError> {
            let plane = Plane {
                data: vec![128; 100],
                stride: 10,
            };
            let cpu = CpuFrame::new(PixelFormat::Yuv420p, 10, 10, vec![plane]);
            Ok(Some(crate::video::VideoFrame::new(
                Duration::ZERO,
                DecodedFrame::Cpu(cpu),
            )))
        }

        fn seek(&mut self, _position: Duration) -> Result<(), VideoError> {
            Ok(())
        }

        fn metadata(&self) -> &VideoMetadata {
            &self.metadata
        }

        fn media_info(&self) -> Option<MediaInfoHandle> {
            self.info.clone()
        }

        fn set_audio_preference(
            &mut self,
            preference: crate::audio_policy::OutputPreference,
        ) -> Result<(), VideoError> {
            *self.preference.lock() = Some(preference);
            Ok(())
        }

        fn set_speed(&mut self, speed: f32) -> Result<(), VideoError> {
            match self.max_speed {
                Some(max) if speed <= max => Ok(()),
                _ => Err(VideoError::Generic("rejected".into())),
            }
        }
    }

    fn settle(player: &mut CorePlayer, want: f32) -> bool {
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline {
            player.sync_speed();
            if player.speed() == want {
                return true;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        false
    }

    #[test]
    fn the_clock_stops_when_playback_ends() {
        let mut player =
            CorePlayer::with_decoder("fake://", Box::new(FakeDecoder::new(None, None)));
        player.play();
        assert!(player.is_playback_requested());
        player.set_state(VideoState::Ended);
        assert!(!player.is_playback_requested());
        assert!(!player.is_playing());
        assert!(matches!(player.state(), VideoState::Ended));
    }

    #[test]
    fn playing_again_after_a_live_stream_ended_does_not_seek_it() {
        for (seek_refused, expected) in [(true, 9), (false, 0)] {
            let info = MediaInfoHandle::new();
            let mut player = CorePlayer::with_decoder(
                "fake://",
                Box::new(FakeDecoder::new(Some(info.clone()), None)),
            );
            player.seek(Duration::from_secs(9));
            info.update(|m| m.seek_refused = seek_refused);
            player.set_state(VideoState::Ended);
            player.restart_if_ended();
            assert_eq!(
                player.position(),
                Duration::from_secs(expected),
                "seek refused: {seek_refused}"
            );
        }
    }

    #[test]
    fn a_seek_the_stream_refuses_leaves_the_clock_alone() {
        for (seek_refused, expected) in [(true, 0), (false, 9)] {
            let info = MediaInfoHandle::new();
            info.update(|m| m.seek_refused = seek_refused);
            let mut player =
                CorePlayer::with_decoder("fake://", Box::new(FakeDecoder::new(Some(info), None)));
            player.seek(Duration::from_secs(9));
            assert_eq!(
                player.position(),
                Duration::from_secs(expected),
                "seek refused: {seek_refused}"
            );
        }
    }

    #[test]
    fn with_decoder_keeps_media_info() {
        let info = MediaInfoHandle::new();
        info.update(|m| m.selected_audio = Some(3));
        let player =
            CorePlayer::with_decoder("fake://", Box::new(FakeDecoder::new(Some(info), None)));
        assert_eq!(player.media_info().selected_audio, Some(3));
    }

    #[test]
    fn what_a_platform_player_opened_is_what_the_player_reports() {
        let info = MediaInfoHandle::new();
        let player = CorePlayer::with_decoder(
            "fake://",
            Box::new(FakeDecoder::new(Some(info.clone()), None)),
        );
        assert_eq!(player.audio_out(), None);
        let opened = crate::android_audio::opened_output("ac3\t0\t48000\t6\taudio/ac3");
        info.set_audio_out(opened.clone());
        assert!(opened.is_some());
        assert_eq!(player.audio_out(), opened);
        info.set_player_error(Some("Source error".into()));
        assert_eq!(player.player_error().as_deref(), Some("Source error"));
    }

    #[test]
    fn the_audio_preference_reaches_the_playing_decoder() {
        use crate::audio_policy::OutputPreference;
        let decoder = FakeDecoder::new(None, None);
        let seen = Arc::clone(&decoder.preference);
        let mut player = CorePlayer::with_decoder("fake://", Box::new(decoder));
        player.set_audio_preference(OutputPreference::PreferPcm);
        let deadline = Instant::now() + Duration::from_secs(10);
        while seen.lock().is_none() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(*seen.lock(), Some(OutputPreference::PreferPcm));
    }

    #[test]
    fn set_speed_applies_only_after_decoder_accepts() {
        let mut player =
            CorePlayer::with_decoder("fake://", Box::new(FakeDecoder::new(None, Some(2.0))));
        player.set_speed(2.0);
        assert!(settle(&mut player, 2.0));
        assert_eq!(player.scheduler().rate(), 2.0);

        player.set_speed(3.0);
        std::thread::sleep(Duration::from_millis(500));
        player.sync_speed();
        assert_eq!(player.speed(), 2.0);
        assert_eq!(player.scheduler().rate(), 2.0);
    }

    #[test]
    fn set_speed_without_backend_support_keeps_rate() {
        let mut player =
            CorePlayer::with_decoder("fake://", Box::new(FakeDecoder::new(None, None)));
        player.set_speed(2.0);
        std::thread::sleep(Duration::from_millis(500));
        player.sync_speed();
        assert_eq!(player.speed(), 1.0);
        assert_eq!(player.scheduler().rate(), 1.0);
    }

    #[cfg(all(
        ffmpeg_backend,
        any(
            all(target_os = "linux", feature = "device-audio"),
            target_os = "macos",
            target_os = "windows"
        )
    ))]
    #[test]
    fn an_unavailable_audio_worker_owns_the_selection_and_drops_it() {
        assert_eq!(
            audio_selection_route(true, true),
            AudioSelectionRoute::AudioWorker
        );
        assert_eq!(
            audio_selection_route(true, false),
            AudioSelectionRoute::Dropped
        );
        assert_eq!(
            audio_selection_route(false, false),
            AudioSelectionRoute::VideoDecoder
        );
    }

    #[cfg(all(
        ffmpeg_backend,
        any(
            all(target_os = "linux", feature = "device-audio"),
            target_os = "macos",
            target_os = "windows"
        )
    ))]
    #[test]
    fn gain_set_before_the_audio_worker_starts_carries_over() {
        let before = AudioHandle::new();
        before.set_volume(35);
        before.set_muted(true);
        let worker = AudioHandle::new();
        transfer_gain(&before, &worker);
        assert_eq!(worker.volume(), 35);
        assert!(worker.is_muted());
    }

    #[test]
    fn stopping_a_player_cancels_an_init_that_is_still_opening() {
        let mut player = CorePlayer::new("fake://stalled");
        let flag = Arc::clone(&player.init_cancel);
        player.init_thread = Some(std::thread::spawn(move || {
            while !flag.load(std::sync::atomic::Ordering::Acquire) {
                std::thread::sleep(Duration::from_millis(5));
            }
        }));
        let started = Instant::now();
        player.stop();
        assert!(started.elapsed() < Duration::from_secs(2));
        assert!(player.init_thread.is_none());
    }

    #[test]
    fn the_ffmpeg_backend_request_turns_hardware_off() {
        assert!(ffmpeg_requested(Some("ffmpeg")));
        assert!(ffmpeg_requested(Some("FFmpeg")));
        assert!(!ffmpeg_requested(Some("native")));
        assert!(!ffmpeg_requested(None));
    }

    #[test]
    fn play_with_muted_mutes_the_player_audio_handle() {
        let mut player =
            CorePlayer::with_decoder("fake://", Box::new(FakeDecoder::new(None, None)));
        let audio = player.audio_handle().clone();
        player.play_with_muted(true);
        assert!(audio.is_muted());
        assert_eq!(audio.effective_volume(), 0.0);
        player.play_with_muted(false);
        assert!(!audio.is_muted());
    }

    #[test]
    fn set_speed_rejects_invalid_requests() {
        let mut player =
            CorePlayer::with_decoder("fake://", Box::new(FakeDecoder::new(None, Some(10.0))));
        player.set_speed(f32::NAN);
        player.set_speed(5.0);
        std::thread::sleep(Duration::from_millis(500));
        player.sync_speed();
        assert_eq!(player.speed(), 1.0);
        assert_eq!(player.scheduler().rate(), 1.0);
    }
}
