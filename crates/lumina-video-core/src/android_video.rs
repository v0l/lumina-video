//! Android video decoder using ExoPlayer via JNI.
//!
//! This module provides video decoding on Android using ExoPlayer,
//! which automatically handles hardware acceleration via MediaCodec.
//!
//! # Self-Contained API
//!
//! Call `LuminaVideo.init(activity)` once in your Activity's `onCreate()`, then
//! `VideoPlayer::with_wgpu(url)` works self-contained — no Kotlin ExoPlayer setup needed.
//!
//! `AndroidVideoDecoder::new()` calls `LuminaVideo.createPlayer(nativeHandle)` via JNI,
//! which creates ExoPlayer on a dedicated HandlerThread with a Looper.
//!
//! # Zero-Copy GPU Rendering
//!
//! ```text
//! LuminaVideo.createPlayer() → ExoPlayer → ImageReader → HardwareBuffer → JNI → Vulkan Import
//! ```
//!
//! With the `zero-copy` feature enabled:
//! - YUV HardwareBuffers are imported directly into Vulkan via `VulkanYuvPipeline`
//! - GPU-side YUV→RGB conversion eliminates CPU copies
//!
//! Without zero-copy or when import fails, frames use CPU fallback (ByteBuffer extraction).
//!
//! ## Requirements
//!
//! - Android API 26+ (HardwareBuffer)
//! - `zero-copy` feature enabled
//! - Vulkan backend with `VK_ANDROID_external_memory_android_hardware_buffer`
//!
//! ## Implementation Files
//!
//! - `android/lumina-video-bridge/LuminaVideo.kt` - Static init + createPlayer()
//! - `android/lumina-video-bridge/ExoPlayerBridge.kt` - Kotlin bridge
//! - `android_video.rs` - JNI entry points and frame queue
//! - `zero_copy.rs` - Vulkan AHardwareBuffer import
//!
//! Tracking: lumina-video-5hd

use std::sync::atomic::{AtomicU64, AtomicU8, Ordering};
use std::sync::Arc;
use std::time::Duration;

use tracing::info;

use parking_lot::Mutex;

use jni::objects::{GlobalRef, JClass, JObject, JValue};
use jni::sys::{jint, jlong};
use jni::{JNIEnv, JavaVM};

use crate::android_audio::DeviceAudio;
use crate::audio_outlook::TrackFacts;
use crate::audio_policy::OutputPreference;
use crate::video::{
    CpuFrame, DecodedFrame, HwAccelType, PixelFormat, Plane, VideoDecoderBackend, VideoError,
    VideoFrame, VideoMetadata,
};

/// Gets the Java VM from the Android context.
///
/// # Safety
///
/// This function uses ndk_context which must be initialized by the Android activity
/// before calling this function.
fn get_jvm() -> Result<JavaVM, VideoError> {
    // Safety: ndk_context::android_context() returns a valid pointer when called
    // from an Android app that has been properly initialized by android-activity.
    unsafe { JavaVM::from_raw(ndk_context::android_context().vm().cast()) }
        .map_err(|e| VideoError::DecoderInit(format!("Failed to get JavaVM: {}", e)))
}

fn bridge_class<'a>(env: &mut JNIEnv<'a>, context: &JObject) -> Result<JObject<'a>, String> {
    let loader = env
        .call_method(context, "getClassLoader", "()Ljava/lang/ClassLoader;", &[])
        .and_then(|v| v.l())
        .map_err(|e| format!("Failed to get class loader: {e}"))?;
    let name = env
        .new_string("com.luminavideo.bridge.LuminaVideo")
        .map_err(|e| format!("Failed to create class name string: {e}"))?;
    env.call_method(
        &loader,
        "loadClass",
        "(Ljava/lang/String;)Ljava/lang/Class;",
        &[JValue::Object(&name)],
    )
    .and_then(|v| v.l())
    .map_err(|e| format!("Failed to load LuminaVideo class: {e}"))
}

fn with_bridge<T>(
    call: impl FnOnce(&mut JNIEnv, &JClass, &JObject) -> jni::errors::Result<T>,
) -> Result<T, String> {
    let vm = get_jvm().map_err(|e| e.to_string())?;
    let mut env = vm.attach_current_thread().map_err(|e| e.to_string())?;
    let context = unsafe { JObject::from_raw(ndk_context::android_context().context().cast()) };
    let class = JClass::from(bridge_class(&mut env, &context)?);
    let result = call(&mut env, &class, &context);
    if env.exception_check().unwrap_or(false) {
        let _ = env.exception_describe();
        let _ = env.exception_clear();
    }
    result.map_err(|e| e.to_string())
}

fn returned_text(
    env: &mut JNIEnv,
    value: jni::objects::JValueOwned,
) -> jni::errors::Result<String> {
    let text = jni::objects::JString::from(value.l()?);
    let text = env.get_string(&text)?.into();
    Ok(text)
}

fn own_library() -> Option<String> {
    let mut info = std::mem::MaybeUninit::<libc::Dl_info>::zeroed();
    let here = own_library as *const std::ffi::c_void;
    // SAFETY: dladdr only writes into the Dl_info it is given.
    if unsafe { libc::dladdr(here, info.as_mut_ptr()) } == 0 {
        return None;
    }
    // SAFETY: dladdr succeeded, so the struct is filled and dli_fname is either null or a
    // string owned by the loader that lives as long as the loaded library.
    let path = unsafe {
        let file = info.assume_init().dli_fname;
        if file.is_null() {
            return None;
        }
        std::ffi::CStr::from_ptr(file)
    };
    crate::android_media::native_library_name(path.to_str().ok()?).map(str::to_string)
}

pub fn use_context_for_players() -> Result<(), String> {
    let library = own_library();
    with_bridge(|env, class, context| {
        if let Some(library) = &library {
            let name = env.new_string(library)?;
            env.call_static_method(
                class,
                "setNativeLibrary",
                "(Ljava/lang/String;)V",
                &[JValue::Object(&name)],
            )?;
        }
        env.call_static_method(
            class,
            "useContext",
            "(Landroid/content/Context;)V",
            &[JValue::Object(context)],
        )?;
        Ok(())
    })
}

pub fn read_video_decoders() -> Result<String, String> {
    with_bridge(|env, class, _| {
        let out =
            env.call_static_method(class, "readVideoDecoders", "()Ljava/lang/String;", &[])?;
        returned_text(env, out)
    })
}

pub fn read_device_audio() -> Result<DeviceAudio, String> {
    let began = std::time::Instant::now();
    let payload = with_bridge(|env, class, context| {
        let value = env.call_static_method(
            class,
            "readAudio",
            "(Landroid/content/Context;)Ljava/lang/String;",
            &[JValue::Object(context)],
        )?;
        returned_text(env, value)
    })?;
    let audio = DeviceAudio {
        sink: hwmedia::sink::read(),
        player: crate::android_audio::BridgeReading::parse(&payload),
    };
    tracing::info!(
        "audio output read in {} ms: {:?}",
        began.elapsed().as_millis(),
        audio
    );
    Ok(audio)
}

pub fn read_audio_tracks(url: &str) -> Result<Vec<TrackFacts>, String> {
    let limit = crate::media_backend::REQUEST_DEADLINE.as_millis() as i64;
    let payload = with_bridge(|env, class, context| {
        let url = env.new_string(url)?;
        let value = env.call_static_method(
            class,
            "readTracks",
            "(Landroid/content/Context;Ljava/lang/String;J)Ljava/lang/String;",
            &[
                JValue::Object(context),
                JValue::Object(&url),
                JValue::Long(limit),
            ],
        )?;
        returned_text(env, value)
    })
    .map_err(|e| format!("This file cannot be read, the app cannot open it ({e})"))?;
    let media = crate::media_info::MediaInfoHandle::new();
    crate::android_media::apply_media_payload(&media, &payload);
    Ok(media
        .snapshot()
        .audio_tracks
        .iter()
        .map(crate::android_audio::facts_of)
        .collect())
}

/// Fetches the Android SDK API level via JNI and logs device info for diagnostics.
fn fetch_android_api_level() -> Option<i32> {
    let vm = get_jvm().ok()?;
    let mut env = vm.attach_current_thread().ok()?;

    let version_class = env.find_class("android/os/Build$VERSION").ok()?;
    let sdk_int = env
        .get_static_field(&version_class, "SDK_INT", "I")
        .ok()?
        .i()
        .ok()?;

    // Log device model/manufacturer for diagnostics
    let build_class = env.find_class("android/os/Build").ok()?;

    let model_obj = env
        .get_static_field(&build_class, "MODEL", "Ljava/lang/String;")
        .ok()
        .and_then(|v| v.l().ok());
    let model: String = if let Some(ref obj) = model_obj {
        env.get_string(obj.into())
            .map(|s| s.into())
            .unwrap_or_else(|_| "unknown".to_string())
    } else {
        "unknown".to_string()
    };

    let mfr_obj = env
        .get_static_field(&build_class, "MANUFACTURER", "Ljava/lang/String;")
        .ok()
        .and_then(|v| v.l().ok());
    let manufacturer: String = if let Some(ref obj) = mfr_obj {
        env.get_string(obj.into())
            .map(|s| s.into())
            .unwrap_or_else(|_| "unknown".to_string())
    } else {
        "unknown".to_string()
    };

    tracing::debug!(
        "Android device: API {}, {} {}",
        sdk_int,
        manufacturer,
        model
    );
    Some(sdk_int)
}

/// State shared between Rust and JNI callbacks.
struct SharedState {
    /// Current video width
    width: u32,
    /// Current video height
    height: u32,
    /// Video duration in milliseconds
    duration_ms: i64,
    /// Current playback state from ExoPlayer
    playback_state: i32,
    /// Last error message
    last_error: Option<String>,
    media: crate::media_info::MediaInfoHandle,
    generation: Arc<std::sync::atomic::AtomicI64>,
}

/// Android video decoder using ExoPlayer via JNI.
///
/// # Architecture
///
/// `LuminaVideo.init(activity)` in Kotlin stores the application context. When Rust
/// calls `AndroidVideoDecoder::new(url)`, it invokes `LuminaVideo.createPlayer()` via
/// JNI, which creates ExoPlayer on a dedicated HandlerThread with a Looper. ExoPlayer
/// decodes to an ImageReader, and decoded frames arrive as HardwareBuffers via JNI
/// callbacks (`nativeSubmitHardwareBuffer`).
///
/// # Zero-Copy Rendering
///
/// HardwareBuffers are imported into Vulkan via `VK_ANDROID_external_memory_android_hardware_buffer`
/// with GPU-side YCbCr→RGB conversion (`VkSamplerYcbcrConversion`). No CPU pixel copies
/// in steady-state playback. See `video_texture.rs` for the import path and `zero_copy.rs`
/// for the Vulkan YUV pipeline.
///
/// Tracking: lumina-video-5hd
pub struct AndroidVideoDecoder {
    /// JNI reference to ExoPlayerBridge instance
    bridge: GlobalRef,
    /// Shared state between Rust and JNI
    state: Arc<Mutex<SharedState>>,
    /// Video metadata
    metadata: VideoMetadata,
    /// Native handle for JNI callback lookup
    native_handle: i64,
    /// Last known playback position (for placeholder frames)
    last_position: Duration,
    /// Video URL (for deferred playback start)
    url: String,
    /// Whether playback has been started
    started: bool,
    /// Whether AHardwareBuffer zero-copy is available (Android API 29+).
    /// Checked once during initialization.
    ahardwarebuffer_available: bool,
    /// Player ID for per-player frame queue routing.
    /// Generated by `nativeGeneratePlayerId()` on the Kotlin side.
    player_id: u64,
    media: crate::media_info::MediaInfoHandle,
    generation: Arc<std::sync::atomic::AtomicI64>,
    deliver_frames: bool,
    preference: OutputPreference,
}

static PLAYER_STATES: std::sync::OnceLock<crate::handle_table::HandleTable<Mutex<SharedState>>> =
    std::sync::OnceLock::new();

fn player_states() -> &'static crate::handle_table::HandleTable<Mutex<SharedState>> {
    PLAYER_STATES.get_or_init(Default::default)
}

fn create_native_handle(state: Arc<Mutex<SharedState>>) -> i64 {
    player_states().open(state)
}

fn release_native_handle(handle: i64) {
    player_states().close(handle);
}

fn get_native_state(handle: i64) -> Option<Arc<Mutex<SharedState>>> {
    player_states().get(handle)
}

impl AndroidVideoDecoder {
    /// Creates a new Android video decoder for the given URL.
    pub fn new(url: &str) -> Result<Self, VideoError> {
        Self::with_audio_preference(url, OutputPreference::default())
    }

    pub fn with_audio_preference(
        url: &str,
        preference: OutputPreference,
    ) -> Result<Self, VideoError> {
        if let Err(why) = use_context_for_players() {
            tracing::warn!("the Android player bridge was not given the app context: {why}");
        }
        let audio_orders = read_device_audio()
            .map(|audio| audio.orders(preference))
            .unwrap_or_else(|why| {
                tracing::warn!("audio output not read, ExoPlayer decides alone: {why}");
                Default::default()
            });
        tracing::info!(
            "audio preference {}: {}",
            preference.label(),
            audio_orders
                .payload()
                .replace('\t', " ")
                .replace('\n', "; ")
        );
        // Get JNI environment
        let vm = get_jvm()?;
        let mut env = vm
            .attach_current_thread()
            .map_err(|e| VideoError::DecoderInit(format!("Failed to attach JNI thread: {}", e)))?;

        // Get Android context
        let context = unsafe { JObject::from_raw(ndk_context::android_context().context().cast()) };

        let media = crate::media_info::MediaInfoHandle::new();
        let generation = Arc::new(std::sync::atomic::AtomicI64::new(0));

        // Create shared state for JNI callbacks
        let state = Arc::new(Mutex::new(SharedState {
            width: 0,
            height: 0,
            duration_ms: 0,
            playback_state: 0,
            last_error: None,
            media: media.clone(),
            generation: Arc::clone(&generation),
        }));

        // Create native handle (stores raw pointer to Arc for JNI callbacks)
        let native_handle = create_native_handle(Arc::clone(&state));

        // Helper to release handle on error - prevents Arc leak if initialization fails
        let release_on_error = |e: VideoError| {
            release_native_handle(native_handle);
            e
        };

        // Use LuminaVideo.createPlayer() for self-contained ExoPlayer creation.
        // This creates a dedicated HandlerThread, builds ExoPlayer on it, and sets up
        // ImageReader — all blocking until ready via CountDownLatch.

        let lumina_class = bridge_class(&mut env, &context)
            .map_err(|e| release_on_error(VideoError::DecoderInit(e)))?;
        let orders = env.new_string(audio_orders.payload()).map_err(|e| {
            release_on_error(VideoError::DecoderInit(format!(
                "Failed to create the audio orders: {e}"
            )))
        })?;

        // Call LuminaVideo.createPlayer(nativeHandle) — blocks until ExoPlayer is ready
        let bridge_obj = env
            .call_static_method(
                JClass::from(lumina_class),
                "createPlayer",
                "(JLjava/lang/String;)Lcom/luminavideo/bridge/ExoPlayerBridge;",
                &[JValue::Long(native_handle), JValue::Object(&orders)],
            )
            .map_err(|e| {
                release_on_error(VideoError::DecoderInit(format!(
                    "LuminaVideo.createPlayer() failed: {}",
                    e
                )))
            })?
            .l()
            .map_err(|e| {
                release_on_error(VideoError::DecoderInit(format!(
                    "Failed to get bridge object: {}",
                    e
                )))
            })?;

        if bridge_obj.is_null() {
            return Err(release_on_error(VideoError::DecoderInit(
                "LuminaVideo not initialized. Call LuminaVideo.init(activity) in your Activity.onCreate().".into()
            )));
        }

        // Create global reference
        let bridge_ref = env.new_global_ref(bridge_obj).map_err(|e| {
            release_on_error(VideoError::DecoderInit(format!(
                "Failed to create global ref: {}",
                e
            )))
        })?;

        // Query player ID from bridge (generated by nativeGeneratePlayerId in Kotlin)
        let player_id = env
            .call_method(&bridge_ref, "getPlayerId", "()J", &[])
            .ok()
            .and_then(|v| v.j().ok())
            .unwrap_or(0) as u64;

        info!("AndroidVideoDecoder: player_id={}", player_id);

        // Initial metadata (will be updated by callbacks)
        let metadata = VideoMetadata {
            width: 1920,
            height: 1080,
            duration: None,
            frame_rate: 30.0,
            codec: "mediacodec".to_string(),
            pixel_aspect_ratio: 1.0,
            start_time: None, // MediaCodec doesn't expose stream start time
        };

        // Check if AHardwareBuffer zero-copy is available (API 29+ required)
        let ahardwarebuffer_available = {
            let api_level = fetch_android_api_level().unwrap_or(0);
            let available = api_level >= 29;
            if available {
                info!(
                    "AHardwareBuffer zero-copy available (API {}). \
                     Note: Java/Kotlin ExoPlayerBridge must be configured to expose AHardwareBuffer.",
                    api_level
                );
            } else {
                info!(
                    "AHardwareBuffer zero-copy not available (API {} < 29). Using CPU fallback.",
                    api_level
                );
            }
            // ExoPlayerBridge.kt submits HardwareBuffers via JNI to HARDWARE_BUFFER_QUEUE.
            // The VulkanYuvPipeline handles YUV→RGB conversion on GPU.
            available
        };

        Ok(Self {
            bridge: bridge_ref,
            state,
            metadata,
            native_handle,
            last_position: Duration::ZERO,
            url: url.to_string(),
            started: false,
            ahardwarebuffer_available,
            player_id,
            media,
            generation,
            deliver_frames: false,
            preference,
        })
    }

    pub fn delivering_frames(mut self) -> Self {
        self.deliver_frames = true;
        self
    }

    fn surface_frame(&self, frame: AndroidVideoFrame) -> VideoFrame {
        let format = if frame.format == AHARDWAREBUFFER_FORMAT_R8G8B8A8_UNORM {
            PixelFormat::Rgba
        } else {
            PixelFormat::Nv12
        };
        let pts = Duration::from_nanos(frame.timestamp_ns.max(0) as u64);
        let (buffer, width, height) = (frame.buffer, frame.width, frame.height);
        let owner: Arc<dyn std::any::Any + Send + Sync> =
            Arc::new(FrameOwner(parking_lot::Mutex::new(frame)));
        // SAFETY: the buffer comes from the bridge's queue and stays valid while `owner`,
        // which holds the AndroidVideoFrame that releases it on drop, is alive.
        let surface = unsafe {
            crate::video::AndroidGpuSurface::new(buffer, width, height, format, None, owner)
        };
        VideoFrame::new(pts, DecodedFrame::Android(surface))
    }

    /// Creates a minimal placeholder frame with the last known playback position.
    /// This keeps the decode loop alive without resetting playback position.
    fn create_placeholder_frame(&self) -> VideoFrame {
        let placeholder = CpuFrame::new(
            PixelFormat::Rgba,
            1,
            1,
            vec![Plane {
                data: vec![0, 0, 0, 255],
                stride: 4,
            }],
        );
        VideoFrame::new(self.last_position, DecodedFrame::Cpu(placeholder))
    }

    /// Starts playback if not already started.
    fn start_playback(&mut self) -> Result<(), VideoError> {
        if self.started {
            return Ok(());
        }

        let vm = get_jvm()?;
        let mut env = vm
            .attach_current_thread()
            .map_err(|e| VideoError::DecoderInit(format!("Failed to attach JNI thread: {}", e)))?;

        let url_jstring = env
            .new_string(&self.url)
            .map_err(|e| VideoError::DecoderInit(format!("Failed to create URL string: {}", e)))?;

        env.call_method(
            &self.bridge,
            "play",
            "(Ljava/lang/String;)V",
            &[JValue::Object(&url_jstring)],
        )
        .map_err(|e| VideoError::DecoderInit(format!("Failed to start playback: {}", e)))?;

        self.started = true;
        tracing::info!(
            "Started ExoPlayer playback for {}",
            crate::media_info::redact_credentials(&self.url)
        );
        Ok(())
    }

    /// Checks shared state for errors or EOS.
    /// Returns Some(result) if decode_next should return early, None to continue.
    fn check_state_for_early_return(&self) -> Option<Result<Option<VideoFrame>, VideoError>> {
        const STATE_ENDED: i32 = 4;

        let state = self.state.lock();

        if let Some(ref error) = state.last_error {
            return Some(Err(VideoError::DecodeFailed(error.clone())));
        }

        if state.playback_state == STATE_ENDED {
            return Some(Ok(None));
        }

        None
    }

    /// Waits for a frame to be available with timeout.
    /// Returns true if a frame is ready, false on timeout.
    ///
    /// Checks the HardwareBuffer queue directly — frames arrive via
    /// `nativeSubmitHardwareBuffer` and are consumed by the render thread
    /// in `video_texture.rs::prepare()`.
    fn wait_for_frame(&self, max_wait_ms: u64) -> Result<bool, VideoError> {
        const STATE_ENDED: i32 = 4;

        let start = std::time::Instant::now();

        while start.elapsed().as_millis() < max_wait_ms as u128 {
            {
                let state = self.state.lock();

                if let Some(ref error) = state.last_error {
                    return Err(VideoError::DecodeFailed(error.clone()));
                }

                if state.playback_state == STATE_ENDED {
                    return Ok(false);
                }
            }

            // Check HardwareBuffer queue (frames arrive from ExoPlayerBridge)
            if has_pending_hardware_buffer(self.player_id) {
                return Ok(true);
            }

            std::thread::sleep(Duration::from_millis(5));
        }

        Ok(false)
    }
}

impl Drop for AndroidVideoDecoder {
    fn drop(&mut self) {
        // Release ExoPlayer resources FIRST to stop all callbacks
        // before invalidating the native handle
        if let Ok(vm) = get_jvm() {
            if let Ok(mut env) = vm.attach_current_thread() {
                let _ = env.call_method(&self.bridge, "release", "()V", &[]);
            }
        }

        // Now safe to release the native handle (decrements Arc refcount)
        release_native_handle(self.native_handle);
    }
}

impl VideoDecoderBackend for AndroidVideoDecoder {
    fn open(url: &str) -> Result<Self, VideoError>
    where
        Self: Sized,
    {
        Self::new(url)
    }

    fn android_player_id(&self) -> u64 {
        self.player_id
    }

    fn pause(&mut self) -> Result<(), VideoError> {
        if !self.started {
            return Ok(());
        }

        let vm = get_jvm()?;
        let mut env = vm
            .attach_current_thread()
            .map_err(|e| VideoError::Generic(format!("Failed to attach JNI thread: {}", e)))?;

        env.call_method(&self.bridge, "pause", "()V", &[])
            .map_err(|e| VideoError::Generic(format!("Failed to pause ExoPlayer: {}", e)))?;

        tracing::info!("Paused ExoPlayer playback");
        Ok(())
    }

    fn resume(&mut self) -> Result<(), VideoError> {
        if !self.started {
            return Ok(());
        }

        let vm = get_jvm()?;
        let mut env = vm
            .attach_current_thread()
            .map_err(|e| VideoError::Generic(format!("Failed to attach JNI thread: {}", e)))?;

        env.call_method(&self.bridge, "resume", "()V", &[])
            .map_err(|e| VideoError::Generic(format!("Failed to resume ExoPlayer: {}", e)))?;

        tracing::info!("Resumed ExoPlayer playback");
        Ok(())
    }

    fn decode_next(&mut self) -> Result<Option<VideoFrame>, VideoError> {
        // Start playback on first decode_next call
        self.start_playback()?;

        // Check for errors or EOS from callbacks
        if let Some(result) = self.check_state_for_early_return() {
            return result;
        }

        // Wait for a HardwareBuffer frame or error/EOS.
        // Actual frame delivery to the render thread happens independently via
        // try_receive_hardware_buffer_for_player() in video_texture.rs::prepare().
        // This loop serves as a heartbeat for error/EOS detection and position updates.
        let frame_ready = self.wait_for_frame(100)?;

        if !frame_ready {
            return Ok(Some(self.create_placeholder_frame()));
        }

        let vm = get_jvm();
        if let Ok(vm) = vm {
            if let Ok(mut env) = vm.attach_current_thread() {
                if let Ok(pos) = env.call_method(&self.bridge, "getCurrentPosition", "()J", &[]) {
                    if let Ok(pos_ms) = pos.j() {
                        if pos_ms >= 0 {
                            self.last_position = Duration::from_millis(pos_ms as u64);
                        }
                    }
                }
            }
        }

        if self.deliver_frames {
            if let Some(frame) = try_receive_hardware_buffer_for_player(self.player_id) {
                return Ok(Some(self.surface_frame(frame)));
            }
        }
        Ok(Some(self.create_placeholder_frame()))
    }

    fn seek(&mut self, position: Duration) -> Result<(), VideoError> {
        let vm = get_jvm()?;
        let mut env = vm
            .attach_current_thread()
            .map_err(|e| VideoError::SeekFailed(format!("Failed to attach JNI thread: {}", e)))?;

        let position_ms = position.as_millis() as i64;

        const STATE_BUFFERING: i32 = 2;
        self.state.lock().playback_state = STATE_BUFFERING;

        env.call_method(&self.bridge, "seek", "(J)V", &[JValue::Long(position_ms)])
            .map_err(|e| VideoError::SeekFailed(format!("Seek failed: {}", e)))?;

        reset_player_frame_order(self.player_id);

        Ok(())
    }

    fn current_time(&self) -> Option<Duration> {
        if !self.started {
            return None;
        }
        let vm = get_jvm().ok()?;
        let mut env = vm.attach_current_thread().ok()?;
        let audio_only = env
            .call_method(&self.bridge, "isAudioOnly", "()Z", &[])
            .and_then(|v| v.z())
            .ok()?;
        if !audio_only && self.deliver_frames {
            return None;
        }
        let position_ms = env
            .call_method(&self.bridge, "getCurrentPosition", "()J", &[])
            .and_then(|v| v.j())
            .ok()?;
        u64::try_from(position_ms)
            .ok()
            .filter(|ms| *ms > 0)
            .map(Duration::from_millis)
    }

    fn metadata(&self) -> &VideoMetadata {
        // Update duration from shared state if available
        let state = self.state.lock();
        if state.duration_ms > 0 {
            // We need to return updated metadata, but can't mutate self here
            // This is a limitation - duration will be returned via get_duration() instead
        }
        drop(state);
        &self.metadata
    }

    fn hw_accel_type(&self) -> HwAccelType {
        HwAccelType::MediaCodec
    }

    fn is_eof(&self) -> bool {
        // ExoPlayer playback states (from Player.java)
        const STATE_ENDED: i32 = 4;
        let state = self.state.lock();
        state.playback_state == STATE_ENDED
    }

    /// Android ExoPlayer handles audio internally - no separate FFmpeg audio thread needed.
    fn handles_audio_internally(&self) -> bool {
        true
    }

    fn set_audio_preference(&mut self, preference: OutputPreference) -> Result<(), VideoError> {
        if preference == self.preference {
            return Ok(());
        }
        let orders = read_device_audio()
            .map_err(VideoError::Generic)?
            .orders(preference)
            .payload();
        tracing::info!(
            "audio preference now {}: {}",
            preference.label(),
            orders.replace('\t', " ").replace('\n', "; ")
        );
        {
            let vm = get_jvm()?;
            let mut env = vm
                .attach_current_thread()
                .map_err(|e| VideoError::Generic(format!("Failed to attach JNI thread: {e}")))?;
            let text = env
                .new_string(&orders)
                .map_err(|e| VideoError::Generic(format!("audio orders: {e}")))?;
            env.call_method(
                &self.bridge,
                "setAudioOrders",
                "(Ljava/lang/String;)V",
                &[JValue::Object(&text)],
            )
            .map_err(|e| VideoError::Generic(format!("setAudioOrders failed: {e}")))?;
        }
        self.preference = preference;
        Ok(())
    }

    fn set_muted(&mut self, muted: bool) -> Result<(), VideoError> {
        // Call the inherent method
        AndroidVideoDecoder::set_muted(self, muted)
    }

    fn set_volume(&mut self, volume: f32) -> Result<(), VideoError> {
        // Call the inherent method
        AndroidVideoDecoder::set_volume(self, volume)
    }

    fn duration(&self) -> Option<Duration> {
        // Use the dynamic get_duration() which reads from shared state (updated by callbacks)
        self.get_duration()
    }

    fn dimensions(&self) -> (u32, u32) {
        // Read dimensions from SharedState (updated by JNI callbacks)
        let state = self.state.lock();
        if state.width > 0 && state.height > 0 {
            (state.width, state.height)
        } else {
            // Fall back to placeholder if not yet known
            (self.metadata.width, self.metadata.height)
        }
    }

    fn media_info(&self) -> Option<crate::media_info::MediaInfoHandle> {
        Some(self.media.clone())
    }

    fn select_audio_track(&mut self, index: u32) -> Result<(), VideoError> {
        let generation = crate::android_media::checked_selection(&self.generation, || {
            crate::android_media::check_audio_index(&self.media, index)
        })?;
        self.call_bridge(
            "selectAudioTrack",
            "(IJ)V",
            &[JValue::Int(index as jint), JValue::Long(generation)],
        )
    }

    fn select_subtitle_track(&mut self, index: Option<u32>) -> Result<(), VideoError> {
        let generation =
            crate::android_media::checked_selection(&self.generation, || match index {
                Some(i) => crate::android_media::check_subtitle_index(&self.media, i),
                None => Ok(()),
            })?;
        let raw = index.map(|i| i as jint).unwrap_or(-1);
        self.call_bridge(
            "selectSubtitleTrack",
            "(IJ)V",
            &[JValue::Int(raw), JValue::Long(generation)],
        )
    }

    fn select_variant(&mut self, index: Option<u32>) -> Result<(), VideoError> {
        let variant = crate::android_media::variant_constraint(&self.media, index)?;
        let (bitrate, width, height) = match variant {
            Some(v) => (
                v.bitrate.min(jint::MAX as u64) as jint,
                v.width.unwrap_or(0) as jint,
                v.height.unwrap_or(0) as jint,
            ),
            None => (0, 0, 0),
        };
        self.call_bridge(
            "selectVariant",
            "(III)V",
            &[
                JValue::Int(bitrate),
                JValue::Int(width),
                JValue::Int(height),
            ],
        )
    }

    fn set_speed(&mut self, speed: f32) -> Result<(), VideoError> {
        let speed = crate::android_media::validate_speed(speed)?;
        self.call_bridge("setSpeed", "(F)V", &[JValue::Float(speed)])
    }
}

impl AndroidVideoDecoder {
    pub fn stale_selection_refused(&self) -> Result<bool, VideoError> {
        let count = |this: &Self| -> Result<i32, VideoError> {
            let vm = get_jvm()?;
            let mut env = vm
                .attach_current_thread()
                .map_err(|e| VideoError::Generic(format!("Failed to attach JNI thread: {e}")))?;
            env.call_method(&this.bridge, "getStaleSelections", "()I", &[])
                .and_then(|v| v.i())
                .map_err(|e| VideoError::Generic(format!("getStaleSelections failed: {e}")))
        };
        let before = count(self)?;
        self.call_bridge(
            "selectAudioTrack",
            "(IJ)V",
            &[JValue::Int(0), JValue::Long(-1)],
        )?;
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        while std::time::Instant::now() < deadline {
            if count(self)? > before {
                return Ok(true);
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        Ok(false)
    }

    fn call_bridge(&self, method: &str, sig: &str, args: &[JValue]) -> Result<(), VideoError> {
        let vm = get_jvm()?;
        let mut env = vm
            .attach_current_thread()
            .map_err(|e| VideoError::Generic(format!("Failed to attach JNI thread: {}", e)))?;
        env.call_method(&self.bridge, method, sig, args)
            .map_err(|e| VideoError::Generic(format!("{method} failed: {e}")))?;
        Ok(())
    }
}

impl AndroidVideoDecoder {
    /// Sets the muted state for audio playback.
    pub fn set_muted(&self, muted: bool) -> Result<(), VideoError> {
        let vm = get_jvm()?;
        let mut env = vm
            .attach_current_thread()
            .map_err(|e| VideoError::DecodeFailed(format!("Failed to attach JNI thread: {}", e)))?;

        env.call_method(
            &self.bridge,
            "setMuted",
            "(Z)V",
            &[JValue::Bool(muted as u8)],
        )
        .map_err(|e| VideoError::DecodeFailed(format!("setMuted failed: {}", e)))?;

        tracing::debug!("Set muted: {}", muted);
        Ok(())
    }

    /// Sets the volume for audio playback.
    pub fn set_volume(&self, volume: f32) -> Result<(), VideoError> {
        let vm = get_jvm()?;
        let mut env = vm
            .attach_current_thread()
            .map_err(|e| VideoError::DecodeFailed(format!("Failed to attach JNI thread: {}", e)))?;

        env.call_method(&self.bridge, "setVolume", "(F)V", &[JValue::Float(volume)])
            .map_err(|e| VideoError::DecodeFailed(format!("setVolume failed: {}", e)))?;

        tracing::debug!("Set volume: {}", volume);
        Ok(())
    }

    /// Gets the current playback position.
    pub fn get_position(&self) -> Result<Duration, VideoError> {
        let vm = get_jvm()?;
        let mut env = vm
            .attach_current_thread()
            .map_err(|e| VideoError::DecodeFailed(format!("Failed to attach JNI thread: {}", e)))?;

        let result = env
            .call_method(&self.bridge, "getCurrentPosition", "()J", &[])
            .map_err(|e| VideoError::DecodeFailed(format!("getCurrentPosition failed: {}", e)))?;

        let position_ms = result.j().unwrap_or(0);
        Ok(Duration::from_millis(position_ms as u64))
    }

    /// Gets the video duration.
    pub fn get_duration(&self) -> Option<Duration> {
        // First check the shared state (updated by callbacks)
        let state = self.state.lock();
        if state.duration_ms > 0 {
            return Some(Duration::from_millis(state.duration_ms as u64));
        }
        drop(state);

        // Fall back to querying ExoPlayer directly
        let vm = get_jvm().ok()?;
        let mut env = match vm.attach_current_thread() {
            Ok(env) => env,
            Err(_) => return None,
        };

        let result = match env.call_method(&self.bridge, "getDuration", "()J", &[]) {
            Ok(r) => r,
            Err(_) => return None,
        };

        let duration_ms = result.j().unwrap_or(0);
        if duration_ms > 0 {
            Some(Duration::from_millis(duration_ms as u64))
        } else {
            None
        }
    }

    /// Returns true if AHardwareBuffer zero-copy is available (Android API 29+).
    pub fn is_ahardwarebuffer_available(&self) -> bool {
        self.ahardwarebuffer_available
    }
}

// JNI callback implementations
// Called from com.luminavideo.bridge.ExoPlayerBridge

// ============================================================================
// Android Zero-Copy Stats (Per-Player)
// ============================================================================

/// Per-player zero-copy rendering counters.
/// Stored in the per-player state map and cleaned up when the player is released.
/// Last frame import result, stored as atomic for lock-free reads.
/// 0 = no frames yet, 1 = true zero-copy, 2 = cpu-assisted, 3 = failed
type AtomicFrameResult = AtomicU8;
const FRAME_RESULT_NONE: u8 = 0;
const FRAME_RESULT_ZERO_COPY: u8 = 1;
const FRAME_RESULT_CPU_ASSISTED: u8 = 2;
const FRAME_RESULT_FAILED: u8 = 3;

struct PerPlayerStats {
    /// Frames imported via true Vulkan zero-copy (0 CPU copies)
    true_zero_copy: AtomicU64,
    /// Frames imported via CPU-assisted path (lockPlanes → memcpy → GPU)
    cpu_assisted: AtomicU64,
    /// Frames that failed import entirely
    failed: AtomicU64,
    /// Result of the most recent frame (for non-sticky UI status)
    last_result: AtomicFrameResult,
    wants_cpu_readable: std::sync::atomic::AtomicBool,
}

impl PerPlayerStats {
    fn new() -> Self {
        Self {
            true_zero_copy: AtomicU64::new(0),
            cpu_assisted: AtomicU64::new(0),
            failed: AtomicU64::new(0),
            last_result: AtomicFrameResult::new(FRAME_RESULT_NONE),
            wants_cpu_readable: Default::default(),
        }
    }
}

/// Gets or creates per-player stats entry, then applies the given function.
/// Stats are co-located with the per-player frame queue in `PlayerState`.
fn with_player_stats(player_id: u64, f: impl FnOnce(&PerPlayerStats)) {
    init_player_queues();
    let Some(queues) = PLAYER_QUEUES.get() else {
        return;
    };
    // Try read lock first (common path)
    {
        let guard = queues.read();
        if let Some(state) = guard.get(&player_id) {
            f(&state.stats);
            return;
        }
    }
    // Create entry under write lock
    let mut guard = queues.write();
    let state = guard.entry(player_id).or_insert_with(|| PlayerState {
        queue: VecDeque::new(),
        stats: PerPlayerStats::new(),
        order: Default::default(),
    });
    f(&state.stats);
}

/// Current zero-copy status based on the most recent frame.
/// Variants ordered by severity (higher = more concerning) for aggregate comparison.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
#[repr(u8)]
pub enum ZeroCopyStatus {
    /// No frames processed yet
    Waiting = 0,
    /// Most recent frame used true zero-copy
    ZeroCopy = 1,
    /// Most recent frame used CPU-assisted path
    CpuAssisted = 2,
    /// Most recent frame failed import
    Failed = 3,
}

/// Snapshot of Android zero-copy rendering statistics.
#[derive(Debug, Clone)]
pub struct AndroidZeroCopySnapshot {
    /// Frames imported via true Vulkan zero-copy (0 CPU copies)
    pub true_zero_copy_frames: u64,
    /// Frames imported via CPU-assisted path (lockPlanes → memcpy → GPU)
    pub cpu_assisted_frames: u64,
    /// Frames that failed import entirely
    pub failed_frames: u64,
    /// Status of the most recent frame (non-sticky)
    pub current_status: ZeroCopyStatus,
}

impl AndroidZeroCopySnapshot {
    /// Total frames processed
    pub fn total(&self) -> u64 {
        self.true_zero_copy_frames + self.cpu_assisted_frames + self.failed_frames
    }

    /// True if most recent frame used true zero-copy
    pub fn is_true_zero_copy(&self) -> bool {
        self.current_status == ZeroCopyStatus::ZeroCopy
    }

    /// Returns a human-readable status label based on most recent frame
    pub fn status_label(&self) -> &'static str {
        match self.current_status {
            ZeroCopyStatus::Waiting => "Waiting",
            ZeroCopyStatus::ZeroCopy => "Zero-Copy",
            ZeroCopyStatus::CpuAssisted => "CPU Fallback",
            ZeroCopyStatus::Failed => "Failed",
        }
    }
}

fn last_result_to_status(v: u8) -> ZeroCopyStatus {
    match v {
        FRAME_RESULT_ZERO_COPY => ZeroCopyStatus::ZeroCopy,
        FRAME_RESULT_CPU_ASSISTED => ZeroCopyStatus::CpuAssisted,
        FRAME_RESULT_FAILED => ZeroCopyStatus::Failed,
        _ => ZeroCopyStatus::Waiting,
    }
}

/// Returns a snapshot of zero-copy stats for the given player.
///
/// Use `player_id=0` for aggregate stats across all players (demo/single-player mode).
pub fn android_zero_copy_snapshot(player_id: u64) -> AndroidZeroCopySnapshot {
    init_player_queues();
    let Some(queues) = PLAYER_QUEUES.get() else {
        return AndroidZeroCopySnapshot {
            true_zero_copy_frames: 0,
            cpu_assisted_frames: 0,
            failed_frames: 0,
            current_status: ZeroCopyStatus::Waiting,
        };
    };
    let guard = queues.read();

    if player_id == 0 {
        // Aggregate across all players
        let mut snap = AndroidZeroCopySnapshot {
            true_zero_copy_frames: 0,
            cpu_assisted_frames: 0,
            failed_frames: 0,
            current_status: ZeroCopyStatus::Waiting,
        };
        for state in guard.values() {
            snap.true_zero_copy_frames += state.stats.true_zero_copy.load(Ordering::Relaxed);
            snap.cpu_assisted_frames += state.stats.cpu_assisted.load(Ordering::Relaxed);
            snap.failed_frames += state.stats.failed.load(Ordering::Relaxed);
            // Pick the most concerning status across all players:
            // Failed > CpuAssisted > ZeroCopy > Waiting
            let status = last_result_to_status(state.stats.last_result.load(Ordering::Relaxed));
            if status > snap.current_status {
                snap.current_status = status;
            }
        }
        snap
    } else if let Some(state) = guard.get(&player_id) {
        AndroidZeroCopySnapshot {
            true_zero_copy_frames: state.stats.true_zero_copy.load(Ordering::Relaxed),
            cpu_assisted_frames: state.stats.cpu_assisted.load(Ordering::Relaxed),
            failed_frames: state.stats.failed.load(Ordering::Relaxed),
            current_status: last_result_to_status(state.stats.last_result.load(Ordering::Relaxed)),
        }
    } else {
        AndroidZeroCopySnapshot {
            true_zero_copy_frames: 0,
            cpu_assisted_frames: 0,
            failed_frames: 0,
            current_status: ZeroCopyStatus::Waiting,
        }
    }
}

/// Increment true zero-copy frame count for a player (called from video_texture.rs)
pub fn record_true_zero_copy(player_id: u64) {
    with_player_stats(player_id, |s| {
        s.true_zero_copy.fetch_add(1, Ordering::Relaxed);
        s.last_result
            .store(FRAME_RESULT_ZERO_COPY, Ordering::Relaxed);
    });
}

pub fn request_cpu_readable_images(player_id: u64) {
    with_player_stats(player_id, |s| {
        s.wants_cpu_readable.store(true, Ordering::Relaxed);
    });
}

pub fn wants_cpu_readable_images(player_id: u64) -> bool {
    PLAYER_QUEUES
        .get()
        .and_then(|queues| {
            let guard = queues.read();
            let state = guard.get(&player_id)?;
            Some(state.stats.wants_cpu_readable.load(Ordering::Relaxed))
        })
        .unwrap_or(false)
}

pub(crate) fn request_cpu_readable_images_for(owner: &(dyn std::any::Any + Send + Sync)) {
    if let Some(frame) = owner.downcast_ref::<FrameOwner>() {
        let player_id = frame.0.lock().player_id;
        request_cpu_readable_images(player_id);
    }
}

#[no_mangle]
pub extern "C" fn Java_com_luminavideo_bridge_ExoPlayerBridge_nativeWantsCpuReadableImages(
    _env: JNIEnv,
    _this: JObject,
    player_id: jni::sys::jlong,
) -> jni::sys::jboolean {
    wants_cpu_readable_images(player_id as u64).into()
}

#[repr(C)]
struct AHardwareBufferDesc {
    width: u32,
    height: u32,
    layers: u32,
    format: u32,
    usage: u64,
    stride: u32,
    rfu0: u32,
    rfu1: u64,
}

pub(crate) unsafe fn hardware_buffer_usage(buffer: *mut std::ffi::c_void) -> u64 {
    extern "C" {
        fn AHardwareBuffer_describe(buffer: *mut std::ffi::c_void, desc: *mut AHardwareBufferDesc);
    }
    // SAFETY: the caller passes a live AHardwareBuffer and the out struct matches the NDK layout.
    unsafe {
        let mut desc = std::mem::zeroed::<AHardwareBufferDesc>();
        AHardwareBuffer_describe(buffer, &mut desc);
        desc.usage
    }
}

/// Increment CPU-assisted frame count for a player (called from video_texture.rs)
pub fn record_cpu_assisted(player_id: u64) {
    with_player_stats(player_id, |s| {
        s.cpu_assisted.fetch_add(1, Ordering::Relaxed);
        s.last_result
            .store(FRAME_RESULT_CPU_ASSISTED, Ordering::Relaxed);
    });
}

/// Increment failed frame count for a player (called from video_texture.rs)
pub fn record_import_failed(player_id: u64) {
    with_player_stats(player_id, |s| {
        s.failed.fetch_add(1, Ordering::Relaxed);
        s.last_result.store(FRAME_RESULT_FAILED, Ordering::Relaxed);
    });
}

// ============================================================================
// lumina-video Bridge JNI Entry Points
// ============================================================================
//
// These JNI functions are called from com.luminavideo.bridge.ExoPlayerBridge
// for zero-copy HardwareBuffer submission.
//
// Tracking: lumina-video-5hd

use std::collections::{HashMap, VecDeque};
use std::sync::OnceLock;

/// Per-player frame queues for HardwareBuffer submissions.
/// Each player has its own queue to avoid frame stealing between players.
/// Max queue size per player to prevent unbounded memory growth.
const MAX_QUEUE_SIZE_PER_PLAYER: usize = 8;

/// Per-player state combining the frame queue and zero-copy stats.
/// Co-locating these avoids the need for a separate global stats map.
struct PlayerState {
    queue: VecDeque<AndroidVideoFrame>,
    stats: PerPlayerStats,
    order: crate::frame_order::FrameOrder,
}

/// Per-player queues for multi-player isolation.
/// Uses parking_lot::RwLock for efficient concurrent access.
static PLAYER_QUEUES: OnceLock<parking_lot::RwLock<HashMap<u64, PlayerState>>> = OnceLock::new();

/// Legacy single-player queue for backward compatibility (player_id = 0).
/// The rendering thread reads from this queue to get zero-copy frames.
static HARDWARE_BUFFER_QUEUE: OnceLock<crossbeam_channel::Sender<AndroidVideoFrame>> =
    OnceLock::new();
static HARDWARE_BUFFER_RECEIVER: OnceLock<crossbeam_channel::Receiver<AndroidVideoFrame>> =
    OnceLock::new();

// NOTE: NDK ImageReader integration is disabled for now.
//
// The ndk crate's ImageReader is !Send because it wraps a raw pointer to AImageReader.
// This means we can't store it in a static HashMap. The ImageReader must stay on the
// thread that created it (for callback delivery).
//
// Future work: Either:
// 1. Create the NDK ImageReader on the JNI callback thread and keep it there
// 2. Use raw ndk-sys calls with manual lifetime management
// 3. Accept that Java ImageReader is sufficient (fence_fd=-1, queue barrier provides sync)
//
// For now, the Java ImageReader path works correctly. The queue ownership transfer
// barrier (VK_QUEUE_FAMILY_EXTERNAL) provides sufficient synchronization in most cases.
// The fence FD would provide tighter sync for edge cases with very fast decode.
//
// Tracking: Consider creating a beads issue for this future work.

type FrameWake = std::sync::Arc<dyn Fn() + Send + Sync>;

static FRAME_WAKERS: OnceLock<parking_lot::RwLock<HashMap<u64, FrameWake>>> = OnceLock::new();

pub fn set_frame_waker(player_id: u64, waker: FrameWake) {
    FRAME_WAKERS
        .get_or_init(|| parking_lot::RwLock::new(HashMap::new()))
        .write()
        .insert(player_id, waker);
}

pub fn clear_frame_waker(player_id: u64) {
    if let Some(wakers) = FRAME_WAKERS.get() {
        wakers.write().remove(&player_id);
    }
}

fn wake_frame_consumer(player_id: u64) {
    let waker = FRAME_WAKERS
        .get()
        .and_then(|wakers| wakers.read().get(&player_id).cloned());
    if let Some(waker) = waker {
        waker();
    }
}

/// Initializes the per-player queues map.
fn init_player_queues() {
    let _ = PLAYER_QUEUES.get_or_init(|| parking_lot::RwLock::new(HashMap::new()));
}

/// AHardwareBuffer format constant for RGBA8 (matches Android's AHARDWAREBUFFER_FORMAT_R8G8B8A8_UNORM)
pub const AHARDWAREBUFFER_FORMAT_R8G8B8A8_UNORM: u32 = 1;

/// AHardwareBuffer format constant for NV12 (Y8Cb8Cr8_420).
/// This is the most common YUV format from MediaCodec video decoders.
/// AHARDWAREBUFFER_FORMAT_Y8Cb8Cr8_420 = 0x23 = 35
pub const AHARDWAREBUFFER_FORMAT_Y8CB8CR8_420: u32 = 35;

/// AHardwareBuffer format constant for YV12 (planar YUV 4:2:0).
/// Y plane followed by V plane then U plane.
/// AHARDWAREBUFFER_FORMAT_YV12 = 0x32315659 = 842094169
pub const AHARDWAREBUFFER_FORMAT_YV12: u32 = 0x32315659;

/// Returns true if the AHardwareBuffer format is a YUV format requiring multi-plane import.
pub fn is_yuv_hardware_buffer_format(format: u32) -> bool {
    matches!(
        format,
        AHARDWAREBUFFER_FORMAT_Y8CB8CR8_420 | AHARDWAREBUFFER_FORMAT_YV12
    )
}

/// Returns true if this AHardwareBuffer format should be attempted via the YUV import path.
///
/// This is intentionally broader than `is_yuv_hardware_buffer_format`:
/// vendor decoder formats (e.g. UBWC/SBWC/AFBC-backed external formats) are not part of
/// the public AHB format enum but are valid YUV candidates for Vulkan external-format import.
pub fn is_yuv_candidate_hardware_buffer_format(format: u32) -> bool {
    // Reject invalid/unknown format 0 and known non-YUV formats
    format != 0 && format != AHARDWAREBUFFER_FORMAT_R8G8B8A8_UNORM
}

/// Returns true if the AHardwareBuffer format is YV12 (3-plane: Y, V, U).
///
/// YV12 is a planar format where V comes before U, which is opposite to I420/YUV420p.
/// When importing YV12 buffers, the U and V planes must be swapped to match the
/// shader's expected order (Y, U, V).
pub fn is_yv12_format(format: u32) -> bool {
    format == AHARDWAREBUFFER_FORMAT_YV12
}

#[cfg(test)]
mod format_routing_tests {
    use super::*;

    // Known vendor-proprietary HW decoder formats (not in public AHB enum).
    // These are the formats that were previously misrouted to the dead-end else branch.
    const QUALCOMM_UBWC: u32 = 0x7FA30C06; // Snapdragon (S21, Pixel 5, etc.)
    const QUALCOMM_UBWC_NV12: u32 = 0x7FA30C04; // Older Snapdragon UBWC variant
    const SAMSUNG_SBWC: u32 = 0x7FA30C07; // Exynos (Galaxy S series, non-US)
    const MEDIATEK_AFBC: u32 = 0x7F000001; // Dimensity chipsets
    const GOOGLE_TENSOR: u32 = 0x7F000100; // Pixel 6+

    #[test]
    fn rgba_routes_to_rgba_path_not_yuv() {
        assert!(!is_yuv_hardware_buffer_format(
            AHARDWAREBUFFER_FORMAT_R8G8B8A8_UNORM
        ));
        assert!(!is_yuv_candidate_hardware_buffer_format(
            AHARDWAREBUFFER_FORMAT_R8G8B8A8_UNORM
        ));
    }

    #[test]
    fn known_yuv_formats_route_to_yuv_path() {
        // NV12
        assert!(is_yuv_hardware_buffer_format(
            AHARDWAREBUFFER_FORMAT_Y8CB8CR8_420
        ));
        assert!(is_yuv_candidate_hardware_buffer_format(
            AHARDWAREBUFFER_FORMAT_Y8CB8CR8_420
        ));

        // YV12
        assert!(is_yuv_hardware_buffer_format(AHARDWAREBUFFER_FORMAT_YV12));
        assert!(is_yuv_candidate_hardware_buffer_format(
            AHARDWAREBUFFER_FORMAT_YV12
        ));
    }

    #[test]
    fn vendor_formats_route_to_yuv_path() {
        let vendor_formats = [
            (QUALCOMM_UBWC, "Qualcomm UBWC"),
            (QUALCOMM_UBWC_NV12, "Qualcomm UBWC NV12"),
            (SAMSUNG_SBWC, "Samsung SBWC"),
            (MEDIATEK_AFBC, "MediaTek AFBC"),
            (GOOGLE_TENSOR, "Google Tensor"),
        ];

        for (format, name) in vendor_formats {
            // Must NOT be classified as strict YUV (used for PixelFormat metadata)
            assert!(
                !is_yuv_hardware_buffer_format(format),
                "{name} (0x{format:08x}) should not be strict YUV"
            );
            // Must be classified as YUV candidate (routing to zero-copy pipeline)
            assert!(
                is_yuv_candidate_hardware_buffer_format(format),
                "{name} (0x{format:08x}) should be a YUV candidate"
            );
        }
    }

    #[test]
    fn strict_yuv_is_subset_of_candidate() {
        // Every format recognized by the strict classifier must also be recognized by the candidate
        let all_formats = [
            AHARDWAREBUFFER_FORMAT_R8G8B8A8_UNORM,
            AHARDWAREBUFFER_FORMAT_Y8CB8CR8_420,
            AHARDWAREBUFFER_FORMAT_YV12,
            QUALCOMM_UBWC,
            QUALCOMM_UBWC_NV12,
            SAMSUNG_SBWC,
            MEDIATEK_AFBC,
            GOOGLE_TENSOR,
            0, // edge case: format zero
        ];

        for format in all_formats {
            if is_yuv_hardware_buffer_format(format) {
                assert!(
                    is_yuv_candidate_hardware_buffer_format(format),
                    "strict⊆candidate violated for format 0x{format:08x}"
                );
            }
        }
    }

    #[test]
    fn format_zero_rejected_as_yuv_candidate() {
        assert!(
            !is_yuv_candidate_hardware_buffer_format(0),
            "format 0 (unknown/invalid) must not be treated as YUV candidate"
        );
    }

    #[test]
    fn yv12_helper_consistent() {
        assert!(is_yv12_format(AHARDWAREBUFFER_FORMAT_YV12));
        assert!(!is_yv12_format(AHARDWAREBUFFER_FORMAT_Y8CB8CR8_420));
        assert!(!is_yv12_format(AHARDWAREBUFFER_FORMAT_R8G8B8A8_UNORM));
        assert!(!is_yv12_format(QUALCOMM_UBWC));
    }
}

/// Counter for generating unique player IDs
static NEXT_PLAYER_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

/// Generates a unique player ID for multi-player isolation.
/// Each ExoPlayerBridge instance should call this once and use the returned ID
/// for all frame submissions.
pub fn generate_player_id() -> u64 {
    NEXT_PLAYER_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}

/// Represents a video frame backed by an AHardwareBuffer.
/// Used for zero-copy rendering via Vulkan external memory.
pub struct AndroidVideoFrame {
    /// Raw AHardwareBuffer pointer (owned, must call AHardwareBuffer_release on drop)
    pub buffer: *mut std::ffi::c_void,
    /// Frame width in pixels
    pub width: u32,
    /// Frame height in pixels
    pub height: u32,
    /// Presentation timestamp in nanoseconds
    pub timestamp_ns: i64,
    /// AHardwareBuffer format (from AHardwareBuffer_describe)
    /// Use AHARDWAREBUFFER_FORMAT_R8G8B8A8_UNORM (1) for RGBA, other values typically indicate YUV
    pub format: u32,
    /// Player ID for multi-player isolation (0 = legacy/unknown)
    pub player_id: u64,
    /// Sync fence file descriptor from the producer (MediaCodec).
    /// -1 means no fence (already signaled or not available).
    /// The consumer (Vulkan) must wait on this fence before reading the buffer.
    /// This is critical for correct synchronization with hardware video decoders.
    pub fence_fd: i32,
    /// Id of the Java `Image` backing this frame (0 = none). The Image is closed
    /// by the bridge once this frame is dropped.
    pub image_id: u64,
}

static RELEASED_IMAGE_IDS: OnceLock<
    parking_lot::Mutex<HashMap<u64, crate::frame_order::DeferredRelease>>,
> = OnceLock::new();

const FRAMES_IN_FLIGHT_BEFORE_IMAGE_CLOSE: usize = 3;
const FRAMES_ON_SCREEN_AND_NEXT: usize = 2;
const IMAGES_FOR_THE_DECODER: usize = 3;

pub const IMAGE_POOL: crate::frame_order::ImagePool = crate::frame_order::ImagePool {
    handoff: MAX_QUEUE_SIZE_PER_PLAYER,
    renderer: crate::frame_queue::DEFAULT_BUFFER_SIZE + FRAMES_ON_SCREEN_AND_NEXT,
    deferred: FRAMES_IN_FLIGHT_BEFORE_IMAGE_CLOSE,
    decoder: IMAGES_FOR_THE_DECODER,
};

static POOL_DROPS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

#[no_mangle]
pub extern "C" fn Java_com_luminavideo_bridge_ExoPlayerBridge_nativeImagePoolSize(
    _env: JNIEnv,
    _this: JObject,
) -> jint {
    IMAGE_POOL.images() as jint
}

#[no_mangle]
pub extern "C" fn Java_com_luminavideo_bridge_ExoPlayerBridge_nativeImagesHeldAtMost(
    _env: JNIEnv,
    _this: JObject,
) -> jint {
    IMAGE_POOL.held_at_most() as jint
}

fn released_image_ids(
) -> &'static parking_lot::Mutex<HashMap<u64, crate::frame_order::DeferredRelease>> {
    RELEASED_IMAGE_IDS.get_or_init(|| parking_lot::Mutex::new(HashMap::new()))
}

fn register_image_release_player(player_id: u64) {
    released_image_ids()
        .lock()
        .entry(player_id)
        .or_insert_with(|| {
            crate::frame_order::DeferredRelease::new(FRAMES_IN_FLIGHT_BEFORE_IMAGE_CLOSE)
        });
}

fn unregister_image_release_player(player_id: u64) {
    release_clocks().lock().remove(&player_id);
    released_image_ids().lock().remove(&player_id);
}

fn mark_image_released(player_id: u64, image_id: u64) {
    if let Some(release) = released_image_ids().lock().get_mut(&player_id) {
        release.frame_dropped(image_id);
    }
}

fn take_released_image_ids(player_id: u64) -> Vec<u64> {
    released_image_ids()
        .lock()
        .get_mut(&player_id)
        .map(|release| release.take_ready())
        .unwrap_or_default()
}

// SAFETY: AndroidVideoFrame can be sent and shared between threads because:
// - The raw AHardwareBuffer pointer is an opaque handle that Android guarantees
//   is safe to use from any thread (per NDK documentation).
// - AHardwareBuffer_release() is explicitly documented as thread-safe.
// - All other fields (width, height, timestamp_ns, format, player_id) are Copy types.
// - The pointer is not mutated after creation; only Drop reads it.
unsafe impl Send for AndroidVideoFrame {}

struct FrameOwner(parking_lot::Mutex<AndroidVideoFrame>);

// SAFETY: the frame is only touched through the mutex and its buffer is reference counted
// by AHardwareBuffer, so sharing the owner between threads cannot alias a mutable access.
unsafe impl Sync for FrameOwner {}
unsafe impl Sync for AndroidVideoFrame {}

impl Drop for AndroidVideoFrame {
    fn drop(&mut self) {
        if !self.buffer.is_null() {
            // AHardwareBuffer_release is safe to call from any thread
            extern "C" {
                fn AHardwareBuffer_release(buffer: *mut std::ffi::c_void);
            }
            unsafe {
                AHardwareBuffer_release(self.buffer);
            }
        }

        // Close the sync fence FD if we own it (not yet consumed by Vulkan)
        // -1 means no fence or already signaled
        if self.fence_fd >= 0 {
            extern "C" {
                fn close(fd: i32) -> i32;
            }
            unsafe {
                close(self.fence_fd);
            }
        }

        if self.image_id != 0 {
            mark_image_released(self.player_id, self.image_id);
        }
    }
}

/// Initializes the HardwareBuffer queue.
/// Called automatically on first use.
fn init_hardware_buffer_queue() {
    let (sender, receiver) = crossbeam_channel::bounded(8);
    let _ = HARDWARE_BUFFER_QUEUE.set(sender);
    let _ = HARDWARE_BUFFER_RECEIVER.set(receiver);
}

fn reset_player_frame_order(player_id: u64) {
    if let Some(clock) = release_clocks().lock().get_mut(&player_id) {
        clock.forget();
    }
    if let Some(queues) = PLAYER_QUEUES.get() {
        if let Some(state) = queues.write().get_mut(&player_id) {
            state.order.reset();
        }
    }
}

/// Gets the next available HardwareBuffer frame for a specific player, if any.
/// Called by the rendering thread to get zero-copy frames.
///
/// Each player has its own queue, so frames from one player never affect another.
/// Use player_id=0 to accept any frame (legacy/single-player mode via shared queue).
pub fn try_receive_hardware_buffer_for_player(player_id: u64) -> Option<AndroidVideoFrame> {
    receive_hardware_buffer(player_id, false)
}

/// Like `try_receive_hardware_buffer_for_player` but returns the oldest pending frame
/// instead of collapsing the backlog, for consumers that need every frame in order (MoQ).
pub fn try_receive_hardware_buffer_ordered_for_player(player_id: u64) -> Option<AndroidVideoFrame> {
    receive_hardware_buffer(player_id, true)
}

fn receive_hardware_buffer(player_id: u64, ordered: bool) -> Option<AndroidVideoFrame> {
    // Legacy mode (player_id=0): use the shared queue for backward compatibility
    if player_id == 0 {
        let receiver = HARDWARE_BUFFER_RECEIVER.get()?;
        return receiver.try_recv().ok();
    }

    // Per-player mode: pop from this player's dedicated queue
    let queues = PLAYER_QUEUES.get()?;
    let mut queues_guard = queues.write();
    let state = queues_guard.get_mut(&player_id)?;
    let before = state.order.out_of_order;
    let frame = if ordered {
        state
            .order
            .pop_front_ordered(&mut state.queue, |f| f.timestamp_ns)
    } else {
        state.order.pop_latest(&mut state.queue, |f| f.timestamp_ns)
    };
    if state.order.out_of_order != before {
        tracing::warn!(
            "player {} dropped out of order frame, total {}",
            player_id,
            state.order.out_of_order
        );
    }
    frame
}

/// Gets the next available HardwareBuffer frame, if any (legacy single-player mode).
/// Called by the rendering thread to get zero-copy frames.
pub fn try_receive_hardware_buffer() -> Option<AndroidVideoFrame> {
    try_receive_hardware_buffer_for_player(0)
}

/// Returns true if a HardwareBuffer frame is pending for the given player.
/// Non-consuming peek used by wait_for_frame to avoid 100ms timeout spin.
pub fn has_pending_hardware_buffer(player_id: u64) -> bool {
    if player_id == 0 {
        HARDWARE_BUFFER_RECEIVER
            .get()
            .map(|r| !r.is_empty())
            .unwrap_or(false)
    } else {
        PLAYER_QUEUES
            .get()
            .map(|queues| {
                queues
                    .read()
                    .get(&player_id)
                    .map(|s| !s.queue.is_empty())
                    .unwrap_or(false)
            })
            .unwrap_or(false)
    }
}

/// Releases a player's frame queue, freeing any pending frames.
///
/// Call this when an ExoPlayerBridge is released to prevent memory leaks
/// in long-running apps that create/destroy many players.
///
/// For legacy mode (player_id=0), this is a no-op since the shared queue
/// is meant to persist for the app lifetime.
pub fn release_player_queue(player_id: u64) {
    if player_id == 0 {
        return; // Legacy mode uses shared queue, don't clear
    }
    if let Some(queues) = PLAYER_QUEUES.get() {
        clear_frame_waker(player_id);
        let mut queues_guard = queues.write();
        if let Some(removed_state) = queues_guard.remove(&player_id) {
            let frame_count = removed_state.queue.len();
            if frame_count > 0 {
                tracing::debug!(
                    "Released player {} queue with {} pending frames",
                    player_id,
                    frame_count
                );
            }
            // Frames and stats are dropped here, releasing AHardwareBuffers
        }
    }
}

/// JNI entry point for generating a unique player ID.
///
/// Called by ExoPlayerBridge.initializeWithPlayer() to get a per-player ID.
/// IDs start from 1; 0 is reserved for legacy shared queue fallback.
#[no_mangle]
pub extern "C" fn Java_com_luminavideo_bridge_ExoPlayerBridge_nativeGeneratePlayerId(
    _env: JNIEnv,
    _this: JObject,
) -> jlong {
    generate_player_id() as jlong
}

/// JNI entry point for releasing a player's frame queue.
///
/// Called by ExoPlayerBridge.release() to clean up the player's queue
/// and free any pending frames. This prevents memory leaks in long-running
/// apps that create/destroy many players.
///
/// # Arguments
///
/// - `player_id`: The player ID returned by nativeGeneratePlayerId
#[no_mangle]
pub extern "C" fn Java_com_luminavideo_bridge_ExoPlayerBridge_nativeReleasePlayer(
    _env: JNIEnv,
    _this: JObject,
    player_id: jlong,
) {
    release_player_queue(player_id as u64);
    unregister_image_release_player(player_id as u64);

    // NOTE: NDK ImageReader cleanup was removed - using Java ImageReader path
    // which handles its own lifecycle in Kotlin.
}

/// Returns the ids of submitted frames whose native frame has been dropped, so the
/// bridge can close the matching Java `Image`s.
#[no_mangle]
pub extern "C" fn Java_com_luminavideo_bridge_ExoPlayerBridge_nativeTakeReleasedImageIds<'l>(
    env: JNIEnv<'l>,
    _this: JObject,
    player_id: jlong,
) -> jni::sys::jlongArray {
    let ids: Vec<jlong> = take_released_image_ids(player_id as u64)
        .into_iter()
        .map(|id| id as jlong)
        .collect();
    let Ok(array) = env.new_long_array(ids.len() as jint) else {
        return std::ptr::null_mut();
    };
    if env.set_long_array_region(&array, 0, &ids).is_err() {
        return std::ptr::null_mut();
    }
    array.into_raw()
}

/// JNI entry point for video size change notification.
///
/// Called by ExoPlayerBridge when ExoPlayer reports a new video size.
///
/// NOTE: NDK ImageReader integration is currently disabled due to threading constraints
/// (ImageReader is !Send). The Java ImageReader path continues to work, passing fence_fd=-1.
/// The queue ownership transfer barrier provides synchronization in most cases.
///
/// Future work: Implement proper thread-local NDK ImageReader management.
#[no_mangle]
pub extern "C" fn Java_com_luminavideo_bridge_ExoPlayerBridge_nativeOnVideoSizeChanged(
    _env: JNIEnv,
    _this: JObject,
    native_handle: jlong,
    width: jint,
    height: jint,
) {
    tracing::info!(
        "nativeOnVideoSizeChanged: handle={}, {}x{} (using Java ImageReader, fence_fd=-1)",
        native_handle,
        width,
        height
    );
    // Update SharedState with new dimensions so AndroidVideoDecoder::dimensions() returns correct values
    if let Some(state) = get_native_state(native_handle) {
        let mut state = state.lock();
        state.width = width as u32;
        state.height = height as u32;
        tracing::info!("Video size updated in SharedState: {}x{}", width, height);
    } else {
        tracing::warn!(
            "nativeOnVideoSizeChanged: handle {} not found!",
            native_handle
        );
    }
}

/// JNI entry point for playback state change notification.
///
/// Called by ExoPlayerBridge when ExoPlayer's playback state changes.
/// Maps to ExoPlayer's Player.STATE_* constants (1=IDLE, 2=BUFFERING, 3=READY, 4=ENDED).
#[no_mangle]
pub extern "C" fn Java_com_luminavideo_bridge_ExoPlayerBridge_nativeOnPlaybackStateChanged(
    _env: JNIEnv,
    _this: JObject,
    native_handle: jlong,
    state_value: jint,
) {
    tracing::debug!(
        "nativeOnPlaybackStateChanged: handle={}, state={}",
        native_handle,
        state_value
    );
    if let Some(state) = get_native_state(native_handle) {
        let mut state = state.lock();
        state.playback_state = state_value;
    }
}

/// JNI entry point for ExoPlayer error notification.
///
/// Called by ExoPlayerBridge when ExoPlayer encounters a playback error.
#[no_mangle]
pub extern "C" fn Java_com_luminavideo_bridge_ExoPlayerBridge_nativeOnError(
    mut env: JNIEnv,
    _this: JObject,
    native_handle: jlong,
    error_message: jni::objects::JString,
) {
    let error: String = env
        .get_string(&error_message)
        .map(|s| s.into())
        .unwrap_or_else(|_| "Unknown error".to_string());

    tracing::error!("nativeOnError: handle={}, error={}", native_handle, error);
    if let Some(state) = get_native_state(native_handle) {
        let mut state = state.lock();
        state.media.set_player_error(Some(error.clone()));
        state.last_error = Some(error);
    }
}

/// JNI entry point for duration change notification.
///
/// Called by ExoPlayerBridge when the video duration becomes known.
#[no_mangle]
pub extern "C" fn Java_com_luminavideo_bridge_ExoPlayerBridge_nativeOnDurationChanged(
    _env: JNIEnv,
    _this: JObject,
    native_handle: jlong,
    duration_ms: jlong,
) {
    tracing::info!(
        "nativeOnDurationChanged: handle={}, duration_ms={}",
        native_handle,
        duration_ms
    );
    if let Some(state) = get_native_state(native_handle) {
        let mut state = state.lock();
        state.duration_ms = duration_ms;
    }
}

/// JNI entry point for HardwareBuffer submission from Kotlin.
///
/// Called by ExoPlayerBridge.nativeSubmitHardwareBuffer().
/// The HardwareBuffer is converted to an AHardwareBuffer* and queued for rendering.
///
/// # Safety
///
/// - `buffer` must be a valid HardwareBuffer JNI object
/// - The HardwareBuffer is retained by this function (AHardwareBuffer_acquire called)
/// - The caller (Java) can safely close their Image after this returns
/// - `player_id` should be the value returned by nativeGeneratePlayerId
/// - `fence_fd` is the sync fence from the producer (-1 if none/already signaled)
#[no_mangle]
pub extern "C" fn Java_com_luminavideo_bridge_ExoPlayerBridge_nativeSubmitHardwareBuffer(
    env: JNIEnv,
    _this: JObject,
    buffer: JObject,
    timestamp_ns: jlong,
    width: jint,
    height: jint,
    player_id: jlong,
    fence_fd: jint,
    image_id: jlong,
    position_ms: jlong,
) {
    let media_ns = film_time_ns(player_id as u64, timestamp_ns, position_ms);
    submit_hardware_buffer(
        env,
        buffer,
        media_ns,
        width,
        height,
        player_id,
        fence_fd,
        image_id as u64,
    );
}

static RELEASE_CLOCKS: OnceLock<
    parking_lot::Mutex<HashMap<u64, crate::frame_order::ReleaseClock>>,
> = OnceLock::new();

fn release_clocks() -> &'static parking_lot::Mutex<HashMap<u64, crate::frame_order::ReleaseClock>> {
    RELEASE_CLOCKS.get_or_init(|| parking_lot::Mutex::new(HashMap::new()))
}

fn film_time_ns(player_id: u64, release_ns: i64, position_ms: i64) -> i64 {
    let mut clocks = release_clocks().lock();
    let clock = clocks.entry(player_id).or_default();
    let before = clock.guessed;
    let media_ns = clock.media_ns(release_ns, position_ms.max(0) * 1_000_000);
    if clock.guessed != before && clock.guessed.is_power_of_two() {
        tracing::info!(
            "android frames: {} frames so far came with no film time from the player and were timed from its position (player {player_id})",
            clock.guessed
        );
    }
    media_ns
}

#[no_mangle]
pub extern "C" fn Java_com_luminavideo_bridge_ExoPlayerBridge_nativeOnFrameTime(
    _env: JNIEnv,
    _this: JObject,
    player_id: jlong,
    release_ns: jlong,
    presentation_us: jlong,
) {
    release_clocks()
        .lock()
        .entry(player_id as u64)
        .or_default()
        .note(release_ns, presentation_us);
}

/// Submits a HardwareBuffer without an Image to release later (MoQ bridge).
pub fn submit_hardware_buffer_untracked(
    env: JNIEnv,
    buffer: JObject,
    timestamp_ns: jlong,
    width: jint,
    height: jint,
    player_id: jlong,
    fence_fd: jint,
) {
    submit_hardware_buffer(
        env,
        buffer,
        timestamp_ns,
        width,
        height,
        player_id,
        fence_fd,
        0,
    );
}

#[allow(clippy::too_many_arguments)]
fn submit_hardware_buffer(
    env: JNIEnv,
    buffer: JObject,
    timestamp_ns: jlong,
    width: jint,
    height: jint,
    player_id: jlong,
    fence_fd: jint,
    image_id: u64,
) {
    // Ensure queues are initialized
    if HARDWARE_BUFFER_QUEUE.get().is_none() {
        init_hardware_buffer_queue();
    }
    init_player_queues();

    // Convert Java HardwareBuffer to native AHardwareBuffer*
    extern "C" {
        fn AHardwareBuffer_fromHardwareBuffer(
            env: *mut std::ffi::c_void,
            hardware_buffer: *mut std::ffi::c_void,
        ) -> *mut std::ffi::c_void;
        fn AHardwareBuffer_acquire(buffer: *mut std::ffi::c_void);
        fn AHardwareBuffer_describe(buffer: *mut std::ffi::c_void, desc: *mut AHardwareBufferDesc);
    }

    let ahb = unsafe {
        let env_ptr = env.get_raw() as *mut std::ffi::c_void;
        let buffer_ptr = buffer.as_raw() as *mut std::ffi::c_void;
        AHardwareBuffer_fromHardwareBuffer(env_ptr, buffer_ptr)
    };

    if ahb.is_null() {
        tracing::warn!(
            "nativeSubmitHardwareBuffer: AHardwareBuffer_fromHardwareBuffer returned null"
        );
        return;
    }

    // Query the buffer format using AHardwareBuffer_describe
    let format = unsafe {
        let mut desc = std::mem::zeroed::<AHardwareBufferDesc>();
        AHardwareBuffer_describe(ahb, &mut desc);
        desc.format
    };

    // Acquire a reference to keep the buffer alive
    // Rust now owns this reference and will release it when AndroidVideoFrame is dropped
    unsafe {
        AHardwareBuffer_acquire(ahb);
    }

    let player_id_u64 = player_id as u64;

    let frame = AndroidVideoFrame {
        buffer: ahb,
        width: width as u32,
        height: height as u32,
        timestamp_ns,
        format,
        player_id: player_id_u64,
        fence_fd,
        image_id,
    };

    if image_id != 0 {
        register_image_release_player(player_id_u64);
    }

    // Route to the appropriate queue based on player_id
    if player_id_u64 == 0 {
        // Legacy mode: use shared queue for backward compatibility
        if let Some(sender) = HARDWARE_BUFFER_QUEUE.get() {
            if let Err(e) = sender.try_send(frame) {
                tracing::debug!("HardwareBuffer queue full, dropping frame: {:?}", e);
            }
        }
    } else {
        // Per-player mode: route to player's dedicated queue
        if let Some(queues) = PLAYER_QUEUES.get() {
            let mut queues_guard = queues.write();
            let state = queues_guard
                .entry(player_id_u64)
                .or_insert_with(|| PlayerState {
                    queue: VecDeque::new(),
                    stats: PerPlayerStats::new(),
                    order: Default::default(),
                });

            // Enforce max queue size per player
            if state.queue.len() >= MAX_QUEUE_SIZE_PER_PLAYER {
                // Drop oldest frame to make room
                if let Some(old_frame) = state.queue.pop_front() {
                    let dropped = POOL_DROPS.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
                    if dropped.is_power_of_two() {
                        tracing::warn!(
                            "android frames: the renderer is behind the decoder, {dropped} decoded frames dropped unseen so far (player {player_id_u64}, queue of {MAX_QUEUE_SIZE_PER_PLAYER})"
                        );
                    }
                    tracing::debug!(
                        "Player {} queue full, dropping oldest frame (ts={})",
                        player_id_u64,
                        old_frame.timestamp_ns
                    );
                    // old_frame is dropped here, releasing AHardwareBuffer
                }
            }
            state.queue.push_back(frame);
        }
        wake_frame_consumer(player_id_u64);
    }
}

#[no_mangle]
pub extern "C" fn Java_com_luminavideo_bridge_ExoPlayerBridge_nativeOnAudioOutput(
    mut env: JNIEnv,
    _this: JObject,
    native_handle: jlong,
    payload: jni::objects::JString,
) {
    let payload: String = match env.get_string(&payload) {
        Ok(s) => s.into(),
        Err(_) => return,
    };
    let Some(state) = get_native_state(native_handle) else {
        return;
    };
    let out = crate::android_audio::opened_output(&payload);
    match &out {
        Some(o) => tracing::info!(
            "audio output opened: {} at {} Hz, passthrough {} (from {})",
            o.display(),
            o.sample_rate.unwrap_or_default(),
            o.passthrough,
            payload.replace('\t', " ")
        ),
        None => tracing::info!("audio output closed"),
    }
    let media = state.lock().media.clone();
    media.set_audio_out(out);
}

#[no_mangle]
pub extern "C" fn Java_com_luminavideo_bridge_ExoPlayerBridge_nativeOnMediaInfo(
    mut env: JNIEnv,
    _this: JObject,
    native_handle: jlong,
    payload: jni::objects::JString,
) {
    let payload: String = match env.get_string(&payload) {
        Ok(s) => s.into(),
        Err(_) => return,
    };
    if let Some(state) = get_native_state(native_handle) {
        let (media, generation) = {
            let guard = state.lock();
            (guard.media.clone(), Arc::clone(&guard.generation))
        };
        crate::android_media::publish_media_payload(&media, &generation, &payload);
    }
}

#[no_mangle]
pub extern "C" fn Java_com_luminavideo_bridge_ExoPlayerBridge_nativeOnSpeedChanged(
    _env: JNIEnv,
    _this: JObject,
    native_handle: jlong,
    speed: jni::sys::jfloat,
) {
    if let Some(state) = get_native_state(native_handle) {
        let media = state.lock().media.clone();
        crate::android_media::apply_speed(&media, speed);
    }
}

#[no_mangle]
pub extern "C" fn Java_com_luminavideo_bridge_ExoPlayerBridge_nativeOnCues(
    mut env: JNIEnv,
    _this: JObject,
    native_handle: jlong,
    stream: jni::objects::JString,
    start_ms: jlong,
    text: jni::objects::JString,
) {
    let stream: String = match env.get_string(&stream) {
        Ok(s) => s.into(),
        Err(_) => return,
    };
    let text: String = match env.get_string(&text) {
        Ok(s) => s.into(),
        Err(_) => return,
    };
    if let Some(state) = get_native_state(native_handle) {
        let media = state.lock().media.clone();
        crate::android_media::push_cue_event(&media, Some(&stream), start_ms, &text);
    }
}
