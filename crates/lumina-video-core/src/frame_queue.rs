//! Frame queue for video playback.
//!
//! This module provides a thread-safe ring buffer for decoded video frames,
//! enabling smooth playback by decoupling decoding from rendering.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::Duration;

use parking_lot::{Condvar, Mutex};

use crate::audio::AudioHandle;
#[cfg(all(
    ffmpeg_backend,
    any(
        all(target_os = "linux", feature = "device-audio"),
        target_os = "macos",
        target_os = "windows"
    )
))]
use crate::audio_decoder::AudioDecoder;
use crate::video::{VideoDecoderBackend, VideoFrame};

/// Default number of frames to buffer ahead.
pub const DEFAULT_BUFFER_SIZE: usize = 5;

/// Commands sent to the decode thread.
#[derive(Debug, Clone)]
pub enum DecodeCommand {
    /// Start or resume decoding
    Play,
    /// Pause decoding
    Pause,
    /// Seek to a specific position
    Seek(Duration),
    /// Stop the decode thread
    Stop,
    /// Set muted state (sent to platform decoder: AVPlayer on iOS/macOS, ExoPlayer on Android).
    SetMuted(bool),
    /// Set volume level (sent to platform decoder: AVPlayer on iOS/macOS, ExoPlayer on Android).
    SetVolume(f32),
    SelectAudio(u32),
    SelectSubtitle(Option<u32>),
    SelectVariant(Option<u32>),
    SetSpeed(f32),
    SetAudioPreference(crate::audio_policy::OutputPreference),
}

/// A thread-safe queue of decoded video frames.
///
/// The FrameQueue manages a ring buffer of decoded frames with a producer
/// (decode thread) that fills the buffer and a consumer (render thread)
/// that takes frames for display.
pub struct FrameQueue {
    /// The decoded frames ready for display
    frames: Arc<Mutex<VecDeque<VideoFrame>>>,
    /// Maximum number of frames to buffer
    capacity: usize,
    /// Condition variable for signaling when frames are available
    frame_available: Arc<Condvar>,
    /// Condition variable for signaling when space is available
    space_available: Arc<Condvar>,
    /// Flag indicating the queue is being flushed (for seeking)
    flushing: Arc<AtomicBool>,
    /// Flag indicating end of stream reached
    eos: Arc<AtomicBool>,
    /// Flag indicating the queue has been stopped (for shutdown)
    stopped: Arc<AtomicBool>,
}

impl FrameQueue {
    /// Creates a new frame queue with the specified capacity.
    pub fn new(capacity: usize) -> Self {
        Self {
            frames: Arc::new(Mutex::new(VecDeque::with_capacity(capacity))),
            capacity,
            frame_available: Arc::new(Condvar::new()),
            space_available: Arc::new(Condvar::new()),
            flushing: Arc::new(AtomicBool::new(false)),
            eos: Arc::new(AtomicBool::new(false)),
            stopped: Arc::new(AtomicBool::new(false)),
        }
    }

    /// Creates a new frame queue with the default capacity.
    pub fn with_default_capacity() -> Self {
        Self::new(DEFAULT_BUFFER_SIZE)
    }

    /// Pushes a frame onto the queue.
    ///
    /// This will block if the queue is full, unless the queue is being flushed
    /// or stopped. Returns false if the queue is being flushed/stopped and the
    /// frame should be discarded.
    pub fn push(&self, frame: VideoFrame) -> bool {
        let mut frames = self.frames.lock();

        // Wait for space if queue is full
        while frames.len() >= self.capacity {
            // Check both flushing and stopped to avoid deadlock on shutdown
            if self.flushing.load(Ordering::Acquire) || self.stopped.load(Ordering::Acquire) {
                return false;
            }
            self.space_available.wait(&mut frames);
        }

        // Check again after waiting
        if self.flushing.load(Ordering::Acquire) || self.stopped.load(Ordering::Acquire) {
            return false;
        }

        frames.push_back(frame);
        self.frame_available.notify_one();
        true
    }

    /// Pushes a frame without blocking.
    ///
    /// Returns false if the queue is full, being flushed, or stopped.
    pub fn try_push(&self, frame: VideoFrame) -> bool {
        if self.flushing.load(Ordering::Acquire) || self.stopped.load(Ordering::Acquire) {
            return false;
        }

        let mut frames = self.frames.lock();
        if frames.len() >= self.capacity {
            return false;
        }

        frames.push_back(frame);
        self.frame_available.notify_one();
        true
    }

    /// Takes the next frame from the queue.
    ///
    /// Returns None if the queue is empty or end-of-stream has been reached.
    pub fn pop(&self) -> Option<VideoFrame> {
        let mut frames = self.frames.lock();
        tracing::trace!("pop(): queue len before pop = {}", frames.len());

        let frame = frames.pop_front();
        if frame.is_some() {
            self.space_available.notify_one();
        }
        frame
    }

    /// Takes the next frame, blocking until one is available.
    ///
    /// Returns None if end-of-stream is reached and the queue is empty.
    pub fn pop_blocking(&self, timeout: Duration) -> Option<VideoFrame> {
        let mut frames = self.frames.lock();

        // Wait for a frame if the queue is empty
        if frames.is_empty() {
            if self.eos.load(Ordering::Acquire) {
                return None;
            }

            let timeout_result = self.frame_available.wait_for(&mut frames, timeout);

            if timeout_result.timed_out() && frames.is_empty() {
                return None;
            }
        }

        let frame = frames.pop_front();
        if frame.is_some() {
            self.space_available.notify_one();
        }
        frame
    }

    /// Peeks at the next frame without removing it.
    pub fn peek(&self) -> Option<VideoFrame> {
        let frames = self.frames.lock();
        frames.front().cloned()
    }

    /// Returns the presentation timestamp of the next frame without removing it.
    pub fn peek_pts(&self) -> Option<Duration> {
        let frames = self.frames.lock();
        frames.front().map(|f| f.pts)
    }

    pub fn peek_pts_at(&self, index: usize) -> Option<Duration> {
        self.frames.lock().get(index).map(|f| f.pts)
    }

    /// Returns the number of frames currently in the queue.
    pub fn len(&self) -> usize {
        self.frames.lock().len()
    }

    /// Returns true if the queue is empty.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Returns true if the queue is full.
    pub fn is_full(&self) -> bool {
        self.len() >= self.capacity
    }

    /// Clears all frames from the queue for seeking.
    ///
    /// This sets the flushing flag to prevent new frames from being added,
    /// clears the queue, then resets both eos and flushing flags.
    ///
    /// The ordering of clearing eos before flushing is intentional:
    /// 1. Set flushing=true - blocks producers from pushing new frames
    /// 2. Clear the queue
    /// 3. Clear eos=false - reset end-of-stream state for new content
    /// 4. Clear flushing=false - allow producers to push new frames
    ///
    /// This ordering ensures that when flushing=false is visible, eos=false
    /// is also visible (Release ordering guarantees this). Producers check
    /// flushing before pushing, so they won't push until step 4, by which
    /// time eos has already been cleared.
    pub fn flush(&self) {
        self.flushing.store(true, Ordering::Release);

        // Wake up any blocked producers
        self.space_available.notify_all();

        let dropped_count = {
            let mut frames = self.frames.lock();
            let count = frames.len();
            frames.clear();
            count
        };

        tracing::debug!("FrameQueue::flush: dropped {} frames", dropped_count);

        // Clear eos before flushing so consumers see consistent state
        self.eos.store(false, Ordering::Release);
        self.flushing.store(false, Ordering::Release);
    }

    /// Marks that end-of-stream has been reached.
    pub fn set_eos(&self) {
        self.eos.store(true, Ordering::Release);
        self.frame_available.notify_all();
    }

    /// Returns true if end-of-stream has been reached.
    pub fn is_eos(&self) -> bool {
        self.eos.load(Ordering::Acquire)
    }

    /// Resets the end-of-stream flag.
    pub fn clear_eos(&self) {
        self.eos.store(false, Ordering::Release);
    }

    /// Stops the queue, waking any blocked producers.
    ///
    /// This is called during shutdown to ensure the decode thread doesn't
    /// deadlock while waiting for space in push().
    pub fn stop(&self) {
        self.stopped.store(true, Ordering::Release);
        // Wake up any blocked producers so they can exit
        self.space_available.notify_all();
        // Also wake consumers in case they're waiting
        self.frame_available.notify_all();
    }

    /// Returns true if the queue has been stopped.
    pub fn is_stopped(&self) -> bool {
        self.stopped.load(Ordering::Acquire)
    }
}

impl Default for FrameQueue {
    fn default() -> Self {
        Self::with_default_capacity()
    }
}

/// A video decode thread that fills a frame queue.
///
/// This runs decoding on a separate thread to avoid blocking the render thread.
pub struct DecodeThread {
    /// Handle to the decode thread
    handle: Option<JoinHandle<()>>,
    /// Channel to send commands to the decode thread
    command_tx: crossbeam_channel::Sender<DecodeCommand>,
    /// The frame queue being filled
    frame_queue: Arc<FrameQueue>,
    /// Flag to signal the thread should stop
    stop_flag: Arc<AtomicBool>,
    /// Shared duration (updated by decode thread, read by UI thread)
    duration: Arc<Mutex<Option<Duration>>>,
    /// Shared dimensions (updated by decode thread, read by UI thread)
    dimensions: Arc<Mutex<Option<(u32, u32)>>>,
    /// Shared frame rate (updated by decode thread, read by UI thread)
    frame_rate: Arc<Mutex<Option<f32>>>,
    /// Shared buffering percentage (0-100, updated by decode thread)
    buffering_percent: Arc<std::sync::atomic::AtomicI32>,
    accepted_speed: Arc<AtomicU32>,
    cancel: Option<Arc<AtomicBool>>,
}

impl DecodeThread {
    /// Creates and starts a new decode thread.
    ///
    /// The thread will start in a paused state.
    pub fn new<D: VideoDecoderBackend + Send + 'static>(
        decoder: D,
        frame_queue: Arc<FrameQueue>,
    ) -> Self {
        Self::with_audio_handle(decoder, frame_queue, None)
    }

    /// Creates and starts a new decode thread with optional audio handle.
    ///
    /// When an audio handle is provided, the decode thread will update
    /// the native position from the decoder's current_time() for A/V sync.
    /// This is used for native decoders (macOS AVPlayer, Android ExoPlayer)
    /// that have integrated playback control.
    pub fn with_audio_handle<D: VideoDecoderBackend + Send + 'static>(
        decoder: D,
        frame_queue: Arc<FrameQueue>,
        audio_handle: Option<AudioHandle>,
    ) -> Self {
        use std::sync::atomic::AtomicI32;

        let (command_tx, command_rx) = crossbeam_channel::unbounded();
        let stop_flag = Arc::new(AtomicBool::new(false));
        let duration = Arc::new(Mutex::new(None));
        let dimensions = Arc::new(Mutex::new(None));
        let frame_rate = Arc::new(Mutex::new(None));
        let buffering_percent = Arc::new(AtomicI32::new(0)); // Start unbuffered, decoder will update

        let queue = Arc::clone(&frame_queue);
        let stop = Arc::clone(&stop_flag);
        let dur = Arc::clone(&duration);
        let dims = Arc::clone(&dimensions);
        let fps = Arc::clone(&frame_rate);
        let buf = Arc::clone(&buffering_percent);
        let audio = audio_handle.clone();
        let accepted_speed = Arc::new(AtomicU32::new(1.0f32.to_bits()));
        let speed_ack = Arc::clone(&accepted_speed);
        let cancel = decoder.cancel_handle();

        let handle = thread::spawn(move || {
            decode_loop(
                decoder, queue, command_rx, stop, dur, dims, fps, buf, audio, speed_ack,
            );
        });

        Self {
            handle: Some(handle),
            command_tx,
            frame_queue,
            stop_flag,
            duration,
            dimensions,
            frame_rate,
            buffering_percent,
            accepted_speed,
            cancel,
        }
    }

    /// Starts or resumes decoding.
    pub fn play(&self) {
        let _ = self.command_tx.send(DecodeCommand::Play);
    }

    /// Pauses decoding.
    pub fn pause(&self) {
        let _ = self.command_tx.send(DecodeCommand::Pause);
    }

    /// Seeks to a specific position.
    ///
    /// This will flush the frame queue and start decoding from the new position.
    pub fn seek(&self, position: Duration) {
        self.frame_queue.flush();
        // Immediately show buffering indicator - HTTP streams need to rebuffer after seek
        self.buffering_percent.store(0, Ordering::Relaxed);
        let _ = self.command_tx.send(DecodeCommand::Seek(position));
    }

    /// Stops the decode thread.
    ///
    /// This stops the frame queue first to wake any blocked push() calls,
    /// preventing deadlock during shutdown.
    pub fn stop(&self) {
        // Stop the frame queue first to wake any blocked producers
        self.frame_queue.stop();
        self.stop_flag.store(true, Ordering::Release);
        if let Some(cancel) = &self.cancel {
            cancel.store(true, Ordering::Release);
        }
        let _ = self.command_tx.send(DecodeCommand::Stop);
    }

    /// Sets the muted state (sent to platform decoder: AVPlayer on iOS/macOS, ExoPlayer on Android).
    pub fn set_muted(&self, muted: bool) {
        let _ = self.command_tx.send(DecodeCommand::SetMuted(muted));
    }

    /// Sets the volume level (sent to platform decoder: AVPlayer on iOS/macOS, ExoPlayer on Android).
    pub fn set_volume(&self, volume: f32) {
        let _ = self.command_tx.send(DecodeCommand::SetVolume(volume));
    }

    pub fn set_audio_preference(&self, preference: crate::audio_policy::OutputPreference) {
        let _ = self
            .command_tx
            .send(DecodeCommand::SetAudioPreference(preference));
    }

    pub fn select_audio(&self, index: u32) {
        let _ = self.command_tx.send(DecodeCommand::SelectAudio(index));
    }

    pub fn select_subtitle(&self, index: Option<u32>) {
        let _ = self.command_tx.send(DecodeCommand::SelectSubtitle(index));
    }

    pub fn select_variant(&self, index: Option<u32>) {
        let _ = self.command_tx.send(DecodeCommand::SelectVariant(index));
    }

    pub fn set_speed(&self, speed: f32) {
        let _ = self.command_tx.send(DecodeCommand::SetSpeed(speed));
    }

    pub fn accepted_speed(&self) -> f32 {
        f32::from_bits(self.accepted_speed.load(Ordering::Acquire))
    }

    /// Returns a reference to the frame queue.
    pub fn frame_queue(&self) -> &Arc<FrameQueue> {
        &self.frame_queue
    }

    /// Returns the current known duration (updated by decode thread).
    pub fn duration(&self) -> Option<Duration> {
        *self.duration.lock()
    }

    /// Returns the current known dimensions (updated by decode thread).
    pub fn dimensions(&self) -> Option<(u32, u32)> {
        *self.dimensions.lock()
    }

    /// Returns the current known frame rate (updated by decode thread).
    pub fn frame_rate(&self) -> Option<f32> {
        *self.frame_rate.lock()
    }

    /// Returns the current buffering percentage (0-100).
    pub fn buffering_percent(&self) -> i32 {
        self.buffering_percent.load(Ordering::Relaxed)
    }
}

impl Drop for DecodeThread {
    fn drop(&mut self) {
        self.stop();
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PauseReason {
    Command,
    EndOfStream,
}

impl PauseReason {
    fn label(self) -> &'static str {
        match self {
            Self::Command => "command",
            Self::EndOfStream => "end of stream",
        }
    }
}

fn set_playing(
    playing: &mut bool,
    paused_reason: &mut Option<PauseReason>,
    new_playing: bool,
    reason: PauseReason,
) {
    if *playing == new_playing {
        return;
    }
    if new_playing {
        tracing::info!(
            paused_for = paused_reason.map(PauseReason::label).unwrap_or("unknown"),
            "decode_loop: playback resumed"
        );
        *paused_reason = None;
    } else {
        tracing::info!(reason = reason.label(), "decode_loop: playback paused");
        *paused_reason = Some(reason);
    }
    *playing = new_playing;
}

/// Result of processing a decode command.
#[allow(dead_code)] // Seeking variant only used with ffmpeg feature
enum CommandResult {
    /// Continue processing, optionally updating playing state
    Continue(Option<bool>),
    /// Stop the decode loop
    Stop,
    /// Seek in progress - keep playing but tolerate empty decodes
    #[allow(dead_code)]
    Seeking,
}

/// Processes a single decode command. Returns the result to apply.
fn process_decode_command<D: VideoDecoderBackend>(
    cmd: DecodeCommand,
    decoder: &mut D,
    frame_queue: &FrameQueue,
    accepted_speed: &AtomicU32,
) -> CommandResult {
    match cmd {
        DecodeCommand::Stop => return CommandResult::Stop,
        DecodeCommand::Play => {
            frame_queue.clear_eos();
            if let Err(e) = decoder.resume() {
                tracing::error!("Failed to resume decoder: {}", e);
            }
            return CommandResult::Continue(Some(true));
        }
        DecodeCommand::Pause => {
            if let Err(e) = decoder.pause() {
                tracing::error!("Failed to pause decoder: {}", e);
            }
            return CommandResult::Continue(Some(false));
        }
        DecodeCommand::Seek(position) => {
            frame_queue.flush();
            if let Err(e) = decoder.seek(position) {
                tracing::error!("Seek failed: {}", e);
                // Don't clear EOS if seek failed — prevents infinite loop
                // when loop_playback tries to seek on live streams
            } else {
                frame_queue.clear_eos();
            }
        }
        DecodeCommand::SetMuted(muted) => {
            if let Err(e) = decoder.set_muted(muted) {
                tracing::error!("Failed to set muted: {}", e);
            }
        }
        DecodeCommand::SetVolume(volume) => {
            if let Err(e) = decoder.set_volume(volume) {
                tracing::error!("Failed to set volume: {}", e);
            }
        }
        DecodeCommand::SetAudioPreference(preference) => {
            if let Err(e) = decoder.set_audio_preference(preference) {
                tracing::warn!("Audio output preference failed: {}", e);
            }
        }
        DecodeCommand::SelectAudio(index) => {
            if let Err(e) = decoder.select_audio_track(index) {
                tracing::warn!("Audio track selection failed: {}", e);
            }
        }
        DecodeCommand::SelectSubtitle(index) => {
            if let Err(e) = decoder.select_subtitle_track(index) {
                tracing::warn!("Subtitle track selection failed: {}", e);
            }
        }
        DecodeCommand::SelectVariant(index) => {
            frame_queue.flush();
            if let Err(e) = decoder.select_variant(index) {
                tracing::warn!("Variant selection failed: {}", e);
            }
        }
        DecodeCommand::SetSpeed(speed) => match decoder.set_speed(speed) {
            Ok(()) => accepted_speed.store(speed.to_bits(), Ordering::Release),
            Err(e) => tracing::warn!("Speed change failed: {}", e),
        },
    }
    CommandResult::Continue(None)
}

/// The main decode loop running on the decode thread.
#[allow(clippy::too_many_arguments)]
fn decode_loop<D: VideoDecoderBackend>(
    mut decoder: D,
    frame_queue: Arc<FrameQueue>,
    command_rx: crossbeam_channel::Receiver<DecodeCommand>,
    stop_flag: Arc<AtomicBool>,
    shared_duration: Arc<Mutex<Option<Duration>>>,
    shared_dimensions: Arc<Mutex<Option<(u32, u32)>>>,
    shared_frame_rate: Arc<Mutex<Option<f32>>>,
    shared_buffering: Arc<std::sync::atomic::AtomicI32>,
    audio_handle: Option<AudioHandle>,
    accepted_speed: Arc<AtomicU32>,
) {
    let mut playing = false;
    let mut paused_reason: Option<PauseReason> = Some(PauseReason::Command);
    let mut last_metadata_check = std::time::Instant::now();
    let mut last_position_update = std::time::Instant::now();

    // Decode one frame immediately for preview (before waiting for Play command)
    // This allows showing the first frame without starting playback
    // Try multiple times since streaming decoders (HTTP, ExoPlayer) need time to buffer
    let mut preview_attempts = 0;
    let max_preview_attempts = 30; // Try for up to ~3 seconds for slow HTTP streams
    let mut preview_dims: Option<(u32, u32)> = None;

    loop {
        // Check for early termination (user closed video)
        if stop_flag.load(Ordering::Acquire) {
            tracing::debug!("Preview loop interrupted by stop signal");
            return;
        }

        match decoder.decode_next() {
            Ok(Some(frame)) => {
                // Check if this is a real frame (not a 1x1 placeholder)
                let (w, h) = frame.dimensions();
                if w > 1 && h > 1 {
                    tracing::info!("Decoded preview frame at {:?} ({}x{})", frame.pts, w, h);
                    preview_dims = Some((w, h));
                    let _ = frame_queue.try_push(frame);
                    break;
                } else {
                    // Placeholder frame, keep trying
                    preview_attempts += 1;
                    if preview_attempts >= max_preview_attempts || decoder.duration().is_some() {
                        let _ = frame_queue.try_push(frame);
                        break;
                    }
                    thread::sleep(Duration::from_millis(100));
                }
            }
            Ok(None) => {
                // For HTTP streams, None often means "still buffering" not "EOS"
                preview_attempts += 1;
                if preview_attempts >= max_preview_attempts {
                    tracing::debug!(
                        "No preview frame available after {} attempts",
                        preview_attempts
                    );
                    break;
                }
                // Wait a bit before retrying
                thread::sleep(Duration::from_millis(100));
            }
            Err(e) => {
                tracing::warn!("Failed to decode preview frame: {}", e);
                break;
            }
        }
    }

    // Wait for metadata to become available (ExoPlayer needs time to determine duration/dimensions)
    // This is important because pausing too early may prevent ExoPlayer from reporting metadata
    //
    // For live streams (no duration), skip this wait entirely if we already have dimensions
    // from the preview frame. Live stream decoders (MoQ) never report duration, and their
    // cached_metadata only syncs in decode_next() — which isn't called during this loop.
    // Without this bypass, MoQ streams always stall for the full 3-second timeout.
    let is_live = decoder.duration().is_none();
    if is_live && preview_dims.is_some() {
        tracing::info!(
            "Live stream: using preview dimensions {:?}, skipping metadata wait",
            preview_dims
        );
        *shared_dimensions.lock() = preview_dims;
        let fps = decoder.metadata().frame_rate;
        if fps > 0.0 {
            *shared_frame_rate.lock() = Some(fps);
        }
    } else {
        let metadata_wait_start = std::time::Instant::now();
        let metadata_timeout = Duration::from_secs(3);

        loop {
            // Check for early termination (user closed video)
            if stop_flag.load(Ordering::Acquire) {
                tracing::debug!("Metadata loop interrupted by stop signal");
                return;
            }

            let duration_opt = decoder.duration();
            let has_duration = duration_opt.is_some();
            let dims = decoder.dimensions();
            let has_dimensions = dims.0 > 1 && dims.1 > 1; // >1 to exclude placeholder

            if has_duration && has_dimensions {
                *shared_duration.lock() = duration_opt;
                *shared_dimensions.lock() = Some(dims);
                let fps = decoder.metadata().frame_rate;
                if fps > 0.0 {
                    *shared_frame_rate.lock() = Some(fps);
                }
                break;
            }

            if metadata_wait_start.elapsed() > metadata_timeout {
                tracing::warn!("Timeout waiting for video metadata");
                // Store whatever we have
                if let Some(dur) = duration_opt {
                    *shared_duration.lock() = Some(dur);
                }
                if dims.0 > 0 && dims.1 > 0 {
                    *shared_dimensions.lock() = Some(dims);
                }
                let fps = decoder.metadata().frame_rate;
                if fps > 0.0 {
                    *shared_frame_rate.lock() = Some(fps);
                }
                break;
            }

            thread::sleep(Duration::from_millis(100));
        }
    }

    // Pause the decoder after getting preview frame (for decoders like ExoPlayer that auto-play)
    if let Err(e) = decoder.pause() {
        tracing::debug!("Failed to pause after preview: {}", e);
    }

    // Note: We no longer count consecutive Nones for EOS detection.
    // Instead, we rely on decoder.is_eof() which checks actual decoder state.

    loop {
        // Check for stop signal
        if stop_flag.load(Ordering::Acquire) {
            break;
        }

        // Process commands (non-blocking)
        while let Ok(cmd) = command_rx.try_recv() {
            match process_decode_command(cmd, &mut decoder, &frame_queue, &accepted_speed) {
                CommandResult::Stop => return,
                CommandResult::Continue(Some(new_playing)) => {
                    set_playing(
                        &mut playing,
                        &mut paused_reason,
                        new_playing,
                        PauseReason::Command,
                    );
                }
                CommandResult::Continue(None) | CommandResult::Seeking => {}
            }
        }

        // Update buffering percentage immediately (important for UI feedback)
        shared_buffering.store(decoder.buffering_percent(), Ordering::Relaxed);

        // Periodically update shared metadata (every 500ms)
        if last_metadata_check.elapsed() > Duration::from_millis(500) {
            if let Some(dur) = decoder.duration() {
                *shared_duration.lock() = Some(dur);
            }
            let dims = decoder.dimensions();
            if dims.0 > 0 && dims.1 > 0 {
                *shared_dimensions.lock() = Some(dims);
            }
            let fps = decoder.metadata().frame_rate;
            if fps > 0.0 {
                *shared_frame_rate.lock() = Some(fps);
            }
            last_metadata_check = std::time::Instant::now();
        }

        // Update native position from decoder's current_time() for A/V sync (every 16ms ~ 60fps)
        // This is used for native decoders (macOS AVPlayer, Android ExoPlayer) that
        // have integrated playback and can report their actual playback position.
        if let Some(ref audio) = audio_handle {
            if playing && last_position_update.elapsed() > Duration::from_millis(16) {
                if let Some(pos) = decoder.current_time() {
                    audio.set_native_position(pos);
                }
                last_position_update = std::time::Instant::now();
            }
        }

        // When paused, wait for commands
        if !playing {
            let cmd = match command_rx.recv_timeout(Duration::from_millis(100)) {
                Ok(cmd) => cmd,
                Err(_) => continue,
            };
            match process_decode_command(cmd, &mut decoder, &frame_queue, &accepted_speed) {
                CommandResult::Stop => return,
                CommandResult::Continue(Some(new_playing)) => {
                    set_playing(
                        &mut playing,
                        &mut paused_reason,
                        new_playing,
                        PauseReason::Command,
                    );
                }
                CommandResult::Continue(None) | CommandResult::Seeking => {}
            }
            continue;
        }

        // Don't decode if queue is full
        if frame_queue.is_full() {
            tracing::debug!(
                "decode_loop: QUEUE FULL branch, sleeping 5ms (queue len={})",
                frame_queue.len()
            );
            thread::sleep(Duration::from_millis(5));
            continue;
        }

        // Decode the next frame
        let frame = match decoder.decode_next() {
            Ok(Some(frame)) => frame,
            Ok(None) if decoder.is_eof() => {
                frame_queue.set_eos();
                tracing::info!("End of stream confirmed by decoder");
                set_playing(
                    &mut playing,
                    &mut paused_reason,
                    false,
                    PauseReason::EndOfStream,
                );
                continue;
            }
            Ok(None) => {
                tracing::trace!("decode_next returned None (buffering)");
                continue;
            }
            Err(e) => {
                tracing::error!("Decode error: {}", e);
                thread::sleep(Duration::from_millis(10));
                continue;
            }
        };

        tracing::trace!("Decoded frame at {:?}", frame.pts);
        if !frame_queue.push(frame) {
            tracing::debug!("Frame rejected by queue (flushing)");
        }
    }
}

// ============================================================================
// Audio decoding thread
// ============================================================================

#[cfg(all(
    ffmpeg_backend,
    any(
        all(target_os = "linux", feature = "device-audio"),
        target_os = "macos",
        target_os = "windows"
    )
))]
enum Spawn {
    Device,
    Prepared(Option<u32>),
    Pulled(crate::pcm_pull::PcmPull),
}

/// An audio decode thread that decodes audio and sends samples to a channel.
/// The actual audio playback happens on this thread to avoid Send/Sync issues.
#[cfg(all(
    ffmpeg_backend,
    any(
        all(target_os = "linux", feature = "device-audio"),
        target_os = "macos",
        target_os = "windows"
    )
))]
pub struct AudioThread {
    handle: Option<JoinHandle<()>>,
    /// Channel to send commands to the audio thread
    command_tx: crossbeam_channel::Sender<DecodeCommand>,
    /// Flag to signal the thread should stop
    stop_flag: Arc<AtomicBool>,
    /// Audio handle for volume/mute control (shared with UI)
    audio_handle: crate::audio::AudioHandle,
    ready: Arc<AtomicBool>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct VideoTimeline {
    pub start_time: Option<Duration>,
    pub origin: Option<Duration>,
}

#[cfg(all(
    ffmpeg_backend,
    any(
        all(target_os = "linux", feature = "device-audio"),
        target_os = "macos",
        target_os = "windows"
    )
))]
impl AudioThread {
    /// Creates and starts a new audio decode thread.
    ///
    /// # Arguments
    /// * `url` - The video URL or file path
    /// * `video_start_time` - The video stream's start time (for PTS offset calculation)
    pub fn new(
        url: &str,
        video_start_time: Option<Duration>,
        media: Option<crate::media_info::MediaInfoHandle>,
    ) -> Option<Self> {
        Self::with_output(
            url,
            video_start_time,
            media,
            crate::audio_passthrough::AudioOutputCaps::default(),
        )
    }

    pub fn with_output(
        url: &str,
        video_start_time: Option<Duration>,
        media: Option<crate::media_info::MediaInfoHandle>,
        caps: crate::audio_passthrough::AudioOutputCaps,
    ) -> Option<Self> {
        Self::with_passthrough(
            url,
            video_start_time,
            media,
            caps,
            None,
            crate::audio_buffer::AudioBufferPolicy::from_environment(),
        )
    }

    pub fn with_passthrough(
        url: &str,
        video_start_time: Option<Duration>,
        media: Option<crate::media_info::MediaInfoHandle>,
        caps: crate::audio_passthrough::AudioOutputCaps,
        passthrough: Option<crate::audio_passthrough::Bitstreaming>,
        buffer_policy: crate::audio_buffer::AudioBufferPolicy,
    ) -> Option<Self> {
        Self::on_timeline(
            url,
            VideoTimeline {
                start_time: video_start_time,
                origin: None,
            },
            media,
            caps,
            passthrough,
            buffer_policy,
        )
    }

    pub fn on_timeline(
        url: &str,
        video: VideoTimeline,
        media: Option<crate::media_info::MediaInfoHandle>,
        caps: crate::audio_passthrough::AudioOutputCaps,
        passthrough: Option<crate::audio_passthrough::Bitstreaming>,
        buffer_policy: crate::audio_buffer::AudioBufferPolicy,
    ) -> Option<Self> {
        Self::spawn(
            url,
            video,
            media,
            caps,
            passthrough,
            buffer_policy,
            Spawn::Device,
        )
    }

    pub fn pulled(
        url: &str,
        video: VideoTimeline,
        media: Option<crate::media_info::MediaInfoHandle>,
        buffer_policy: crate::audio_buffer::AudioBufferPolicy,
        pull: crate::pcm_pull::PcmPull,
    ) -> Option<Self> {
        Self::spawn(
            url,
            video,
            media,
            crate::audio_passthrough::AudioOutputCaps::default(),
            None,
            buffer_policy,
            Spawn::Pulled(pull),
        )
    }

    pub fn prepare(
        url: &str,
        video: VideoTimeline,
        media: Option<crate::media_info::MediaInfoHandle>,
        caps: crate::audio_passthrough::AudioOutputCaps,
        buffer_policy: crate::audio_buffer::AudioBufferPolicy,
        variant_height: Option<u32>,
    ) -> Option<Self> {
        Self::spawn(
            url,
            video,
            media,
            caps,
            None,
            buffer_policy,
            Spawn::Prepared(variant_height),
        )
    }

    pub fn is_prepared(&self) -> bool {
        self.ready.load(Ordering::Acquire)
    }

    pub fn wait_until_audible(&self, cancel: &AtomicBool) {
        let deadline = std::time::Instant::now() + crate::media_backend::REQUEST_DEADLINE;
        while !(self.is_prepared()
            || self.is_finished()
            || !self.audio_handle.volume_applies()
            || cancel.load(Ordering::Acquire))
        {
            if std::time::Instant::now() >= deadline {
                tracing::warn!(
                    "no sound buffered within {:?}: starting the picture without it",
                    crate::media_backend::REQUEST_DEADLINE
                );
                break;
            }
            thread::sleep(Duration::from_millis(1));
        }
    }

    pub fn is_finished(&self) -> bool {
        self.handle.as_ref().is_none_or(JoinHandle::is_finished)
    }

    pub fn wait_prepared(&self, timeout: Duration) -> Result<(), String> {
        let deadline = std::time::Instant::now() + timeout;
        loop {
            if self.is_prepared() {
                return Ok(());
            }
            if self.is_finished() {
                return Err(self
                    .audio_handle
                    .status()
                    .error
                    .unwrap_or_else(|| "the audio thread ended before it was prepared".into()));
            }
            if std::time::Instant::now() >= deadline {
                return Err(format!("not prepared within {timeout:?}"));
            }
            thread::sleep(Duration::from_millis(1));
        }
    }

    pub fn start(&self) {
        self.audio_handle.start_playback_epoch();
        self.play();
    }

    fn spawn(
        url: &str,
        video: VideoTimeline,
        media: Option<crate::media_info::MediaInfoHandle>,
        caps: crate::audio_passthrough::AudioOutputCaps,
        passthrough: Option<crate::audio_passthrough::Bitstreaming>,
        buffer_policy: crate::audio_buffer::AudioBufferPolicy,
        mode: Spawn,
    ) -> Option<Self> {
        let (command_tx, command_rx) = crossbeam_channel::unbounded();
        let stop_flag = Arc::new(AtomicBool::new(false));
        let audio_handle = crate::audio::AudioHandle::new();
        audio_handle.set_available(true);

        // Set video start time BEFORE thread spawn to avoid race with finalize_stream_pts_offset
        audio_handle.set_video_start_time(video.start_time);
        audio_handle.set_timeline_origin(video.origin);

        let stop = Arc::clone(&stop_flag);
        let handle_clone = audio_handle.clone();
        let url_owned = url.to_string();
        let (variant_height, pull) = match mode {
            Spawn::Device => (None, None),
            Spawn::Prepared(height) => (Some(height), None),
            Spawn::Pulled(pull) => (None, Some(pull)),
        };
        let ready = Arc::new(AtomicBool::new(false));
        let thread_ready = Arc::clone(&ready);

        let handle = thread::spawn(move || {
            let mut url_owned = match variant_height {
                Some(height) => crate::hls_open::with_wanted_height(&url_owned, height),
                None => url_owned,
            };
            let mut from = None;
            loop {
                let (resume, tracks) = match &passthrough {
                    Some(bitstream) => {
                        use crate::audio_passthrough::PassthroughExit;
                        let (exit, tracks) = run_passthrough(
                            &url_owned,
                            &handle_clone,
                            &command_rx,
                            &stop,
                            media.as_ref(),
                            bitstream,
                            from,
                        );
                        match exit {
                            PassthroughExit::Stop => return,
                            PassthroughExit::Pcm(to) => (Some(to), tracks),
                            PassthroughExit::Refused(why) => {
                                tracing::info!("Audio is decoded to PCM: {why}");
                                handle_clone.update_status(|s| s.bitstream_refusal = Some(why));
                                (from, tracks)
                            }
                        }
                    }
                    None => (None, None),
                };
                let mut back = None;
                audio_thread_main(
                    url_owned.clone(),
                    handle_clone.clone(),
                    command_rx.clone(),
                    stop.clone(),
                    media.clone(),
                    PcmOutput {
                        caps: caps.clone(),
                        buffer_policy: buffer_policy.clone(),
                        ready: Arc::clone(&thread_ready),
                        pull: pull.clone(),
                    },
                    PcmSpell {
                        resume,
                        tracks,
                        back: &mut back,
                    },
                );
                if back.is_none() {
                    return;
                }
                from = back;
                url_owned = crate::hls_open::split_join(&url_owned).0.to_string();
            }
        });

        Some(Self {
            handle: Some(handle),
            command_tx,
            stop_flag,
            audio_handle,
            ready,
        })
    }

    /// Returns the audio handle for UI control.
    pub fn handle(&self) -> crate::audio::AudioHandle {
        self.audio_handle.clone()
    }

    /// Starts or resumes audio playback.
    pub fn play(&self) {
        let _ = self.command_tx.send(DecodeCommand::Play);
    }

    /// Pauses audio playback.
    pub fn pause(&self) {
        let _ = self.command_tx.send(DecodeCommand::Pause);
    }

    /// Seeks to a specific position.
    pub fn seek(&self, position: Duration) {
        let _ = self.command_tx.send(DecodeCommand::Seek(position));
    }

    pub fn select_audio(&self, index: u32) {
        let _ = self.command_tx.send(DecodeCommand::SelectAudio(index));
    }

    pub fn set_speed(&self, speed: f32) {
        let _ = self.command_tx.send(DecodeCommand::SetSpeed(speed));
    }

    pub fn stop_and_join(&mut self) {
        self.stop();
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }

    /// Stops the audio thread.
    pub fn stop(&self) {
        self.stop_flag.store(true, Ordering::Release);
        let _ = self.command_tx.send(DecodeCommand::Stop);
    }

    pub fn exited(&self) -> bool {
        self.handle
            .as_ref()
            .is_some_and(|handle| handle.is_finished())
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
impl Drop for AudioThread {
    fn drop(&mut self) {
        self.stop();
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

/// Processes a single audio command. Returns the result to apply.
#[cfg(all(
    ffmpeg_backend,
    any(
        all(target_os = "linux", feature = "device-audio"),
        target_os = "macos",
        target_os = "windows"
    )
))]
struct AudioCommandContext<'a> {
    media: &'a Option<crate::media_info::MediaInfoHandle>,
    player_channels: u16,
}

#[cfg(all(
    ffmpeg_backend,
    any(
        all(target_os = "linux", feature = "device-audio"),
        target_os = "macos",
        target_os = "windows"
    )
))]
trait AudioSource {
    fn seek(&mut self, position: Duration) -> Result<(), String>;
    fn select_track(&mut self, track: u32) -> Result<(), String>;
    fn describe(&self) -> crate::audio_decoder::AudioMetadata;
    fn set_tempo(&mut self, speed: f32);
    fn set_output_channels(&mut self, channels: u16);
}

#[cfg(all(
    ffmpeg_backend,
    any(
        all(target_os = "linux", feature = "device-audio"),
        target_os = "macos",
        target_os = "windows"
    )
))]
impl AudioSource for AudioDecoder {
    fn seek(&mut self, position: Duration) -> Result<(), String> {
        AudioDecoder::seek(self, position).map_err(|e| e.to_string())
    }

    fn select_track(&mut self, track: u32) -> Result<(), String> {
        AudioDecoder::select_track(self, track).map_err(|e| e.to_string())
    }

    fn describe(&self) -> crate::audio_decoder::AudioMetadata {
        self.metadata().clone()
    }

    fn set_tempo(&mut self, speed: f32) {
        AudioDecoder::set_tempo(self, speed)
    }

    fn set_output_channels(&mut self, channels: u16) {
        AudioDecoder::set_output_channels(self, channels)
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
trait AudioTransport {
    fn play(&mut self);
    fn pause(&mut self);
}

#[cfg(all(
    ffmpeg_backend,
    any(
        all(target_os = "linux", feature = "device-audio"),
        target_os = "macos",
        target_os = "windows"
    )
))]
impl AudioTransport for crate::audio::AudioPlayer {
    fn play(&mut self) {
        crate::audio::AudioPlayer::play(self)
    }

    fn pause(&mut self) {
        crate::audio::AudioPlayer::pause(self)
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
impl AudioTransport for Box<dyn AudioTransport> {
    fn play(&mut self) {
        (**self).play()
    }

    fn pause(&mut self) {
        (**self).pause()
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
impl AudioTransport for crate::pcm_pull::PullOutput {
    fn play(&mut self) {
        self.set_playing(true)
    }

    fn pause(&mut self) {
        self.set_playing(false)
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
impl AudioTransport for crate::packet_audio::NullOutput {
    fn play(&mut self) {
        crate::packet_audio::Transport::play(self)
    }

    fn pause(&mut self) {
        crate::packet_audio::Transport::pause(self)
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
const MAX_EMPTY_DECODES_SEEKING: u32 = 100;
#[cfg(all(
    ffmpeg_backend,
    any(
        all(target_os = "linux", feature = "device-audio"),
        target_os = "macos",
        target_os = "windows"
    )
))]
const MAX_EMPTY_DECODES_NORMAL: u32 = 10;

#[cfg(all(
    ffmpeg_backend,
    any(
        all(target_os = "linux", feature = "device-audio"),
        target_os = "macos",
        target_os = "windows"
    )
))]
const RETRY_EXPANSION: usize = 2;

#[cfg(all(
    ffmpeg_backend,
    any(
        all(target_os = "linux", feature = "device-audio"),
        target_os = "macos",
        target_os = "windows"
    )
))]
fn sample_period(sample_rate: u32, channels: u16) -> Duration {
    let rate = u64::from(sample_rate.max(1)) * u64::from(channels.max(1));
    Duration::from_nanos(1_000_000_000 / rate)
}

#[cfg(all(
    ffmpeg_backend,
    any(
        all(target_os = "linux", feature = "device-audio"),
        target_os = "macos",
        target_os = "windows"
    )
))]
fn retry_delay(attempts: usize, period: Duration) -> Duration {
    period
        .saturating_mul(attempts.min(RETRY_EXPANSION) as u32)
        .max(period)
}

#[cfg(all(
    ffmpeg_backend,
    any(
        all(target_os = "linux", feature = "device-audio"),
        target_os = "macos",
        target_os = "windows"
    )
))]
struct AudioWorkerState {
    resume_at: Option<Duration>,
    playing: bool,
    transport_playing: bool,
    seeking: bool,
    empty_decode_count: u32,
}

#[cfg(all(
    ffmpeg_backend,
    any(
        all(target_os = "linux", feature = "device-audio"),
        target_os = "macos",
        target_os = "windows"
    )
))]
impl AudioWorkerState {
    fn gave_up_before_first_sample(&self, feed: &crate::ring_feed::RingFeed) -> bool {
        !self.playing && !self.seeking && feed.awaiting_first()
    }

    fn new() -> Self {
        Self {
            resume_at: None,
            playing: false,
            transport_playing: false,
            seeking: false,
            empty_decode_count: 0,
        }
    }

    fn on_empty_decode(&mut self, terminal: bool) {
        self.empty_decode_count += 1;
        let max_empty = if self.seeking {
            MAX_EMPTY_DECODES_SEEKING
        } else {
            MAX_EMPTY_DECODES_NORMAL
        };
        if terminal || (!self.seeking && self.empty_decode_count >= max_empty) {
            self.playing = false;
            self.seeking = false;
        } else if self.empty_decode_count == max_empty {
            tracing::warn!(
                "Audio: still no frames after {} empty decodes during seek",
                self.empty_decode_count
            );
        }
    }

    fn apply(&mut self, result: CommandResult) -> bool {
        match result {
            CommandResult::Stop => return true,
            CommandResult::Continue(Some(playing)) => {
                self.playing = playing;
                self.transport_playing = playing;
            }
            CommandResult::Continue(None) => {}
            CommandResult::Seeking => {
                self.playing = self.transport_playing;
                self.seeking = true;
                self.empty_decode_count = 0;
            }
        }
        false
    }

    fn position(&mut self, handle: &crate::audio::AudioHandle, awaiting_first: bool) -> Duration {
        let clock_valid = !awaiting_first
            && handle.playback_epoch().is_some()
            && handle.audio_base_pts().is_some();
        if clock_valid {
            self.resume_at = None;
            handle.position_for_sync()
        } else {
            self.resume_at.unwrap_or(Duration::ZERO)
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
fn process_audio_command<P: AudioTransport, D: AudioSource>(
    cmd: DecodeCommand,
    player: &mut P,
    decoder: &mut D,
    feed: &mut crate::ring_feed::RingFeed,
    state: &mut AudioWorkerState,
    handle: &crate::audio::AudioHandle,
    context: &AudioCommandContext<'_>,
) -> CommandResult {
    let media = context.media;
    match cmd {
        DecodeCommand::Stop => CommandResult::Stop,
        DecodeCommand::Play => {
            player.play();
            CommandResult::Continue(Some(true))
        }
        DecodeCommand::Pause => {
            player.pause();
            CommandResult::Continue(Some(false))
        }
        DecodeCommand::Seek(position) => {
            handle.clear_stream_end();
            handle.update_status(|s| s.ended = false);
            feed.flush();
            feed.expect_start(Some(position));
            state.resume_at = Some(position);
            if let Err(e) = decoder.seek(position) {
                tracing::error!("Audio seek failed: {}", e);
            }
            CommandResult::Seeking
        }
        // SetMuted and SetVolume are handled by the video decoder thread
        DecodeCommand::SetMuted(_)
        | DecodeCommand::SetVolume(_)
        | DecodeCommand::SetAudioPreference(_)
        | DecodeCommand::SelectSubtitle(_)
        | DecodeCommand::SelectVariant(_) => CommandResult::Continue(None),
        DecodeCommand::SelectAudio(track) => {
            handle.clear_stream_end();
            let resume = state.position(handle, feed.awaiting_first());
            let selected = decoder.select_track(track);
            if let Err(e) = &selected {
                tracing::warn!("Audio track selection failed: {e}");
            }
            if !publish_accepted_audio_track(selected.is_ok(), media, track) {
                return CommandResult::Continue(None);
            }
            publish_audio_source(handle, decoder.describe());
            decoder.set_output_channels(context.player_channels);
            feed.flush();
            feed.expect_start(Some(resume));
            state.resume_at = Some(resume);
            if let Err(e) = decoder.seek(resume) {
                tracing::debug!("Audio reseek after track change: {e}");
            }
            CommandResult::Seeking
        }
        DecodeCommand::SetSpeed(speed) => {
            feed.set_speed(speed);
            decoder.set_tempo(speed);
            CommandResult::Continue(None)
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
fn publish_audio_source(
    handle: &crate::audio::AudioHandle,
    source: crate::audio_decoder::AudioMetadata,
) {
    handle.update_status(|s| {
        s.codec = Some(source.codec);
        s.source_rate = source.sample_rate;
        s.source_channels = u32::from(source.channels);
        s.bitrate = source.bit_rate;
    });
}

#[cfg(all(
    ffmpeg_backend,
    any(
        all(target_os = "linux", feature = "device-audio"),
        target_os = "macos",
        target_os = "windows"
    )
))]
fn publish_accepted_audio_track(
    accepted: bool,
    media: &Option<crate::media_info::MediaInfoHandle>,
    track: u32,
) -> bool {
    if accepted {
        if let Some(media) = media {
            media.update(|m| m.selected_audio = Some(track));
        }
    }
    accepted
}

/// The main audio thread function - creates player and runs decode loop.
#[cfg(all(
    ffmpeg_backend,
    any(
        all(target_os = "linux", feature = "device-audio"),
        target_os = "macos",
        target_os = "windows"
    )
))]
fn run_passthrough(
    url: &str,
    handle: &crate::audio::AudioHandle,
    commands: &crossbeam_channel::Receiver<DecodeCommand>,
    stop: &Arc<AtomicBool>,
    media: Option<&crate::media_info::MediaInfoHandle>,
    bitstream: &crate::audio_passthrough::Bitstreaming,
    from: Option<crate::audio_passthrough::Handover>,
) -> (
    crate::audio_passthrough::PassthroughExit,
    Option<crate::audio_passthrough::BitstreamTracks>,
) {
    let Some(providers) = crate::media_backend::default_providers() else {
        return (
            crate::audio_passthrough::PassthroughExit::Refused(
                "this build has no media backend".into(),
            ),
            None,
        );
    };
    let pcm_channels = if crate::audio_output::null_output() {
        crate::packet_audio::OUTPUT_CHANNELS
    } else {
        crate::audio::AudioPlayer::device_max_channels().unwrap_or(2)
    };
    crate::audio_passthrough::PassthroughThread {
        url,
        providers: &providers,
        bitstream,
        pcm_channels: u32::from(pcm_channels),
        handle,
        commands,
        stop,
        media,
    }
    .run(from)
}

#[cfg(all(
    ffmpeg_backend,
    any(
        all(target_os = "linux", feature = "device-audio"),
        target_os = "macos",
        target_os = "windows"
    )
))]
struct PcmSpell<'a> {
    resume: Option<crate::audio_passthrough::Handover>,
    tracks: Option<crate::audio_passthrough::BitstreamTracks>,
    back: &'a mut Option<crate::audio_passthrough::Handover>,
}

#[cfg(all(
    ffmpeg_backend,
    any(
        all(target_os = "linux", feature = "device-audio"),
        target_os = "macos",
        target_os = "windows"
    )
))]
struct PcmOutput {
    caps: crate::audio_passthrough::AudioOutputCaps,
    buffer_policy: crate::audio_buffer::AudioBufferPolicy,
    ready: Arc<AtomicBool>,
    pull: Option<crate::pcm_pull::PcmPull>,
}

#[cfg(all(
    ffmpeg_backend,
    any(
        all(target_os = "linux", feature = "device-audio"),
        target_os = "macos",
        target_os = "windows"
    )
))]
fn decode_prefill(
    decoder: &mut AudioDecoder,
    feed: &mut crate::ring_feed::RingFeed,
    handle: &crate::audio::AudioHandle,
    stop_flag: &AtomicBool,
    prefill: usize,
) {
    let mut empty = 0;
    while !stop_flag.load(Ordering::Acquire) && feed.fill_level() + feed.pending_samples() < prefill
    {
        match decoder.decode_next() {
            Ok(Some(samples)) => {
                feed.write(&samples);
                handle.feed_meter(&samples.data, samples.channels);
            }
            Ok(None) => {
                empty += 1;
                if decoder.is_eof() || empty >= MAX_EMPTY_DECODES_NORMAL {
                    break;
                }
            }
            Err(e) => {
                tracing::warn!("Audio prefill decode error: {e}");
                break;
            }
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
fn audio_thread_main(
    url: String,
    handle: crate::audio::AudioHandle,
    command_rx: crossbeam_channel::Receiver<DecodeCommand>,
    stop_flag: Arc<AtomicBool>,
    media: Option<crate::media_info::MediaInfoHandle>,
    output: PcmOutput,
    spell: PcmSpell,
) {
    let resume = spell.resume;
    let PcmOutput {
        caps,
        buffer_policy,
        ready,
        pull,
    } = output;
    use crate::audio::AudioPlayer;
    use crate::audio_ring_buffer::RingBufferConfig;

    let opening = std::time::Instant::now();
    // Query device sample rate first so ring buffer capacity matches actual output rate
    let null_output = crate::audio_output::null_output();
    let device_sample_rate = if let Some(pull) = &pull {
        pull.rate()
    } else if null_output {
        crate::packet_audio::OUTPUT_RATE
    } else {
        match AudioPlayer::query_device_sample_rate() {
            Ok(rate) => rate,
            Err(e) => {
                tracing::error!("Failed to query audio device: {}", e);
                handle.update_status(|s| s.error = Some(e.clone()));
                handle.set_available(false);
                return;
            }
        }
    };

    let mut decoder = match AudioDecoder::new_on_video_timeline_cancellable(
        &url,
        device_sample_rate,
        Arc::clone(&stop_flag),
    ) {
        Ok(mut d) => {
            if let Some(origin) = handle.timeline_origin() {
                d.adopt_origin(origin);
            }
            if let Some(media) = &media {
                media.add_hls(d.hls());
            }
            d
        }
        Err(e) => {
            tracing::error!("Failed to create audio decoder: {}", e);
            handle.update_status(|s| s.error = Some(e.to_string()));
            handle.set_available(false);
            return;
        }
    };

    let device_channels = if pull.is_some() {
        crate::pcm_pull::CHANNELS
    } else if null_output {
        crate::packet_audio::OUTPUT_CHANNELS
    } else {
        AudioPlayer::device_max_channels().unwrap_or(2)
    };
    let channels =
        crate::audio_passthrough::pcm_output_channels(&decoder.source(), &caps, device_channels);
    AudioDecoder::set_output_channels(&mut decoder, channels);

    publish_audio_source(&handle, decoder.describe());
    let ring_config = RingBufferConfig::for_vod(device_sample_rate, channels);
    let prefill = ring_config
        .prefill_samples
        .min(ring_config.capacity_samples / 2);
    let channels = if pull.is_some() || null_output {
        2
    } else {
        channels
    };
    let (mut player, producer, player_channels): (Box<dyn AudioTransport>, _, u16) =
        if let Some(pull) = &pull {
            let (producer, consumer) = crate::audio_ring_buffer::audio_ring_buffer(ring_config);
            handle.set_available(true);
            handle.set_output_name(Some("pull".to_string()));
            let output = pull.connect(consumer, handle.clone());
            (Box::new(output), producer, crate::pcm_pull::CHANNELS)
        } else if null_output {
            let (producer, consumer) = crate::audio_ring_buffer::audio_ring_buffer(ring_config);
            handle.set_available(true);
            handle.set_output_name(Some("null".to_string()));
            let period = match buffer_policy.forced {
                Some(crate::audio_buffer::BufferChoice::Fixed(frames)) => {
                    Duration::from_secs_f64(f64::from(frames) / f64::from(device_sample_rate))
                }
                _ => crate::packet_audio::NULL_OUTPUT_PERIOD,
            };
            let output =
                crate::packet_audio::NullOutput::spawn(consumer, handle.clone(), 1.0, period);
            (Box::new(output), producer, 2)
        } else {
            match AudioPlayer::new_ring_buffer_with_channels(
                ring_config,
                Some(handle.clone()),
                None,
                channels,
                &buffer_policy,
            ) {
                Ok((player, producer)) => {
                    let player_channels = player.channels();
                    (Box::new(player), producer, player_channels)
                }
                Err(e) => {
                    tracing::error!("Failed to create audio player: {}", e);
                    handle.update_status(|s| s.error = Some(e.clone()));
                    handle.set_available(false);
                    return;
                }
            }
        };
    if player_channels != channels {
        AudioDecoder::set_output_channels(&mut decoder, player_channels);
    }
    tracing::info!(
        "start stage audio decoder and device open: {} ms",
        opening.elapsed().as_millis()
    );

    // Finalize stream PTS offset now that we have audio metadata
    // (video start time was set by video_player before audio thread started)
    handle.finalize_stream_pts_offset(decoder.metadata().start_time);

    let mut feed = crate::ring_feed::RingFeed::new(producer, handle.clone(), device_sample_rate);
    feed.expect_start(Some(Duration::ZERO));
    let mut state = AudioWorkerState::new();
    let mut attempts = 0usize;
    if let Some(resume) = resume {
        let context = AudioCommandContext {
            media: &media,
            player_channels,
        };
        let mut replay = Vec::new();
        if let Some(track) = resume.track {
            replay.push(DecodeCommand::SelectAudio(track));
        }
        replay.push(DecodeCommand::Seek(resume.position));
        if (resume.speed - 1.0).abs() > f32::EPSILON {
            replay.push(DecodeCommand::SetSpeed(resume.speed));
        }
        if resume.playing {
            replay.push(DecodeCommand::Play);
        }
        for cmd in replay {
            let result = process_audio_command(
                cmd,
                &mut player,
                &mut decoder,
                &mut feed,
                &mut state,
                &handle,
                &context,
            );
            state.apply(result);
        }
    }

    if resume.is_none() {
        let filling = std::time::Instant::now();
        decode_prefill(&mut decoder, &mut feed, &handle, &stop_flag, prefill);
        tracing::info!(
            "start stage audio first buffer: {} ms",
            filling.elapsed().as_millis()
        );
    }
    ready.store(true, Ordering::Release);

    let mut track = resume
        .and_then(|r| r.track)
        .or(spell.tracks.as_ref().map(|t| t.opening))
        .unwrap_or(0);
    let mut speed = resume.map_or(1.0, |r| r.speed);
    let mut back_to_bitstream = |cmd: &DecodeCommand, playing: bool| {
        match cmd {
            DecodeCommand::SelectAudio(t) => track = *t,
            DecodeCommand::SetSpeed(s) => speed = *s,
            _ => return false,
        }
        let passes = (speed - 1.0).abs() <= f32::EPSILON
            && spell
                .tracks
                .as_ref()
                .is_some_and(|t| t.refusal(track as usize).is_none());
        if passes {
            *spell.back = Some(crate::audio_passthrough::Handover {
                track: Some(track),
                position: handle.position_for_sync(),
                speed,
                playing,
            });
        }
        passes
    };

    loop {
        if stop_flag.load(Ordering::Acquire) {
            break;
        }

        // Process commands (non-blocking)
        while let Ok(cmd) = command_rx.try_recv() {
            if back_to_bitstream(&cmd, state.playing) {
                return;
            }
            let result = process_audio_command(
                cmd,
                &mut player,
                &mut decoder,
                &mut feed,
                &mut state,
                &handle,
                &AudioCommandContext {
                    media: &media,
                    player_channels,
                },
            );
            if state.apply(result) {
                return;
            }
        }

        feed.service();

        // When paused, wait for commands
        if !state.playing {
            let cmd = match command_rx.recv_timeout(Duration::from_millis(100)) {
                Ok(cmd) => cmd,
                Err(_) => continue,
            };
            if back_to_bitstream(&cmd, state.playing) {
                return;
            }
            let result = process_audio_command(
                cmd,
                &mut player,
                &mut decoder,
                &mut feed,
                &mut state,
                &handle,
                &AudioCommandContext {
                    media: &media,
                    player_channels,
                },
            );
            if state.apply(result) {
                return;
            }
            continue;
        }

        // Decode the next audio samples
        if feed.pending_samples() > feed.capacity() {
            thread::sleep(Duration::from_millis(5));
            continue;
        }
        let samples = match decoder.decode_next() {
            Ok(Some(samples)) => {
                if state.seeking {
                    tracing::debug!("Audio: got frame after seek, exiting seeking state");
                    state.seeking = false;
                }
                state.empty_decode_count = 0;
                attempts = 0;
                samples
            }
            Ok(None) => {
                let eof = decoder.is_eof();
                if eof && feed.pending_samples() > 0 {
                    thread::sleep(Duration::from_millis(5));
                    continue;
                }
                if eof {
                    tracing::info!(
                        reason = "decoder end of stream",
                        decoded_to = ?handle.delivered_position(),
                        duration = ?decoder.metadata().duration,
                        "audio decode ended"
                    );
                    feed.finish();
                    handle.update_status(|s| {
                        s.ended = true;
                        if s.stream_end.is_none() {
                            s.stream_end = Some(crate::audio::AudioStreamEnd::Ended);
                        }
                    });
                }
                state.on_empty_decode(eof);
                if state.gave_up_before_first_sample(&feed) {
                    handle.report_start_failure("the audio stream produced no samples");
                }
                thread::sleep(Duration::from_millis(10));
                continue;
            }
            Err(e) => {
                if feed.awaiting_first() {
                    handle.report_start_failure(format!(
                        "audio decode failed before the first sample: {e}"
                    ));
                    return;
                }
                if e.is_stream_read() {
                    tracing::error!("Audio stream read failed, playback stopped: {}", e);
                    handle.report_stream_end(crate::audio::AudioStreamEnd::Errored(e.to_string()));
                    return;
                }
                attempts += 1;
                let period = sample_period(decoder.metadata().sample_rate, player_channels);
                let delay = retry_delay(attempts, period);
                tracing::warn!("Audio decode error, retry {} in {delay:?}: {e}", attempts);
                thread::sleep(delay);
                continue;
            }
        };

        // Write decoded samples to ring buffer
        feed.write(&samples);
        handle.set_sink_silent(feed.sink_consumed_nothing().is_some());
        handle.feed_meter(&samples.data, samples.channels);

        // Adaptive backpressure: the ring buffer is non-blocking (overwrites on overflow),
        // so we must throttle the decode thread. When the buffer is comfortably full,
        // sleep for roughly one audio frame duration. When low, decode at max speed.
        let fill = feed.fill_level() + feed.pending_samples();
        let cap = feed.capacity();
        if fill > cap / 2 {
            thread::sleep(Duration::from_millis(20));
        } else if fill > cap / 4 {
            thread::sleep(Duration::from_millis(5));
        }
    }
}

#[cfg(test)]
mod tests {
    #[cfg(all(
        ffmpeg_backend,
        any(
            all(target_os = "linux", feature = "device-audio"),
            target_os = "macos",
            target_os = "windows"
        )
    ))]
    mod audio_worker {
        use super::super::*;
        use crate::audio::AudioHandle;
        use crate::audio_pump::OutputPump;
        use crate::audio_ring_buffer::{audio_ring_buffer, RingBufferConfig};
        use crate::ring_feed::RingFeed;
        use std::cell::RefCell;
        use std::rc::Rc;

        const RATE: u32 = 48_000;
        const PER_SECOND: usize = RATE as usize * 2;

        struct FakeTransport;

        impl AudioTransport for FakeTransport {
            fn play(&mut self) {}
            fn pause(&mut self) {}
        }

        struct FakeSource {
            seeks: Vec<Duration>,
            tempos: Vec<f32>,
            channels: Vec<u16>,
            reject_tracks: bool,
            while_selecting: Option<Box<dyn FnMut()>>,
        }

        impl FakeSource {
            fn new() -> Self {
                Self {
                    seeks: Vec::new(),
                    tempos: Vec::new(),
                    channels: Vec::new(),
                    reject_tracks: false,
                    while_selecting: None,
                }
            }
        }

        impl AudioSource for FakeSource {
            fn seek(&mut self, position: Duration) -> Result<(), String> {
                self.seeks.push(position);
                Ok(())
            }

            fn describe(&self) -> crate::audio_decoder::AudioMetadata {
                crate::audio_decoder::AudioMetadata {
                    sample_rate: 48_000,
                    channels: 6,
                    codec: "ac3".into(),
                    duration: None,
                    start_time: None,
                    bit_rate: None,
                }
            }

            fn select_track(&mut self, _track: u32) -> Result<(), String> {
                if let Some(hook) = self.while_selecting.as_mut() {
                    hook();
                }
                if self.reject_tracks {
                    Err("no such track".into())
                } else {
                    Ok(())
                }
            }

            fn set_tempo(&mut self, speed: f32) {
                self.tempos.push(speed);
            }

            fn set_output_channels(&mut self, channels: u16) {
                self.channels.push(channels);
            }
        }

        struct Rig {
            handle: AudioHandle,
            feed: RingFeed,
            pump: Rc<RefCell<OutputPump>>,
            state: AudioWorkerState,
            source: FakeSource,
            media: Option<crate::media_info::MediaInfoHandle>,
        }

        impl Rig {
            fn new() -> Self {
                let handle = AudioHandle::new();
                handle.set_audio_format(RATE, 2);
                let (producer, consumer) = audio_ring_buffer(RingBufferConfig {
                    capacity_samples: 1 << 20,
                    prefill_samples: 2,
                });
                let pump = Rc::new(RefCell::new(OutputPump::new(consumer, handle.clone(), 2)));
                Self {
                    feed: RingFeed::new(producer, handle.clone(), RATE),
                    handle,
                    pump,
                    state: AudioWorkerState::new(),
                    source: FakeSource::new(),
                    media: Some(crate::media_info::MediaInfoHandle::new()),
                }
            }

            fn start_at(&mut self, base: Duration) {
                self.handle.set_audio_base_pts(base);
                self.handle.start_playback_epoch();
                self.feed.mark_seeded();
            }

            fn write_seconds(&self, seconds: f32) {
                let samples = (seconds * PER_SECOND as f32) as usize;
                self.feed.producer().write(&vec![0.5f32; samples]);
            }

            fn play_seconds(&self, seconds: f32) {
                let samples = (seconds * PER_SECOND as f32) as usize;
                self.pump
                    .borrow_mut()
                    .fill_with(&mut vec![0.0f32; samples], true, |s| s);
            }

            fn send(&mut self, cmd: DecodeCommand) -> CommandResult {
                process_audio_command(
                    cmd,
                    &mut FakeTransport,
                    &mut self.source,
                    &mut self.feed,
                    &mut self.state,
                    &self.handle,
                    &AudioCommandContext {
                        media: &self.media,
                        player_channels: 6,
                    },
                )
            }
        }

        struct ToSync {
            video_packets: u64,
            device_time: Duration,
            worst_offset: Duration,
        }

        fn play_to_sync(from: Duration) -> ToSync {
            const TICK: Duration = Duration::from_millis(10);
            const BLOCK: usize = 1536;
            let (mut video, video_packets) = crate::media_decoder::one_second_gop_decoder();
            let mut rig = Rig::new();
            rig.handle.set_available(true);
            let queue = FrameQueue::new(64);
            let mut scheduler = crate::frame_scheduler::FrameScheduler::new();
            scheduler.set_audio_handle(rig.handle.clone());
            let mut wall = Duration::from_secs(500);
            scheduler.start_at(wall);
            if !from.is_zero() {
                video.seek(from).expect("seek");
                scheduler.seek_at(wall, from);
                rig.send(DecodeCommand::Seek(from));
            }
            let asked = rig.source.seeks.last().copied().unwrap_or_default();
            let mut audio_pts = Duration::from_secs(asked.as_secs());

            let mut device_time = Duration::ZERO;
            let mut worst_offset = Duration::ZERO;
            let mut shown = None;
            while shown.is_none_or(|at| at < from + Duration::from_millis(500)) {
                assert!(
                    device_time < Duration::from_secs(30),
                    "never reached the resume point, showing {shown:?}"
                );
                while queue.len() < 8 {
                    queue.push(video.decode_next().expect("decode").expect("frame"));
                }
                while rig.feed.pending_samples() < PER_SECOND / 5 {
                    let samples = crate::audio::AudioSamples {
                        data: vec![0.5; BLOCK * 2],
                        sample_rate: RATE,
                        channels: 2,
                        pts: audio_pts,
                    };
                    audio_pts += Duration::from_secs_f64(BLOCK as f64 / f64::from(RATE));
                    rig.feed.write(&samples);
                }
                rig.feed.service();
                if let Some(frame) = scheduler.get_next_frame_at(&queue, wall) {
                    let new = shown != Some(frame.pts);
                    shown = Some(frame.pts);
                    if new && frame.pts >= from {
                        let audio = rig.handle.position_for_sync();
                        worst_offset = worst_offset.max(audio.abs_diff(frame.pts));
                    }
                }
                wall += TICK;
                device_time += TICK;
                rig.play_seconds(TICK.as_secs_f32());
            }
            ToSync {
                video_packets: video_packets(),
                device_time,
                worst_offset,
            }
        }

        #[test]
        fn a_resume_mid_gop_is_in_sync_at_the_resume_point_on_the_sink_path() {
            const FRAME: Duration = Duration::from_millis(40);
            const GOP_FRAMES: u64 = 25;
            let start = play_to_sync(Duration::ZERO);
            let resume = play_to_sync(Duration::from_millis(10_520));
            assert!(
                resume.video_packets <= start.video_packets + GOP_FRAMES,
                "resume decoded {} packets, the start {}",
                resume.video_packets,
                start.video_packets
            );
            assert!(
                resume.device_time <= start.device_time + FRAME * 2,
                "resume took {:?} of device time, the start {:?}",
                resume.device_time,
                start.device_time
            );
            assert!(
                resume.worst_offset <= FRAME,
                "audio is {:?} from the picture",
                resume.worst_offset
            );
        }

        #[test]
        fn an_accepted_track_switch_keeps_the_player_channel_count() {
            let mut rig = Rig::new();
            rig.source.reject_tracks = true;
            rig.send(DecodeCommand::SelectAudio(1));
            assert!(rig.source.channels.is_empty());
            rig.source.reject_tracks = false;
            rig.send(DecodeCommand::SelectAudio(1));
            assert_eq!(rig.source.channels, vec![6]);
        }

        #[test]
        fn the_output_pump_copies_six_channel_frames_unchanged() {
            let handle = AudioHandle::new();
            handle.set_audio_format(RATE, 6);
            let (producer, consumer) = audio_ring_buffer(RingBufferConfig {
                capacity_samples: 1 << 12,
                prefill_samples: 6,
            });
            let mut pump = OutputPump::new(consumer, handle.clone(), 6);
            handle.start_playback_epoch();
            let frames: Vec<f32> = (0..24).map(|i| i as f32 / 100.0).collect();
            producer.write(&frames);
            let mut out = vec![0.0f32; 24];
            pump.fill_with(&mut out, true, |s| s);
            assert_eq!(out, frames);
            assert_eq!(handle.samples_played(), 24);
        }

        #[test]
        fn a_six_channel_callback_applies_a_speed_change_at_its_sample() {
            let handle = AudioHandle::new();
            handle.set_audio_format(RATE, 6);
            handle.set_audio_base_pts(Duration::ZERO);
            let (producer, consumer) = audio_ring_buffer(RingBufferConfig {
                capacity_samples: 1 << 16,
                prefill_samples: 6,
            });
            let mut pump = OutputPump::new(consumer, handle.clone(), 6);
            handle.start_playback_epoch();
            producer.write(&vec![0.1f32; 480 * 6]);
            assert!(producer.queue_rate(2.0));
            producer.write(&vec![0.1f32; 480 * 6]);
            pump.fill_with(&mut vec![0.0f32; 960 * 6], true, |s| s);
            assert_eq!(handle.position(), Duration::from_millis(30));
        }

        #[test]
        fn a_six_channel_overflow_before_the_first_epoch_resumes_on_a_frame_boundary() {
            let handle = AudioHandle::new();
            handle.set_audio_format(RATE, 6);
            let (producer, consumer) = audio_ring_buffer(RingBufferConfig {
                capacity_samples: 1 << 12,
                prefill_samples: 6,
            });
            let mut pump = OutputPump::new(consumer, handle.clone(), 6);
            handle.start_playback_epoch();
            let channel_tagged =
                |frames: usize| -> Vec<f32> { (0..frames * 6).map(|i| (i % 6) as f32).collect() };
            producer.write(&channel_tagged(4));
            pump.fill_with(&mut [0.0f32; 6], true, |s| s);
            producer.write(&channel_tagged(3000));
            let mut out = vec![0.0f32; 12];
            pump.fill_with(&mut out, true, |s| s);
            assert_eq!(out, channel_tagged(2));
        }

        #[test]
        fn a_track_switch_reseeks_at_the_position_before_the_flush_can_reset_it() {
            let mut rig = Rig::new();
            rig.start_at(Duration::ZERO);
            rig.write_seconds(3.0);
            rig.play_seconds(3.0);
            assert_eq!(rig.handle.position_for_sync(), Duration::from_secs(3));
            let pump = Rc::clone(&rig.pump);
            rig.source.while_selecting = Some(Box::new(move || {
                pump.borrow_mut().fill_with(&mut [0.0f32; 64], true, |s| s);
            }));
            rig.send(DecodeCommand::SelectAudio(1));
            rig.play_seconds(0.001);
            assert_eq!(rig.source.seeks, vec![Duration::from_secs(3)]);
        }

        #[test]
        fn a_track_switch_while_paused_after_a_seek_keeps_the_seek_target() {
            let mut rig = Rig::new();
            rig.send(DecodeCommand::Seek(Duration::from_secs(60)));
            rig.send(DecodeCommand::SelectAudio(1));
            assert_eq!(
                rig.source.seeks,
                vec![Duration::from_secs(60), Duration::from_secs(60)]
            );
            let status = rig.handle.status();
            assert_eq!(status.codec.as_deref(), Some("ac3"));
            assert_eq!(status.source_channels, 6);
        }

        #[test]
        fn a_rejected_track_keeps_the_queued_audio_and_the_clock() {
            let mut rig = Rig::new();
            rig.start_at(Duration::from_secs(10));
            rig.write_seconds(2.0);
            rig.play_seconds(0.5);
            rig.source.reject_tracks = true;
            let queued = rig.feed.fill_level();
            let result = rig.send(DecodeCommand::SelectAudio(9));
            assert!(matches!(result, CommandResult::Continue(None)));
            assert_eq!(rig.feed.fill_level(), queued);
            assert!(rig.source.seeks.is_empty());
            assert!(!rig.feed.awaiting_first());
            rig.play_seconds(0.5);
            assert_eq!(rig.handle.position(), Duration::from_secs(11));
            assert_eq!(
                rig.media.as_ref().map(|m| m.snapshot().selected_audio),
                Some(None)
            );
        }

        #[test]
        fn a_speed_change_moves_the_clock_at_the_pcm_boundary() {
            let mut rig = Rig::new();
            rig.start_at(Duration::ZERO);
            rig.write_seconds(0.25);
            rig.send(DecodeCommand::SetSpeed(2.0));
            assert_eq!(rig.source.tempos, vec![2.0]);
            rig.write_seconds(0.25);
            rig.play_seconds(0.25);
            assert_eq!(rig.handle.speed(), 1.0);
            assert_eq!(rig.handle.position(), Duration::from_millis(250));
            rig.play_seconds(0.25);
            assert_eq!(rig.handle.speed(), 2.0);
            assert_eq!(rig.handle.position(), Duration::from_millis(750));
        }

        #[test]
        fn a_speed_change_during_a_flush_is_neither_lost_nor_stale() {
            let mut rig = Rig::new();
            rig.start_at(Duration::ZERO);
            rig.write_seconds(1.0);
            rig.play_seconds(0.5);
            rig.send(DecodeCommand::Seek(Duration::from_secs(20)));
            rig.send(DecodeCommand::SetSpeed(2.0));
            rig.write_seconds(0.25);
            rig.handle.set_audio_base_pts(Duration::from_secs(20));
            rig.play_seconds(0.26);
            assert_eq!(rig.handle.speed(), 2.0);
            assert_eq!(rig.handle.position(), Duration::from_millis(20_500));
        }

        #[test]
        fn an_audio_worker_that_gave_up_before_any_sample_says_so() {
            let rig = Rig::new();
            let mut state = AudioWorkerState::new();
            state.playing = true;
            for _ in 0..MAX_EMPTY_DECODES_NORMAL {
                state.on_empty_decode(false);
            }
            let mut feed = rig.feed;
            feed.flush();
            assert!(state.gave_up_before_first_sample(&feed));
            feed.write(&crate::audio::AudioSamples {
                data: vec![0.0; 4],
                sample_rate: RATE,
                channels: 2,
                pts: Duration::ZERO,
            });
            assert!(!state.gave_up_before_first_sample(&feed));
        }

        #[test]
        fn a_terminal_eof_after_a_seek_stops_the_worker_until_the_next_command() {
            let mut state = AudioWorkerState::new();
            state.playing = true;
            state.seeking = true;
            state.on_empty_decode(true);
            assert!(!state.playing);
            assert!(!state.seeking);
        }

        #[test]
        fn the_retry_backoff_grows_with_the_attempts_and_stays_bounded() {
            let period = sample_period(48_000, 2);
            assert_eq!(period, Duration::from_nanos(1_000_000_000 / 96_000));
            assert_eq!(retry_delay(1, period), period);
            assert_eq!(retry_delay(2, period), period * 2);
            assert_eq!(retry_delay(3, period), period * 2);
            assert_eq!(retry_delay(usize::MAX, period), period * 2);
        }

        #[test]
        fn temporary_emptiness_during_a_seek_keeps_the_worker_polling() {
            let mut state = AudioWorkerState::new();
            state.playing = true;
            state.seeking = true;
            for _ in 0..(MAX_EMPTY_DECODES_SEEKING * 2) {
                state.on_empty_decode(false);
            }
            assert!(state.playing);
            assert!(state.seeking);
            let mut plain = AudioWorkerState::new();
            plain.playing = true;
            for _ in 0..MAX_EMPTY_DECODES_NORMAL {
                plain.on_empty_decode(false);
            }
            assert!(!plain.playing);
        }

        #[test]
        fn a_track_switch_after_the_audio_ended_resumes_decoding_unless_paused() {
            let mut rig = Rig::new();
            let result = rig.send(DecodeCommand::Play);
            rig.state.apply(result);
            rig.state.playing = false;
            let result = rig.send(DecodeCommand::SelectAudio(1));
            assert!(!rig.state.apply(result));
            assert!(rig.state.playing);
            let result = rig.send(DecodeCommand::Pause);
            rig.state.apply(result);
            let result = rig.send(DecodeCommand::SelectAudio(1));
            rig.state.apply(result);
            assert!(!rig.state.playing);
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
    #[test]
    fn an_audio_track_is_published_only_after_the_audio_worker_accepts_it() {
        let media = crate::media_info::MediaInfoHandle::new();
        media.update(|m| m.selected_audio = Some(0));
        let handle = Some(media.clone());
        assert!(!super::publish_accepted_audio_track(false, &handle, 5));
        assert_eq!(media.snapshot().selected_audio, Some(0));
        assert!(super::publish_accepted_audio_track(true, &handle, 1));
        assert_eq!(media.snapshot().selected_audio, Some(1));
        assert!(super::publish_accepted_audio_track(true, &None, 2));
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
    fn the_audio_clock_after_a_seek_at_double_speed_follows_the_device_rate() {
        let device_rate = 48_000u32;
        let speed = 2.0f32;
        let resampled_rate = (device_rate as f32 / speed).round() as u32;
        let handle = crate::audio::AudioHandle::new();
        handle.set_speed(speed);
        handle.reset_samples_played();
        let decoded = crate::audio::AudioSamples {
            data: Vec::new(),
            sample_rate: resampled_rate,
            channels: 2,
            pts: Duration::from_secs(10),
        };
        let mut feed = crate::ring_feed::RingFeed::new(
            crate::audio_ring_buffer::audio_ring_buffer(
                crate::audio_ring_buffer::RingBufferConfig {
                    capacity_samples: 1 << 10,
                    prefill_samples: 0,
                },
            )
            .0,
            handle.clone(),
            device_rate,
        );
        feed.write(&decoded);
        handle.enable_playback_epoch();
        handle.add_samples_played(u64::from(device_rate) * 2);
        assert_ne!(resampled_rate, device_rate);
        assert_eq!(handle.position(), Duration::from_secs(12));
    }

    use super::*;
    use crate::video::{CpuFrame, DecodedFrame, PixelFormat, Plane, VideoError, VideoMetadata};

    static DECODE_LOG_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    #[derive(Clone, Default)]
    struct LogSink(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);

    impl LogSink {
        fn text(&self) -> String {
            let buf = self.0.lock().unwrap_or_else(|e| e.into_inner());
            String::from_utf8_lossy(&buf).to_string()
        }
    }

    impl std::io::Write for LogSink {
        fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
            if let Ok(mut buf) = self.0.lock() {
                buf.extend_from_slice(data);
            }
            Ok(data.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for LogSink {
        type Writer = LogSink;
        fn make_writer(&'a self) -> LogSink {
            self.clone()
        }
    }

    struct DecodeFake {
        meta: crate::video::VideoMetadata,
        next_ms: u64,
        eof_after: u32,
        produced: u32,
        refuse_switch: bool,
    }

    impl VideoDecoderBackend for DecodeFake {
        fn open(_url: &str) -> Result<Self, VideoError> {
            Err(VideoError::Generic("unused".into()))
        }

        fn decode_next(&mut self) -> Result<Option<VideoFrame>, VideoError> {
            self.produced += 1;
            if self.produced > self.eof_after {
                return Ok(None);
            }
            let frame = make_test_frame(Duration::from_millis(self.next_ms));
            self.next_ms += 100;
            Ok(Some(frame))
        }

        fn seek(&mut self, p: Duration) -> Result<(), VideoError> {
            self.next_ms = p.as_millis() as u64;
            Ok(())
        }

        fn metadata(&self) -> &VideoMetadata {
            &self.meta
        }

        fn is_eof(&self) -> bool {
            self.produced > self.eof_after
        }

        fn select_variant(&mut self, _index: Option<u32>) -> Result<(), VideoError> {
            if self.refuse_switch {
                return Err(VideoError::Generic("no such variant".into()));
            }
            Ok(())
        }
    }

    struct PlaceholderFake {
        meta: crate::video::VideoMetadata,
        produced: Arc<std::sync::atomic::AtomicU32>,
        stop: Arc<AtomicBool>,
    }

    impl VideoDecoderBackend for PlaceholderFake {
        fn open(_url: &str) -> Result<Self, VideoError> {
            Err(VideoError::Generic("unused".into()))
        }

        fn decode_next(&mut self) -> Result<Option<VideoFrame>, VideoError> {
            if self.produced.fetch_add(1, Ordering::SeqCst) >= 4 {
                self.stop.store(true, Ordering::Release);
            }
            let plane = Plane {
                data: vec![0],
                stride: 1,
            };
            let cpu = CpuFrame::new(PixelFormat::Yuv420p, 1, 1, vec![plane]);
            Ok(Some(VideoFrame::new(
                Duration::ZERO,
                DecodedFrame::Cpu(cpu),
            )))
        }

        fn seek(&mut self, _p: Duration) -> Result<(), VideoError> {
            Ok(())
        }

        fn metadata(&self) -> &VideoMetadata {
            &self.meta
        }
    }

    #[test]
    fn placeholder_frames_do_not_hold_back_a_known_length() {
        let produced = Arc::new(std::sync::atomic::AtomicU32::new(0));
        let stop = Arc::new(AtomicBool::new(false));
        let fake = PlaceholderFake {
            meta: decode_fake(0).meta,
            produced: Arc::clone(&produced),
            stop: Arc::clone(&stop),
        };
        let duration = Arc::new(Mutex::new(None));
        let (_tx, rx) = crossbeam_channel::unbounded();
        let watched = Arc::clone(&duration);
        let stop_watch = Arc::clone(&stop);
        let watcher = std::thread::spawn(move || {
            for _ in 0..2000 {
                std::thread::sleep(Duration::from_millis(5));
                if watched.lock().is_some() {
                    break;
                }
            }
            stop_watch.store(true, Ordering::Release);
        });
        decode_loop(
            fake,
            Arc::new(FrameQueue::new(4)),
            rx,
            stop,
            Arc::clone(&duration),
            Arc::new(Mutex::new(None)),
            Arc::new(Mutex::new(None)),
            Arc::new(std::sync::atomic::AtomicI32::new(0)),
            None,
            Arc::new(AtomicU32::new(1.0f32.to_bits())),
        );
        let _ = watcher.join();
        assert_eq!(produced.load(Ordering::SeqCst), 1);
        assert_eq!(*duration.lock(), Some(Duration::from_secs(10)));
    }

    fn run_decode_loop_logged(decode: DecodeFake, cmds: Vec<DecodeCommand>) -> String {
        let sink = LogSink::default();
        let subscriber = tracing_subscriber::fmt()
            .with_writer(sink.clone())
            .with_ansi(false)
            .with_max_level(tracing::Level::INFO)
            .finish();
        let (tx, rx) = crossbeam_channel::unbounded();
        for cmd in cmds {
            let _ = tx.send(cmd);
        }
        let stop = Arc::new(AtomicBool::new(false));
        let queue = Arc::new(FrameQueue::new(4));
        let stop_watch = Arc::clone(&stop);
        let sink_watch = sink.clone();
        let watcher = std::thread::spawn(move || {
            for _ in 0..400 {
                std::thread::sleep(Duration::from_millis(5));
                let seen = sink_watch.text();
                if seen.contains("playback paused") || seen.contains("Variant selection failed") {
                    stop_watch.store(true, Ordering::Release);
                    return;
                }
            }
            stop_watch.store(true, Ordering::Release);
        });
        tracing::subscriber::with_default(subscriber, || {
            tracing::callsite::rebuild_interest_cache();
            decode_loop(
                decode,
                queue,
                rx,
                stop,
                Arc::new(Mutex::new(None)),
                Arc::new(Mutex::new(None)),
                Arc::new(Mutex::new(None)),
                Arc::new(std::sync::atomic::AtomicI32::new(0)),
                None,
                Arc::new(AtomicU32::new(1.0f32.to_bits())),
            );
        });
        let _ = watcher.join();
        sink.text()
    }

    fn decode_fake(eof_after: u32) -> DecodeFake {
        DecodeFake {
            meta: crate::video::VideoMetadata {
                width: 10,
                height: 10,
                duration: Some(Duration::from_secs(10)),
                frame_rate: 30.0,
                codec: "fake".to_string(),
                pixel_aspect_ratio: 1.0,
                start_time: None,
            },
            next_ms: 0,
            eof_after,
            produced: 0,
            refuse_switch: false,
        }
    }

    fn make_test_frame(pts: Duration) -> VideoFrame {
        let plane = Plane {
            data: vec![128; 100],
            stride: 10,
        };
        let cpu_frame = CpuFrame::new(PixelFormat::Yuv420p, 10, 10, vec![plane]);
        VideoFrame::new(pts, DecodedFrame::Cpu(cpu_frame))
    }

    #[test]
    fn test_frame_queue_push_pop() {
        let queue = FrameQueue::new(3);

        queue.push(make_test_frame(Duration::from_millis(0)));
        queue.push(make_test_frame(Duration::from_millis(33)));
        queue.push(make_test_frame(Duration::from_millis(66)));

        assert_eq!(queue.len(), 3);
        assert!(queue.is_full());

        let Some(frame) = queue.pop() else {
            panic!("Expected frame from queue");
        };
        assert_eq!(frame.pts, Duration::from_millis(0));

        assert_eq!(queue.len(), 2);
        assert!(!queue.is_full());
    }

    #[test]
    fn test_frame_queue_flush() {
        let queue = FrameQueue::new(5);

        queue.push(make_test_frame(Duration::from_millis(0)));
        queue.push(make_test_frame(Duration::from_millis(33)));

        assert_eq!(queue.len(), 2);

        queue.flush();

        assert!(queue.is_empty());
        assert!(!queue.is_eos());
    }

    #[test]
    fn decode_loop_logs_a_pause_once_with_its_reason() {
        let _serial = DECODE_LOG_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let logged = run_decode_loop_logged(decode_fake(1), vec![DecodeCommand::Play]);
        assert_eq!(logged.matches("playback paused").count(), 1, "{logged}");
        assert!(!logged.contains("PAUSED branch"), "{logged}");
        assert!(
            logged.contains("End of stream confirmed by decoder"),
            "{logged}"
        );
        assert!(logged.contains("reason=\"end of stream\""), "{logged}");
    }

    #[test]
    fn decode_loop_logs_a_pause_from_a_command_once() {
        let _serial = DECODE_LOG_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let logged = run_decode_loop_logged(
            decode_fake(1000),
            vec![DecodeCommand::Play, DecodeCommand::Pause],
        );
        assert_eq!(logged.matches("playback paused").count(), 1, "{logged}");
        assert!(logged.contains("reason=\"command\""), "{logged}");
        assert!(!logged.contains("PAUSED branch"), "{logged}");
    }

    #[test]
    fn a_refused_switch_keeps_playing_and_logs_no_pause() {
        let _serial = DECODE_LOG_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let mut fake = decode_fake(1000);
        fake.refuse_switch = true;
        let logged = run_decode_loop_logged(
            fake,
            vec![DecodeCommand::Play, DecodeCommand::SelectVariant(Some(9))],
        );
        assert!(logged.contains("Variant selection failed"), "{logged}");
        assert!(logged.contains("playback resumed"), "{logged}");
        assert_eq!(logged.matches("playback paused").count(), 0, "{logged}");
    }
}
