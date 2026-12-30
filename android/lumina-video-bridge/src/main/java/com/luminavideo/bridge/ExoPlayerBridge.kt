/**
 * ExoPlayer Bridge for lumina-video zero-copy video rendering.
 *
 * This class bridges ExoPlayer's video output to lumina-video's Rust rendering pipeline
 * using Android's HardwareBuffer API for zero-copy GPU frame sharing.
 *
 * # Usage
 *
 * Created internally by [LuminaVideo.createPlayer]. Do not construct directly.
 *
 * # Requirements
 *
 * - Android API 26+ (HardwareBuffer)
 * - ExoPlayer 2.x or Media3
 * - lumina-video native library loaded
 *
 * # Frame Format
 *
 * Uses [ImageFormat.PRIVATE] for HardwareBuffer extraction. ExoPlayer's decoder
 * typically produces YUV data (NV12/Y8Cb8Cr8_420). The Rust side handles both:
 * - RGBA buffers: direct single-plane Vulkan import
 * - YUV buffers: true zero-copy via VkSamplerYcbcrConversion, with CPU-assisted
 *   lockPlanes fallback when the Vulkan YUV path is unavailable
 */
package com.luminavideo.bridge

import android.content.Context
import android.graphics.ImageFormat
import android.hardware.HardwareBuffer
import android.media.ImageReader
import android.os.Handler
import android.os.HandlerThread
import android.util.Log
import android.view.Surface
import androidx.media3.common.C
import androidx.media3.common.Format
import androidx.media3.common.MediaItem
import androidx.media3.common.Metadata
import androidx.media3.common.PlaybackParameters
import androidx.media3.common.Player
import androidx.media3.common.TrackSelectionOverride
import androidx.media3.common.TrackSelectionParameters
import androidx.media3.common.Tracks
import androidx.media3.common.text.CueGroup
import androidx.media3.extractor.metadata.id3.ChapterFrame
import androidx.media3.extractor.metadata.id3.TextInformationFrame
import androidx.media3.common.VideoSize
import androidx.media3.exoplayer.DecoderReuseEvaluation
import androidx.media3.exoplayer.ExoPlayer
import androidx.media3.exoplayer.analytics.AnalyticsListener
import androidx.media3.exoplayer.audio.AudioSink
import java.util.concurrent.CountDownLatch
import java.util.concurrent.TimeUnit
import java.util.concurrent.atomic.AtomicBoolean
import java.util.concurrent.atomic.AtomicInteger

/**
 * Bridge between ExoPlayer and lumina-video's Rust zero-copy rendering.
 *
 * Extracts HardwareBuffer from decoded video frames via ImageReader
 * and submits them to Rust via JNI for GPU-accelerated display.
 *
 * Instances are created by [LuminaVideo.createPlayer] — do not construct directly.
 */
class ExoPlayerBridge internal constructor(private val nativeHandle: Long = 0L) {

    companion object {
        private const val TAG = "ExoPlayerBridge"

        /** Images in the ImageReader pool when the native library has not said how many it holds */
        private const val MAX_IMAGES = 12

        /** How often images the native side has finished with are closed, in ms */
        private const val IMAGE_RELEASE_INTERVAL_MS = 16L

        /** How long release waits for the player thread before going on, in ms */
        private const val RELEASE_WAIT_MS = 2000L

        /** Timeout for ExoPlayer creation on the HandlerThread */
        private const val INIT_TIMEOUT_SECONDS = 5L

        /** Whether the native library was successfully loaded */
        private var nativeLibraryLoaded = false

        init {
            try {
                System.loadLibrary(LuminaVideo.nativeLibrary)
                nativeLibraryLoaded = true
                Log.i(TAG, "Loaded lib${LuminaVideo.nativeLibrary}.so")
            } catch (e: UnsatisfiedLinkError) {
                nativeLibraryLoaded = false
                Log.e(TAG, "Failed to load lib${LuminaVideo.nativeLibrary}.so: ${e.message}")
            }
        }
    }

    // ImageReader for capturing decoded frames
    private var imageReader: ImageReader? = null

    // Surface provided to ExoPlayer for rendering
    private var surface: Surface? = null

    // Dedicated Looper thread for ExoPlayer (ExoPlayer requires a Looper thread)
    private var handlerThread: HandlerThread? = null
    private var handler: Handler? = null

    // Volume before muting (to restore on unmute)
    private var volumeBeforeMute: Float = 1.0f

    private var audioSink: OrderedAudioSink? = null
    private var audioFormat: Format? = null
    private var openAudioTracks = 0

    private val audioListener = object : AnalyticsListener {
        override fun onAudioInputFormatChanged(
            eventTime: AnalyticsListener.EventTime,
            format: Format,
            decoderReuseEvaluation: DecoderReuseEvaluation?,
        ) {
            audioFormat = format
        }

        override fun onAudioTrackInitialized(
            eventTime: AnalyticsListener.EventTime,
            audioTrackConfig: AudioSink.AudioTrackConfig,
        ) {
            openAudioTracks += 1
            publishAudioOutput(openedPayload(audioTrackConfig, audioFormat))
        }

        override fun onAudioTrackReleased(
            eventTime: AnalyticsListener.EventTime,
            audioTrackConfig: AudioSink.AudioTrackConfig,
        ) {
            openAudioTracks = maxOf(openAudioTracks - 1, 0)
            if (openAudioTracks == 0) publishAudioOutput("")
        }

        override fun onAudioSinkError(eventTime: AnalyticsListener.EventTime, audioSinkError: Exception) {
            Log.w(TAG, "audio sink error with ${audioFormat?.sampleMimeType}", audioSinkError)
        }
    }

    private fun publishAudioOutput(payload: String) {
        if (nativeHandle == 0L || isReleased.get()) return
        nativeOnAudioOutput(nativeHandle, payload)
    }

    private fun retriesWithoutBitstream(
        exoPlayer: ExoPlayer,
        error: androidx.media3.common.PlaybackException,
    ): Boolean {
        val fromSink = error.errorCode == androidx.media3.common.PlaybackException.ERROR_CODE_AUDIO_TRACK_INIT_FAILED ||
            error.errorCode == androidx.media3.common.PlaybackException.ERROR_CODE_AUDIO_TRACK_WRITE_FAILED
        val format = audioFormat
        if (!fromSink || format == null || audioSink?.giveUpOn(encodingOf(format)) != true) return false
        Log.w(TAG, "the output did not take ${format.sampleMimeType}, planning again without it")
        exoPlayer.prepare()
        return true
    }

    fun setAudioOrders(payload: String) {
        handler?.post {
            val p = player
            val sink = audioSink
            if (p == null || sink == null) {
                Log.w(TAG, "setAudioOrders(): this player has no ordered sink")
                return@post
            }
            val before = sink.orders
            sink.orders = AudioOrders(payload)
            if (before.refuse == sink.orders.refuse || p.playbackState == Player.STATE_IDLE) return@post
            p.stop()
            p.prepare()
        }
    }

    // Player reference for lifecycle management
    private var player: ExoPlayer? = null

    // State tracking
    private val isReleased = AtomicBoolean(false)
    private val frameCount = AtomicInteger(0)
    private val heldImages = java.util.LinkedHashMap<Long, android.media.Image>()
    private var poolImages = MAX_IMAGES
    private var heldAtMost = MAX_IMAGES - 2
    private var imagesForcedBack = 0L
    private var poolRebuilds = 0
    private var cpuReadable = false
    private var nextImageId = 1L
    private var lastImageTimestampNs = Long.MIN_VALUE
    private var imageTimestampRegressions = 0

    private var audioRefs: List<Pair<Tracks.Group, Int>> = emptyList()
    private var textRefs: List<Pair<Tracks.Group, Int>> = emptyList()
    @Volatile private var selectedTextId: String? = null
    private val chapters = ArrayList<ChapterFrame>()
    private var trackGeneration = 0L
    var staleSelections = 0
        private set

    // Player listener for cleanup on release
    private var playerListener: Player.Listener? = null

    // Player ID for per-player frame queue routing.
    // Generated by nativeGeneratePlayerId() during init; 0 = not yet assigned.
    private var playerId: Long = 0L

    // Current video dimensions (updated on video size change)
    private var videoWidth = 0
    private var videoHeight = 0

    // True when Surface is provided by native NDK ImageReader (via setVideoSurfaceFromNative)
    private var ndkMode = false

    // Cached position/duration — updated on player thread, read from any thread.
    // ExoPlayer with setLooper() enforces thread access, so we can't call getters directly
    // from Rust's decode thread. These volatile fields provide stale-but-safe reads.
    @Volatile private var audioOnly = false
    private val pendingSeekMs = java.util.concurrent.atomic.AtomicLong(-1L)
    @Volatile private var cachedPositionMs: Long = 0L
    @Volatile private var cachedDurationMs: Long = -1L

    /**
     * Creates ExoPlayer on a dedicated HandlerThread and sets up ImageReader.
     *
     * This method blocks the calling thread (via CountDownLatch) until ExoPlayer
     * is fully initialized, or until [INIT_TIMEOUT_SECONDS] elapses.
     *
     * Called by [LuminaVideo.createPlayer] from a Rust background thread.
     *
     * @param context Application context for ExoPlayer creation
     * @param builder Optional custom ExoPlayer.Builder. If null, default is used.
     * @return true if ExoPlayer was created successfully, false on timeout or error
     */
    internal fun initializeWithPlayer(
        context: Context,
        builder: ExoPlayer.Builder? = null,
        audioOrders: String = "",
    ): Boolean {
        if (isReleased.get()) {
            Log.w(TAG, "Cannot initialize - bridge is released")
            return false
        }

        if (!nativeLibraryLoaded) {
            Log.e(TAG, "Cannot initialize - native library not loaded")
            return false
        }

        // Generate unique player ID for per-player frame queue isolation
        playerId = try {
            nativeGeneratePlayerId()
        } catch (e: Exception) {
            Log.e(TAG, "nativeGeneratePlayerId() failed, using legacy queue: ${e.message}")
            0L
        }
        Log.i(TAG, "Assigned player_id=$playerId")

        // Create dedicated Looper thread for this player instance
        handlerThread = HandlerThread("LuminaVideoPlayer").apply { start() }
        handler = Handler(handlerThread!!.looper)

        val latch = CountDownLatch(1)
        var success = false

        handler!!.post {
            try {
                val renderers = OrderedRenderersFactory(context, AudioOrders(audioOrders))
                val exoPlayer = (builder ?: ExoPlayer.Builder(
                    context,
                    renderers.setEnableDecoderFallback(true)
                ))
                    .setLooper(handlerThread!!.looper)
                    .build()
                    .apply {
                        setVideoScalingMode(androidx.media3.common.C.VIDEO_SCALING_MODE_SCALE_TO_FIT)
                    }

                player = exoPlayer
                audioSink = renderers.sink
                exoPlayer.addAnalyticsListener(audioListener)
                exoPlayer.setVideoFrameMetadataListener { presentationTimeUs, releaseTimeNs, _, _ ->
                    if (playerId != 0L && nativeLibraryLoaded && !isReleased.get()) {
                        try {
                            nativeOnFrameTime(playerId, releaseTimeNs, presentationTimeUs)
                        } catch (e: UnsatisfiedLinkError) {
                        }
                    }
                }
                setupListenersAndSurface(exoPlayer)
                success = true
                Log.i(TAG, "ExoPlayer created on ${Thread.currentThread().name}")
            } catch (e: Exception) {
                Log.e(TAG, "Failed to create ExoPlayer: ${e.message}", e)
            }
            latch.countDown()
        }

        val completed = latch.await(INIT_TIMEOUT_SECONDS, TimeUnit.SECONDS)
        if (!completed || !success) {
            Log.e(TAG, "ExoPlayer creation ${if (!completed) "timed out" else "failed"} after ${INIT_TIMEOUT_SECONDS}s, cleaning up")
            release()
            return false
        }

        return true
    }

    /**
     * Sets up video size listener and initial ImageReader surface on the player.
     *
     * Must be called on the player's Looper thread.
     */
    private fun setupListenersAndSurface(exoPlayer: ExoPlayer) {
        // Listen for video size changes, playback state, and errors
        playerListener = object : Player.Listener {
            override fun onVideoSizeChanged(videoSize: VideoSize) {
                Log.d(TAG, "onVideoSizeChanged: ${videoSize.width}x${videoSize.height}")
                if (videoSize.width > 0 && videoSize.height > 0) {
                    // Don't set videoWidth/videoHeight here — setupImageReader checks
                    // them for its early-return guard and updates them itself
                    if (!ndkMode) {
                        setupImageReader(videoSize.width, videoSize.height)
                    }
                    if (nativeHandle != 0L) {
                        nativeOnVideoSizeChanged(nativeHandle, videoSize.width, videoSize.height)
                    }
                }
            }

            override fun onPlaybackStateChanged(playbackState: Int) {
                updateCachedValues()
                if (nativeHandle != 0L) {
                    nativeOnPlaybackStateChanged(nativeHandle, playbackState)
                }
            }

            override fun onIsPlayingChanged(isPlaying: Boolean) {
                updateCachedValues()
                if (nativeHandle != 0L) {
                    val dur = exoPlayer.duration
                    val durationMs = if (dur == androidx.media3.common.C.TIME_UNSET) -1L else dur
                    nativeOnDurationChanged(nativeHandle, durationMs)
                }
            }

            override fun onTracksChanged(tracks: Tracks) {
                audioOnly = tracks.groups.isNotEmpty() &&
                    tracks.groups.none { it.type == C.TRACK_TYPE_VIDEO }
                publishMediaInfo(tracks)
            }

            override fun onMetadata(metadata: Metadata) {
                if (collectChapters(metadata)) {
                    publishMediaInfo(exoPlayer.currentTracks)
                }
            }

            override fun onTrackSelectionParametersChanged(parameters: TrackSelectionParameters) {
                publishMediaInfo(exoPlayer.currentTracks)
            }

            override fun onPlaybackParametersChanged(playbackParameters: PlaybackParameters) {
                if (nativeHandle != 0L) {
                    nativeOnSpeedChanged(nativeHandle, playbackParameters.speed)
                }
            }

            override fun onCues(cueGroup: CueGroup) {
                if (nativeHandle == 0L) return
                val stream = selectedTextId ?: return
                val text = cueGroup.cues.mapNotNull { it.text?.toString() }.joinToString("\n")
                nativeOnCues(nativeHandle, stream, cueGroup.presentationTimeUs / 1000, text)
            }

            override fun onPlayerError(error: androidx.media3.common.PlaybackException) {
                Log.e(TAG, "ExoPlayer error: ${error.message}", error)
                if (retriesWithoutBitstream(exoPlayer, error)) return
                if (nativeHandle != 0L) {
                    nativeOnError(nativeHandle, error.message ?: "Unknown ExoPlayer error")
                }
            }
        }
        exoPlayer.addListener(playerListener!!)

        // Periodically update cached position/duration on the player thread
        // so Rust can read them from any thread via volatile fields
        startPositionUpdater()

        // Create initial ImageReader (unless NDK mode is active)
        if (!ndkMode && imageReader == null && surface == null) {
            Log.i(TAG, "Creating initial ImageReader with default 1920x1080 size")
            setupImageReader(1920, 1080)
        }
    }

    /**
     * Loads and plays a video from the given URL.
     *
     * Called by Rust code to start video playback. Posts to the player's
     * HandlerThread to satisfy ExoPlayer's threading requirements.
     */
    fun play(url: String) {
        handler?.post {
            val p = player
            if (p == null) {
                Log.w(TAG, "play() called but player not initialized")
                return@post
            }
            Log.d(TAG, "play($url)")
            chapters.clear()
            p.trackSelectionParameters = p.trackSelectionParameters.buildUpon()
                .setTrackTypeDisabled(C.TRACK_TYPE_TEXT, true)
                .build()
            val mediaItem = MediaItem.fromUri(url)
            p.setMediaItem(mediaItem)
            p.prepare()
            p.play()
        } ?: Log.w(TAG, "play() called before initializeWithPlayer()")
    }

    /**
     * Pauses video playback.
     */
    fun pause() {
        handler?.post { player?.pause() }
    }

    /**
     * Resumes video playback.
     */
    fun resume() {
        handler?.post { player?.play() }
    }

    /**
     * Seeks to the specified position.
     *
     * @param positionMs Position in milliseconds
     */
    fun seek(positionMs: Long) {
        pendingSeekMs.set(positionMs)
        handler?.post {
            player?.seekTo(positionMs)
            updateCachedValues()
            pendingSeekMs.compareAndSet(positionMs, -1L)
        }
    }

    /**
     * Sets the playback volume.
     *
     * @param volume Volume level (0.0 to 1.0)
     */
    fun setVolume(volume: Float) {
        handler?.post { player?.let { it.volume = volume.coerceIn(0f, 1f) } }
    }

    /**
     * Sets the muted state.
     *
     * @param muted True to mute, false to unmute
     */
    fun setMuted(muted: Boolean) {
        handler?.post {
            player?.let { p ->
                if (muted) {
                    volumeBeforeMute = p.volume
                    p.volume = 0f
                } else {
                    p.volume = volumeBeforeMute
                }
            }
        }
    }

    fun setSpeed(speed: Float) {
        handler?.post { player?.playbackParameters = PlaybackParameters(speed) }
    }

    fun selectAudioTrack(index: Int, generation: Long) {
        handler?.post {
            if (generation != trackGeneration) {
                Log.e(TAG, "selectAudioTrack($index): stale track list, generation $generation but current is $trackGeneration")
                staleSelections++
                return@post
            }
            val ref = audioRefs.getOrNull(index)
            val p = player
            if (ref == null || p == null) {
                Log.w(TAG, "selectAudioTrack($index): no such track")
                return@post
            }
            p.trackSelectionParameters = p.trackSelectionParameters.buildUpon()
                .setOverrideForType(TrackSelectionOverride(ref.first.mediaTrackGroup, listOf(ref.second)))
                .build()
        }
    }

    fun selectSubtitleTrack(index: Int, generation: Long) {
        handler?.post {
            if (generation != trackGeneration) {
                Log.e(TAG, "selectSubtitleTrack($index): stale track list, generation $generation but current is $trackGeneration")
                staleSelections++
                return@post
            }
            val p = player ?: return@post
            val builder = p.trackSelectionParameters.buildUpon()
            if (index < 0) {
                builder.clearOverridesOfType(C.TRACK_TYPE_TEXT)
                    .setTrackTypeDisabled(C.TRACK_TYPE_TEXT, true)
            } else {
                val ref = textRefs.getOrNull(index)
                if (ref == null) {
                    Log.w(TAG, "selectSubtitleTrack($index): no such track")
                    return@post
                }
                builder.setTrackTypeDisabled(C.TRACK_TYPE_TEXT, false)
                    .setOverrideForType(TrackSelectionOverride(ref.first.mediaTrackGroup, listOf(ref.second)))
            }
            p.trackSelectionParameters = builder.build()
        }
    }

    fun selectVariant(bitrate: Int, width: Int, height: Int) {
        handler?.post {
            val p = player ?: return@post
            Log.i(TAG, "variant chosen: ${width}x$height at $bitrate bps")
            val builder = p.trackSelectionParameters.buildUpon()
                .clearOverridesOfType(C.TRACK_TYPE_VIDEO)
            if (bitrate > 0) {
                val chosen = p.currentTracks.groups
                    .filter { it.type == C.TRACK_TYPE_VIDEO }
                    .flatMap { group -> (0 until group.length).map { group to it } }
                    .filter { (group, i) -> group.isTrackSupported(i) }
                    .minByOrNull { (group, i) ->
                        val format = group.getTrackFormat(i)
                        kotlin.math.abs(format.height - height) * 1_000_000_000L +
                            kotlin.math.abs(format.bitrate - bitrate)
                    }
                if (chosen == null) {
                    Log.w(TAG, "variant ${width}x$height: no such video track")
                    return@post
                }
                builder.setOverrideForType(
                    TrackSelectionOverride(chosen.first.mediaTrackGroup, listOf(chosen.second))
                )
            }
            p.trackSelectionParameters = builder.build()
        }
    }

    private fun collectChapters(metadata: Metadata): Boolean {
        var added = false
        for (i in 0 until metadata.length()) {
            val entry = metadata.get(i)
            if (entry is ChapterFrame && chapters.none { it.chapterId == entry.chapterId }) {
                chapters.add(entry)
                added = true
            }
        }
        return added
    }

    private fun chapterTitle(frame: ChapterFrame): String? {
        for (i in 0 until frame.subFrameCount) {
            val sub = frame.getSubFrame(i)
            if (sub is TextInformationFrame && sub.id == "TIT2") {
                return sub.values.firstOrNull()
            }
        }
        return null
    }

    private fun publishMediaInfo(tracks: Tracks) {
        if (nativeHandle == 0L || isReleased.get()) return
        val audio = ArrayList<Pair<Tracks.Group, Int>>()
        val text = ArrayList<Pair<Tracks.Group, Int>>()
        val sb = StringBuilder()
        var variantGroup: Tracks.Group? = null
        var selectedText: String? = null
        for ((gi, group) in tracks.groups.withIndex()) {
            for (ti in 0 until group.length) {
                val f = group.getTrackFormat(ti)
                f.metadata?.let { collectChapters(it) }
                val id = "$gi:$ti"
                val selected = if (group.isTrackSelected(ti)) "1" else "0"
                val default = if (f.selectionFlags and C.SELECTION_FLAG_DEFAULT != 0) "1" else "0"
                when (group.type) {
                    C.TRACK_TYPE_AUDIO -> {
                        sb.append(audioLine(audio.size, id, f, default, selected))
                        audio.add(Pair(group, ti))
                    }
                    C.TRACK_TYPE_TEXT -> {
                        val mime = f.sampleMimeType ?: ""
                        val bitmap = mime == "application/pgs" || mime == "application/dvbsubs" ||
                            mime == "application/vobsub" || mime == "application/x-quicktime-tx3g-bitmap"
                        val forced = if (f.selectionFlags and C.SELECTION_FLAG_FORCED != 0) "1" else "0"
                        val sdh = if (f.roleFlags and (C.ROLE_FLAG_CAPTION or C.ROLE_FLAG_DESCRIBES_MUSIC_AND_SOUND) != 0) "1" else "0"
                        sb.append("S\t${text.size}\t$id\t${escapeField(f.language)}\t${escapeField(f.label)}\t")
                            .append("${escapeField(mime)}\t${if (bitmap) "1" else "0"}\t$forced\t$sdh\t$default\t$selected\n")
                        if (group.isTrackSelected(ti)) {
                            selectedText = id
                        }
                        text.add(Pair(group, ti))
                    }
                }
            }
            if (group.type == C.TRACK_TYPE_VIDEO && group.length > 1 && variantGroup == null) {
                variantGroup = group
            }
        }
        audioRefs = audio
        textRefs = text
        selectedTextId = selectedText
        variantGroup?.let { group ->
            for (ti in 0 until group.length) {
                val f = group.getTrackFormat(ti)
                val bitrate = if (f.bitrate > 0) f.bitrate else f.averageBitrate
                sb.append("V\t$bitrate\t${maxOf(f.width, 0)}\t${maxOf(f.height, 0)}\t${escapeField(f.codecs)}\n")
            }
        }
        for (c in chapters.sortedBy { it.startTimeMs }) {
            sb.append("C\t${c.startTimeMs}\t${c.endTimeMs}\t${escapeField(chapterTitle(c))}\n")
        }
        val params = player?.trackSelectionParameters
        val maxBitrate = params?.maxVideoBitrate ?: Int.MAX_VALUE
        val maxWidth = params?.maxVideoWidth ?: Int.MAX_VALUE
        val maxHeight = params?.maxVideoHeight ?: Int.MAX_VALUE
        if (maxBitrate == Int.MAX_VALUE) {
            sb.append("X\t\n")
        } else {
            sb.append("X\t$maxBitrate\t${if (maxWidth == Int.MAX_VALUE) 0 else maxWidth}\t${if (maxHeight == Int.MAX_VALUE) 0 else maxHeight}\n")
        }
        trackGeneration += 1
        sb.append("G\t$trackGeneration\n")
        nativeOnMediaInfo(nativeHandle, sb.toString())
    }

    /**
     * Updates cached position/duration from the player.
     * Must be called on the player's Looper thread.
     */
    private fun updateCachedValues() {
        player?.let { p ->
            cachedPositionMs = p.currentPosition
            val dur = p.duration
            cachedDurationMs = if (dur == androidx.media3.common.C.TIME_UNSET) -1L else dur
        }
    }

    /**
     * Starts a periodic Runnable on the handler thread to update cached position.
     * Runs every 250ms while the player is alive.
     */
    private fun startPositionUpdater() {
        val releaser = object : Runnable {
            override fun run() {
                if (!isReleased.get()) {
                    releaseDroppedImages()
                    makeImagesCpuReadableIfAsked()
                    handler?.postDelayed(this, IMAGE_RELEASE_INTERVAL_MS)
                }
            }
        }
        handler?.postDelayed(releaser, IMAGE_RELEASE_INTERVAL_MS)
        val updater = object : Runnable {
            override fun run() {
                if (!isReleased.get()) {
                    updateCachedValues()
                    handler?.postDelayed(this, 250)
                }
            }
        }
        handler?.postDelayed(updater, 250)
    }

    /**
     * Gets the current playback position in milliseconds.
     *
     * Returns a cached value updated every ~250ms on the player thread.
     * Safe to call from any thread (Rust decode thread, main thread, etc.).
     *
     * @return Current position in ms, or 0 if not playing
     */
    fun isAudioOnly(): Boolean = audioOnly

    fun getCurrentPosition(): Long {
        val seeking = pendingSeekMs.get()
        return if (seeking >= 0) seeking else cachedPositionMs
    }

    /**
     * Gets the total duration of the video in milliseconds.
     *
     * Returns a cached value updated on playback state changes and periodically.
     * Safe to call from any thread.
     *
     * @return Duration in ms, or -1 if unknown
     */
    fun getDuration(): Long {
        return cachedDurationMs
    }

    /**
     * Returns the player ID assigned during initialization.
     * Called from Rust JNI to route frames to the correct per-player queue.
     */
    fun getPlayerId(): Long {
        return playerId
    }

    /**
     * Sets the video surface from native code (NDK ImageReader mode).
     *
     * Called by Rust when using NDK AImageReader for zero-copy with sync fence support.
     *
     * @param surface The Surface from ANativeWindow_toSurface (backed by NDK AImageReader)
     */
    fun setVideoSurfaceFromNative(surface: Surface) {
        Log.d(TAG, "setVideoSurfaceFromNative called - switching to NDK ImageReader mode")
        // Post all mutations to the handler thread to avoid racing with
        // onImageAvailable and setupImageReader
        handler?.post {
            ndkMode = true
            releaseHeldImages()
            imageReader?.close()
            imageReader = null
            this.surface?.release()
            this.surface = surface
            player?.setVideoSurface(surface)
            Log.i(TAG, "Video surface set from native (NDK ImageReader mode active)")
        } ?: Log.w(TAG, "setVideoSurfaceFromNative called before handler initialized")
    }

    private fun makeImagesCpuReadableIfAsked() {
        if (cpuReadable || imageReader == null || !nativeLibraryLoaded) return
        if (!nativeWantsCpuReadableImages(playerId)) return
        cpuReadable = true
        val width = videoWidth
        val height = videoHeight
        videoWidth = 0
        Log.i(TAG, "image pool: the renderer reads frames on the CPU, rebuilding readable")
        setupImageReader(width, height)
        player?.let { if (!it.playWhenReady) it.seekTo(it.currentPosition) }
    }

    /**
     * Creates or recreates the ImageReader with the correct dimensions.
     *
     * IMPORTANT: ImageReader dimensions MUST match video resolution,
     * otherwise BufferQueue errors will occur.
     */
    private fun setupImageReader(width: Int, height: Int) {
        if (width == videoWidth && height == videoHeight && imageReader != null) {
            return
        }

        val oldReader = imageReader
        val oldSurface = surface

        Log.i(TAG, "Setting up ImageReader: ${width}x${height}")

        try {
            if (nativeLibraryLoaded) {
                try {
                    poolImages = nativeImagePoolSize()
                    heldAtMost = nativeImagesHeldAtMost()
                } catch (e: UnsatisfiedLinkError) {
                    Log.w(TAG, "native library gave no image pool size, using $MAX_IMAGES")
                }
            }
            poolRebuilds++
            Log.i(TAG, "image pool: $poolImages images, the app holds at most $heldAtMost, rebuild $poolRebuilds")
            val newReader = ImageReader.newInstance(
                width,
                height,
                ImageFormat.PRIVATE,
                poolImages,
                if (cpuReadable) {
                    HardwareBuffer.USAGE_GPU_SAMPLED_IMAGE or HardwareBuffer.USAGE_CPU_READ_OFTEN
                } else {
                    HardwareBuffer.USAGE_GPU_SAMPLED_IMAGE
                }
            ).apply {
                setOnImageAvailableListener(
                    { reader -> onImageAvailable(reader) },
                    handler
                )
            }

            val newSurface = newReader.surface
            player?.setVideoSurface(newSurface)
            releaseHeldImages()
            oldReader?.close()
            oldSurface?.release()

            imageReader = newReader
            surface = newSurface
            videoWidth = width
            videoHeight = height

            Log.i(TAG, "ImageReader created and attached to player")
        } catch (e: Exception) {
            Log.e(TAG, "Failed to create ImageReader: ${e.message}")
        }
    }

    /**
     * Called when a new decoded frame is available in the ImageReader.
     */
    private fun onImageAvailable(reader: ImageReader) {
        if (isReleased.get()) return
        if (!nativeLibraryLoaded) return

        releaseDroppedImages()
        while (heldImages.size >= heldAtMost) {
            val oldest = heldImages.entries.iterator()
            if (!oldest.hasNext()) break
            val entry = oldest.next()
            entry.value.close()
            oldest.remove()
            imagesForcedBack++
            if (imagesForcedBack and (imagesForcedBack - 1) == 0L) {
                Log.w(TAG, "image pool: $imagesForcedBack images taken back early so the decoder can go on (held $heldAtMost of $poolImages)")
            }
        }
        val image = try {
            reader.acquireLatestImage()
        } catch (e: Exception) {
            Log.w(TAG, "Failed to acquire image: ${e.message}")
            return
        } ?: return

        var hardwareBuffer: HardwareBuffer? = null
        var submitted = false
        val imageId = nextImageId++
        try {
            hardwareBuffer = image.hardwareBuffer
            if (image.timestamp <= lastImageTimestampNs) {
                imageTimestampRegressions++
                Log.w(TAG, "image timestamp regression ${image.timestamp} after $lastImageTimestampNs, total $imageTimestampRegressions")
            }
            lastImageTimestampNs = image.timestamp
            if (hardwareBuffer != null) {
                val fenceFd = -1

                nativeSubmitHardwareBuffer(
                    hardwareBuffer,
                    image.timestamp,
                    image.width,
                    image.height,
                    playerId,
                    fenceFd,
                    imageId,
                    cachedPositionMs
                )

                frameCount.incrementAndGet()
                submitted = true
            }
        } catch (e: Exception) {
            Log.e(TAG, "Error processing frame: ${e.message}")
        } finally {
            hardwareBuffer?.close()
            if (submitted) {
                heldImages[imageId] = image
            } else {
                image.close()
            }
        }
    }

    private fun releaseDroppedImages() {
        if (playerId == 0L) return
        val ids = nativeTakeReleasedImageIds(playerId) ?: return
        for (id in ids) {
            heldImages.remove(id)?.close()
        }
    }

    private fun releaseHeldImages() {
        for (image in heldImages.values) {
            image.close()
        }
        heldImages.clear()
    }

    /**
     * Gets the number of frames submitted to Rust.
     */
    fun getFrameCount(): Int = frameCount.get()

    /**
     * Releases all resources held by this bridge.
     *
     * Safe to call multiple times (idempotent).
     */
    fun release() {
        if (isReleased.getAndSet(true)) {
            return
        }

        Log.i(TAG, "Releasing bridge (submitted ${frameCount.get()} frames, player_id=$playerId)")

        // Post cleanup to the player's thread
        handler?.post {
            playerListener?.let { listener ->
                player?.removeListener(listener)
            }
            playerListener = null

            player?.setVideoSurface(null)
            player?.release()
            player = null

            surface?.release()
            surface = null

            releaseHeldImages()
            imageReader?.close()
            imageReader = null
        }

        // Wait for cleanup to complete before nulling references.
        // quitSafely() processes pending messages then terminates.
        val thread = handlerThread
        thread?.quitSafely()
        try {
            thread?.join(RELEASE_WAIT_MS)
        } catch (_: InterruptedException) {
            Log.w(TAG, "Interrupted while waiting for HandlerThread to finish")
        }
        if (thread?.isAlive == true) {
            Log.w(TAG, "player thread still busy after $RELEASE_WAIT_MS ms, its late callbacks find a closed handle")
        }
        handlerThread = null
        handler = null

        if (nativeLibraryLoaded && playerId != 0L) {
            nativeReleasePlayer(playerId)
        }
    }

    // ========================================================================
    // JNI Native Methods
    // ========================================================================

    private external fun nativeGeneratePlayerId(): Long

    private external fun nativeReleasePlayer(playerId: Long)

    private external fun nativeSubmitHardwareBuffer(
        buffer: HardwareBuffer,
        timestampNs: Long,
        width: Int,
        height: Int,
        playerId: Long,
        fenceFd: Int,
        imageId: Long,
        positionMs: Long
    )

    private external fun nativeTakeReleasedImageIds(playerId: Long): LongArray?

    private external fun nativeImagePoolSize(): Int

    private external fun nativeWantsCpuReadableImages(playerId: Long): Boolean

    private external fun nativeImagesHeldAtMost(): Int

    private external fun nativeOnFrameTime(playerId: Long, releaseTimeNs: Long, presentationTimeUs: Long)

    private external fun nativeOnVideoSizeChanged(nativeHandle: Long, width: Int, height: Int)

    private external fun nativeOnPlaybackStateChanged(nativeHandle: Long, stateValue: Int)

    private external fun nativeOnError(nativeHandle: Long, errorMessage: String)

    private external fun nativeOnDurationChanged(nativeHandle: Long, durationMs: Long)

    private external fun nativeOnMediaInfo(nativeHandle: Long, payload: String)

    private external fun nativeOnAudioOutput(nativeHandle: Long, payload: String)

    private external fun nativeOnSpeedChanged(nativeHandle: Long, speed: Float)

    private external fun nativeOnCues(nativeHandle: Long, stream: String, startMs: Long, text: String)
}
