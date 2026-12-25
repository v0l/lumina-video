package com.luminavideo.bridge

import android.content.Context
import android.media.AudioDeviceInfo
import android.media.AudioManager
import android.os.Build
import android.util.Log
import androidx.media3.common.AudioAttributes
import androidx.media3.common.C
import androidx.media3.common.Format
import androidx.media3.common.MediaItem
import androidx.media3.common.MimeTypes
import androidx.media3.common.util.Util
import androidx.media3.exoplayer.DefaultRenderersFactory
import androidx.media3.exoplayer.MetadataRetriever
import androidx.media3.exoplayer.audio.AudioCapabilities
import androidx.media3.exoplayer.audio.AudioSink
import androidx.media3.exoplayer.audio.DefaultAudioSink
import androidx.media3.exoplayer.audio.ForwardingAudioSink
import androidx.media3.exoplayer.mediacodec.MediaCodecUtil
import java.util.concurrent.TimeUnit

internal val ENCODING_NAMES = mapOf(
    C.ENCODING_AC3 to "ac3",
    C.ENCODING_E_AC3 to "eac3",
    C.ENCODING_E_AC3_JOC to "eac3-joc",
    C.ENCODING_DTS to "dts",
    C.ENCODING_DTS_HD to "dts-hd",
    C.ENCODING_DTS_UHD_P2 to "dts-x",
    C.ENCODING_DOLBY_TRUEHD to "truehd",
)

private val OBJECT_AUDIO = setOf(C.ENCODING_E_AC3_JOC, C.ENCODING_DTS_UHD_P2)

private val DECODED_TYPES = listOf(
    MimeTypes.AUDIO_AC3,
    MimeTypes.AUDIO_E_AC3,
    MimeTypes.AUDIO_DTS,
    MimeTypes.AUDIO_DTS_HD,
    MimeTypes.AUDIO_TRUEHD,
    MimeTypes.AUDIO_AAC,
    MimeTypes.AUDIO_OPUS,
    MimeTypes.AUDIO_FLAC,
    MimeTypes.AUDIO_MPEG,
    MimeTypes.AUDIO_VORBIS,
)

private val HDMI_TYPES = setOf(
    AudioDeviceInfo.TYPE_HDMI,
    AudioDeviceInfo.TYPE_HDMI_ARC,
    AudioDeviceInfo.TYPE_HDMI_EARC,
)

internal fun encodingOf(format: Format): Int =
    format.sampleMimeType?.let { MimeTypes.getEncoding(it, format.codecs) } ?: C.ENCODING_INVALID

internal fun escapeField(value: String?): String =
    value.orEmpty().replace("\\", "\\\\").replace("\t", "\\t").replace("\n", "\\n").replace("\r", "")

internal fun audioLine(index: Int, id: String, f: Format, default: String, selected: String): String {
    val encoding = encodingOf(f)
    val codec = if (encoding in ENCODING_NAMES) f.sampleMimeType else f.codecs ?: f.sampleMimeType
    val known = { n: Int -> if (n > 0) n.toString() else "" }
    val objects = if (encoding in OBJECT_AUDIO) "1" else "0"
    return listOf(
        "A", index.toString(), id, escapeField(f.language), escapeField(f.label), escapeField(codec),
        known(f.channelCount), known(f.sampleRate), known(f.bitrate), default, selected, objects,
    ).joinToString("\t", postfix = "\n")
}

internal object DeviceAudio {
    private const val TAG = "LuminaDeviceAudio"

    fun read(context: Context): String {
        val lines = ArrayList<String>()
        val capabilities = AudioCapabilities.getCapabilities(context)
        lines.add("channels\t${capabilities.maxChannelCount}")
        for ((encoding, name) in ENCODING_NAMES) {
            if (capabilities.supportsEncoding(encoding)) lines.add("encoding\t$name")
        }
        for (mime in DECODED_TYPES) {
            try {
                if (MediaCodecUtil.getDecoderInfos(mime, false, false).isNotEmpty()) lines.add("decoder\t$mime")
            } catch (e: MediaCodecUtil.DecoderQueryException) {
                Log.w(TAG, "decoder query for $mime failed", e)
            }
        }
        lines.addAll(outputs(context))
        val payload = lines.joinToString("\n")
        Log.i(TAG, "read: ${payload.replace('\t', ' ').replace("\n", "; ")}")
        return payload
    }

    private fun outputs(context: Context): List<String> {
        val manager = context.getSystemService(Context.AUDIO_SERVICE) as AudioManager
        val routed = routedIds(manager)
        return manager.getDevices(AudioManager.GET_DEVICES_OUTPUTS).map { d ->
            val counts = d.channelCounts.toList() +
                d.channelMasks.map { Integer.bitCount(it) } +
                d.channelIndexMasks.map { Integer.bitCount(it) }
            val isRouted = if (d.id in routed) "1" else "0"
            val isHdmi = if (d.type in HDMI_TYPES) "1" else "0"
            "output\t$isRouted\t$isHdmi\t${escapeField(d.productName?.toString())}\t" +
                counts.filter { it > 0 }.distinct().sorted().joinToString(",")
        }
    }

    private fun routedIds(manager: AudioManager): Set<Int> {
        if (Build.VERSION.SDK_INT < 33) return emptySet()
        val attributes = AudioAttributes.Builder()
            .setUsage(C.USAGE_MEDIA)
            .setContentType(C.AUDIO_CONTENT_TYPE_MOVIE)
            .build()
            .audioAttributesV21.audioAttributes
        return manager.getAudioDevicesForAttributes(attributes).map { it.id }.toSet()
    }

    fun tracks(context: Context, url: String, timeoutMs: Long): String {
        val groups = MetadataRetriever.retrieveMetadata(context, MediaItem.fromUri(url))
            .get(timeoutMs, TimeUnit.MILLISECONDS)
        val out = StringBuilder()
        var index = 0
        for (gi in 0 until groups.length) {
            val group = groups.get(gi)
            if (group.type != C.TRACK_TYPE_AUDIO) continue
            for (ti in 0 until group.length) {
                val f = group.getFormat(ti)
                val default = if (f.selectionFlags and C.SELECTION_FLAG_DEFAULT != 0) "1" else "0"
                out.append(audioLine(index++, "$gi:$ti", f, default, "0"))
            }
        }
        return out.toString()
    }
}

internal class AudioOrders(payload: String) {
    val refuse: Set<Int>
    val force: Set<Int>
    val maxChannels: Int

    init {
        val fields = payload.lines().associate { it.substringBefore('\t') to it.substringAfter('\t', "") }
        val encodings = { key: String ->
            val names = fields[key].orEmpty().split(',')
            ENCODING_NAMES.filterValues { it in names }.keys
        }
        refuse = encodings("refuse")
        force = encodings("force")
        maxChannels = fields["channels"]?.toIntOrNull() ?: 0
    }
}

internal class OrderedAudioSink(sink: AudioSink, @Volatile var orders: AudioOrders) : ForwardingAudioSink(sink) {
    private val failed = java.util.concurrent.ConcurrentHashMap.newKeySet<Int>()

    fun giveUpOn(encoding: Int): Boolean = encoding in ENCODING_NAMES && failed.add(encoding)

    private fun refuses(format: Format): Boolean {
        val encoding = encodingOf(format)
        return encoding in orders.refuse || encoding in failed
    }

    override fun supportsFormat(format: Format): Boolean = !refuses(format) && super.supportsFormat(format)

    override fun getFormatSupport(format: Format): Int =
        if (refuses(format)) AudioSink.SINK_FORMAT_UNSUPPORTED else super.getFormatSupport(format)
}

internal class OrderedRenderersFactory(context: Context, private val orders: AudioOrders) :
    DefaultRenderersFactory(context) {
    var sink: OrderedAudioSink? = null
        private set

    override fun buildAudioSink(
        context: Context,
        enableFloatOutput: Boolean,
        enableAudioTrackPlaybackParams: Boolean,
    ): AudioSink {
        val builder = if (orders.force.isEmpty()) {
            DefaultAudioSink.Builder(context)
        } else {
            val read = AudioCapabilities.getCapabilities(context)
            val encodings = ENCODING_NAMES.keys.filter { read.supportsEncoding(it) } + orders.force + C.ENCODING_PCM_16BIT
            @Suppress("DEPRECATION")
            DefaultAudioSink.Builder()
                .setAudioCapabilities(AudioCapabilities(encodings.distinct().toIntArray(), orders.maxChannels))
        }
        val inner = builder
            .setEnableFloatOutput(enableFloatOutput)
            .setEnableAudioTrackPlaybackParams(enableAudioTrackPlaybackParams)
            .build()
        return OrderedAudioSink(inner, orders).also { sink = it }
    }
}

internal fun openedPayload(config: AudioSink.AudioTrackConfig, format: Format?): String {
    val pcm = if (Util.isEncodingLinearPcm(config.encoding)) "1" else "0"
    val name = ENCODING_NAMES[config.encoding] ?: config.encoding.toString()
    return "$name\t$pcm\t${config.sampleRate}\t${Integer.bitCount(config.channelConfig)}\t${format?.sampleMimeType.orEmpty()}"
}
