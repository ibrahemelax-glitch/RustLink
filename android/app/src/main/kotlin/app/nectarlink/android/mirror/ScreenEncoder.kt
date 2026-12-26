// SPDX-License-Identifier: GPL-3.0-or-later
package app.nectarlink.android.mirror

import android.content.Context
import android.hardware.display.DisplayManager
import android.hardware.display.VirtualDisplay
import android.media.MediaCodec
import android.media.MediaCodecInfo
import android.media.MediaFormat
import android.media.projection.MediaProjection
import android.os.Build
import android.os.Bundle
import android.os.Handler
import android.os.Looper
import android.os.SystemClock
import android.util.Log
import android.view.Display
import android.view.Surface
import android.view.WindowManager
import app.nectarlink.core.MirrorSendResult
import app.nectarlink.core.MirrorStream
import app.nectarlink.core.VideoPacketKind
import app.nectarlink.core.mirrorConfigCodec
import kotlin.math.max
import kotlin.math.min

/**
 * The screen as H.264 / H.265 / AV1 for a PC (docs/protocol/mirror.md): the projection
 * draws into the hardware encoder's input surface, and each encoded
 * picture goes straight to the stream. When the network is behind, the
 * stream drops pictures and this asks the encoder for a keyframe. Turning
 * the phone restarts the encoder at the new size.
 */
internal class ScreenEncoder(
    context: Context,
    private val projection: MediaProjection,
    private val stream: MirrorStream,
    private val maxSize: Int,
    private val fps: Int,
    private val bitrate: Int,
    preferredCodec: String = "h264",
    private val onEnded: () -> Unit,
) {
    private val context = context.applicationContext
    private val displays = context.getSystemService(DisplayManager::class.java)
    private val main = Handler(Looper.getMainLooper())
    private val codecName = selectCodec(preferredCodec)

    @Volatile private var running = true
    @Volatile private var keyframeWanted = false
    @Volatile private var resizeWanted = false
    @Volatile private var size: Size = screenSize()
    @Volatile private var currentBitrate: Int = bitrate.coerceAtLeast(1)

    private data class Size(val width: Int, val height: Int, val dpi: Int)

    private data class Encoder(val name: String, val codec: MediaCodec, val surface: Surface)

    private val rotation = object : DisplayManager.DisplayListener {
        override fun onDisplayChanged(displayId: Int) {
            if (displayId != Display.DEFAULT_DISPLAY) return
            val now = screenSize()
            if (now.width != size.width || now.height != size.height) resizeWanted = true
        }
        override fun onDisplayAdded(displayId: Int) {}
        override fun onDisplayRemoved(displayId: Int) {}
    }

    fun start() {
        displays.registerDisplayListener(rotation, main)
        Thread(::run, "screen-encoder").start()
    }

    /** Stops (the encoder thread ends and calls `onEnded`). */
    fun stop() {
        running = false
    }

    /** The PC needs a fresh start. */
    fun requestKeyframe() {
        keyframeWanted = true
    }

    private fun run() {
        var display: VirtualDisplay? = null
        try {
            while (running) {
                size = screenSize()
                resizeWanted = false
                val active = encoder(size)
                try {
                    val current = display
                    if (current == null) {
                        display = projection.createVirtualDisplay(
                            "Nectarlink", size.width, size.height, size.dpi,
                            DisplayManager.VIRTUAL_DISPLAY_FLAG_AUTO_MIRROR, active.surface, null, null,
                        )
                    } else {
                        current.resize(size.width, size.height, size.dpi)
                        current.surface = active.surface
                    }
                    val closed = stream.send(
                        VideoPacketKind.CONFIG,
                        0u,
                        mirrorConfigCodec(active.name, size.width.toUInt(), size.height.toUInt(), 0u),
                    ) == MirrorSendResult.CLOSED || drain(active.codec)
                    if (closed) break
                } finally {
                    runCatching { display?.surface = null }
                    runCatching { active.codec.stop() }
                    runCatching { active.codec.release() }
                    active.surface.release()
                }
            }
        } catch (e: Exception) {
            Log.w(TAG, "screen sharing failed", e)
        } finally {
            running = false
            main.post { displays.unregisterDisplayListener(rotation) }
            display?.release()
            stream.end()
            onEnded()
        }
    }

    /** Sends what the encoder makes until the size changes (false) or it's over (true). */
    private fun drain(codec: MediaCodec): Boolean {
        val info = MediaCodec.BufferInfo()
        // The parameter sets, sent again with each keyframe so the PC can
        // start from any of them.
        var parameters = ByteArray(0)
        val maxBitrate = bitrate.coerceAtLeast(1)
        val minBitrate = MIN_BITRATE.coerceAtMost(maxBitrate)
        var lastKeyframeReqAt = 0L
        var lastDropAt = SystemClock.elapsedRealtime()
        var lastStatsAt = lastDropAt
        var sentFrames = 0
        var keyFrames = 0
        var dropEvents = 0
        var lastMeasuredBps = 0L
        while (running && !resizeWanted) {
            val now = SystemClock.elapsedRealtime()
            val measured = stream.linkRate().toLong()
            if (measured > 0L) {
                lastMeasuredBps = measured
                lastDropAt = now
                val target = ((measured * 3L) / 4L).coerceIn(minBitrate.toLong(), maxBitrate.toLong()).toInt()
                if (target < currentBitrate) {
                    applyBitrate(codec, target, "adapt-down measured=${measured / 1000}kbps")
                }
            } else if (currentBitrate < maxBitrate && now - lastDropAt >= RECOVERY_INTERVAL_MS) {
                lastDropAt = now
                val raised = ((currentBitrate.toLong() * 115L) / 100L).coerceAtMost(maxBitrate.toLong()).toInt()
                if (raised > currentBitrate) {
                    applyBitrate(codec, raised, "ramp-up")
                }
            }
            if (keyframeWanted && (lastKeyframeReqAt == 0L || now - lastKeyframeReqAt >= KEYFRAME_MIN_GAP_MS)) {
                keyframeWanted = false
                lastKeyframeReqAt = now
                runCatching {
                    codec.setParameters(Bundle().apply { putInt(MediaCodec.PARAMETER_KEY_REQUEST_SYNC_FRAME, 0) })
                }.onFailure { Log.w(TAG, "sync frame request failed", it) }
            }
            if (now - lastStatsAt >= STATS_INTERVAL_MS) {
                val elapsedSec = ((now - lastStatsAt).coerceAtLeast(1L)) / 1000.0
                Log.i(
                    TAG,
                    "encoder stats sent_fps=${String.format(java.util.Locale.US, "%.1f", sentFrames / elapsedSec)} keys=$keyFrames drops=$dropEvents bitrate_kbps=${currentBitrate / 1000} link_kbps=${lastMeasuredBps / 1000}",
                )
                lastStatsAt = now
                sentFrames = 0
                keyFrames = 0
                dropEvents = 0
                lastMeasuredBps = 0L
            }
            val index = codec.dequeueOutputBuffer(info, WAIT_US)
            if (index < 0) continue
            val bytes = ByteArray(info.size)
            codec.getOutputBuffer(index)?.let { buffer ->
                buffer.position(info.offset)
                buffer.get(bytes)
            }
            codec.releaseOutputBuffer(index, false)
            if (info.flags and MediaCodec.BUFFER_FLAG_END_OF_STREAM != 0) return true
            if (info.flags and MediaCodec.BUFFER_FLAG_CODEC_CONFIG != 0) {
                parameters = bytes
                continue
            }
            if (bytes.isEmpty()) continue
            val key = info.flags and MediaCodec.BUFFER_FLAG_KEY_FRAME != 0
            val result = stream.send(
                if (key) VideoPacketKind.KEYFRAME else VideoPacketKind.FRAME,
                info.presentationTimeUs.toULong(),
                if (key) parameters + bytes else bytes,
            )
            when (result) {
                // A video stream never drops without asking for a keyframe.
                MirrorSendResult.NEED_KEYFRAME, MirrorSendResult.DROPPED -> {
                    dropEvents++
                    keyframeWanted = true
                }
                MirrorSendResult.CLOSED -> return true
                MirrorSendResult.QUEUED -> {
                    sentFrames++
                    if (key) keyFrames++
                }
            }
        }
        return !running
    }

    private fun applyBitrate(codec: MediaCodec, target: Int, reason: String) {
        currentBitrate = target
        runCatching {
            codec.setParameters(Bundle().apply { putInt(MediaCodec.PARAMETER_KEY_VIDEO_BITRATE, target) })
            Log.i(TAG, "bitrate -> ${target / 1000}kbps ($reason)")
        }.onFailure {
            Log.w(TAG, "bitrate update failed", it)
        }
    }

    private fun createEncoder(name: String, size: Size): Encoder {
        val mime = mimeForCodec(name)
        val format = MediaFormat.createVideoFormat(mime, size.width, size.height).apply {
            setInteger(MediaFormat.KEY_COLOR_FORMAT, MediaCodecInfo.CodecCapabilities.COLOR_FormatSurface)
            setInteger(MediaFormat.KEY_BIT_RATE, currentBitrate)
            setInteger(MediaFormat.KEY_FRAME_RATE, fps)
            // Keyframes on demand + moderate periodic interval so Wi-Fi isn't hit with huge IDR spikes.
            setInteger(MediaFormat.KEY_I_FRAME_INTERVAL, 5)
            // A still screen still sends now and then, so the PC isn't stale.
            setLong(MediaFormat.KEY_REPEAT_PREVIOUS_FRAME_AFTER, 100_000)
            // Real time, no reordering.
            setInteger(MediaFormat.KEY_PRIORITY, 0)
            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q) setInteger(MediaFormat.KEY_MAX_B_FRAMES, 0)
            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) setInteger(MediaFormat.KEY_LATENCY, 1)
            // What the PC assumes when it turns the picture into RGB.
            setInteger(MediaFormat.KEY_COLOR_STANDARD, MediaFormat.COLOR_STANDARD_BT709)
            setInteger(MediaFormat.KEY_COLOR_RANGE, MediaFormat.COLOR_RANGE_LIMITED)
            setInteger(MediaFormat.KEY_COLOR_TRANSFER, MediaFormat.COLOR_TRANSFER_SDR_VIDEO)
        }
        val codec = MediaCodec.createEncoderByType(mime)
        var surface: Surface? = null
        try {
            codec.configure(format, null, null, MediaCodec.CONFIGURE_FLAG_ENCODE)
            surface = codec.createInputSurface()
            codec.start()
            return Encoder(name, codec, surface)
        } catch (error: Exception) {
            runCatching { surface?.release() }
            runCatching { codec.release() }
            throw error
        }
    }

    private fun encoder(size: Size): Encoder {
        if (codecName != "h264") {
            try {
                return createEncoder(codecName, size)
            } catch (error: Exception) {
                Log.i(TAG, "$codecName screen encoder unavailable; using H.264", error)
            }
        }
        return createEncoder("h264", size)
    }

    /** The screen's size scaled to fit `maxSize`, in multiples of 16 (what encoders like). */
    private fun screenSize(): Size {
        val (w, h, dpi) = computeScreenSize(context, maxSize)
        return Size(w, h, dpi)
    }

    companion object {
        private const val TAG = "ScreenEncoder"
        private const val WAIT_US = 50_000L
        private const val MIN_BITRATE = 750_000
        private const val KEYFRAME_MIN_GAP_MS = 1_000L
        private const val RECOVERY_INTERVAL_MS = 6_000L
        private const val STATS_INTERVAL_MS = 5_000L
        private val hevcDecoderSupported by lazy(LazyThreadSafetyMode.PUBLICATION) {
            runCatching {
                android.media.MediaCodecList(android.media.MediaCodecList.REGULAR_CODECS)
                    .codecInfos
                    .any { info ->
                        !info.isEncoder && info.supportedTypes.any {
                            it.equals(MediaFormat.MIMETYPE_VIDEO_HEVC, ignoreCase = true)
                        }
                    }
            }.getOrDefault(false)
        }

        fun mimeForCodec(name: String): String = when (name.lowercase()) {
            "h265", "hevc" -> MediaFormat.MIMETYPE_VIDEO_HEVC
            "av1" -> if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q) "video/av01" else MediaFormat.MIMETYPE_VIDEO_AVC
            else -> MediaFormat.MIMETYPE_VIDEO_AVC
        }

        fun selectCodec(preferred: String = "h264"): String {
            val want = preferred.lowercase()
            if (want != "h265" && want != "av1") return "h264"
            val mime = mimeForCodec(want)
            val supported = runCatching {
                android.media.MediaCodecList(android.media.MediaCodecList.REGULAR_CODECS)
                    .codecInfos
                    .any { info ->
                        info.isEncoder && info.supportedTypes.any { it.equals(mime, ignoreCase = true) }
                    }
            }.getOrDefault(false)
            return if (supported) want else "h264"
        }

        fun supportsHevcDecoder(): Boolean = hevcDecoderSupported

        fun computeScreenSize(context: Context, maxSize: Int): Triple<Int, Int, Int> {
            val windows = context.getSystemService(WindowManager::class.java)
            val (w, h) = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) {
                windows.maximumWindowMetrics.bounds.let { it.width() to it.height() }
            } else {
                val metrics = android.util.DisplayMetrics()
                @Suppress("DEPRECATION")
                windows.defaultDisplay.getRealMetrics(metrics)
                metrics.widthPixels to metrics.heightPixels
            }
            val scale = min(1.0, maxSize.toDouble() / max(w, h))
            fun fit(v: Int) = max(16, ((v * scale) / 16).toInt() * 16)
            return Triple(fit(w), fit(h), context.resources.displayMetrics.densityDpi)
        }
    }
}
