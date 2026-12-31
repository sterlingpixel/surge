package dev.surge.app

import android.app.Activity
import android.media.MediaCodec
import android.media.MediaFormat
import android.os.Build
import android.os.Bundle
import android.view.MotionEvent
import android.view.SurfaceHolder
import android.view.SurfaceView
import android.view.WindowInsets
import android.view.WindowInsetsController
import android.widget.FrameLayout
import androidx.media3.common.MediaItem
import androidx.media3.exoplayer.ExoPlayer
import androidx.media3.ui.PlayerView
import org.json.JSONObject

/**
 * Plays an incoming original-quality media cast via Surge's local HTTP Range
 * server (`127.0.0.1:<port>/media`) with ExoPlayer — instant seek, zero transcode.
 */
class MediaPlayerActivity : Activity() {
    private var player: ExoPlayer? = null
    private var session: Long = 0L

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        enterImmersiveFullscreen()

        session = intent.getLongExtra("session", 0L)
        val url = intent.getStringExtra("url") ?: run {
            finish()
            return
        }

        val playerView = PlayerView(this)
        setContentView(playerView)

        player = ExoPlayer.Builder(this).build().also { exo ->
            playerView.player = exo
            exo.setMediaItem(MediaItem.fromUri(url))
            exo.prepare()
            exo.playWhenReady = true
        }
    }

    override fun onDestroy() {
        player?.release()
        player = null
        if (session != 0L) SurgeEngine.control(session, "\"stop\"")
        super.onDestroy()
    }
}

/**
 * Hardware low-latency MediaCodec SurfaceView viewer for incoming screen mirrors,
 * forwarding multi-touch gestures back to controllable sources.
 */
class MirrorViewerActivity : Activity(), SurfaceHolder.Callback {
    private var session: Long = 0L
    private var decoder: MediaCodec? = null
    private var controllable: Boolean = false

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        enterImmersiveFullscreen()

        session = intent.getLongExtra("session", 0L)
        val info = SurgeEngine.screenSessions.value[session]
        if (info == null) {
            finish()
            return
        }
        controllable = info.controllable

        val surfaceView = SurfaceView(this).apply {
            holder.addCallback(this@MirrorViewerActivity)
            if (controllable) {
                setOnTouchListener { v, ev ->
                    forwardTouch(v.width, v.height, ev)
                    true
                }
            }
        }
        setContentView(FrameLayout(this).apply { addView(surfaceView) })
    }

    override fun surfaceCreated(holder: SurfaceHolder) {
        val info = SurgeEngine.screenSessions.value[session] ?: return
        val mime = when (info.codec) {
            "h265", "hevc" -> MediaFormat.MIMETYPE_VIDEO_HEVC
            "av1" -> "video/av01"
            else -> MediaFormat.MIMETYPE_VIDEO_AVC
        }
        val fmt = MediaFormat.createVideoFormat(mime, info.width, info.height).apply {
            setInteger(MediaFormat.KEY_PRIORITY, 0)
            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) {
                setInteger(MediaFormat.KEY_LOW_LATENCY, 1)
            }
        }
        val dec = MediaCodec.createDecoderByType(mime)
        dec.configure(fmt, holder.surface, null, 0)
        dec.start()
        decoder = dec

        val bufInfo = MediaCodec.BufferInfo()
        SurgeEngine.attachFrameSink(session) { data, ptsUs, keyframe, config ->
            synchronized(this) {
                val active = decoder ?: return@attachFrameSink
                val inIdx = active.dequeueInputBuffer(8_000L)
                if (inIdx >= 0) {
                    val inBuf = active.getInputBuffer(inIdx)
                    val len = data.remaining()
                    inBuf?.clear()
                    inBuf?.put(data)
                    var flags = 0
                    if (config) flags = flags or MediaCodec.BUFFER_FLAG_CODEC_CONFIG
                    if (keyframe) flags = flags or MediaCodec.BUFFER_FLAG_KEY_FRAME
                    active.queueInputBuffer(inIdx, 0, len, ptsUs, flags)
                }
                while (true) {
                    val outIdx = active.dequeueOutputBuffer(bufInfo, 0L)
                    if (outIdx >= 0) {
                        active.releaseOutputBuffer(outIdx, true)
                    } else {
                        break
                    }
                }
            }
        }
        SurgeEngine.control(session, "\"keyframe\"")
    }

    override fun surfaceChanged(holder: SurfaceHolder, format: Int, width: Int, height: Int) = Unit

    override fun surfaceDestroyed(holder: SurfaceHolder) {
        SurgeEngine.detachFrameSink(session)
        synchronized(this) {
            runCatching { decoder?.stop() }
            runCatching { decoder?.release() }
            decoder = null
        }
    }

    override fun onDestroy() {
        SurgeEngine.detachFrameSink(session)
        if (session != 0L) SurgeEngine.control(session, "\"stop\"")
        super.onDestroy()
    }

    private fun forwardTouch(w: Int, h: Int, ev: MotionEvent) {
        if (w <= 0 || h <= 0) return
        val idx = ev.actionIndex
        val action = when (ev.actionMasked) {
            MotionEvent.ACTION_DOWN, MotionEvent.ACTION_POINTER_DOWN -> "Down"
            MotionEvent.ACTION_MOVE -> "Move"
            MotionEvent.ACTION_UP, MotionEvent.ACTION_POINTER_UP, MotionEvent.ACTION_CANCEL -> "Up"
            else -> return
        }
        if (action == "Move") {
            for (i in 0 until ev.pointerCount) {
                emitTouch("Move", ev.getPointerId(i), ev.getX(i) / w, ev.getY(i) / h)
            }
        } else {
            emitTouch(action, ev.getPointerId(idx), ev.getX(idx) / w, ev.getY(idx) / h)
        }
    }

    private fun emitTouch(action: String, pointer: Int, x: Float, y: Float) {
        val msg = JSONObject().put(
            "Touch",
            JSONObject()
                .put("action", action)
                .put("pointer", pointer.coerceIn(0, 15))
                .put("x", x.coerceIn(0f, 1f))
                .put("y", y.coerceIn(0f, 1f)),
        )
        SurgeEngine.control(session, msg.toString())
    }
}

private fun Activity.enterImmersiveFullscreen() {
    if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) {
        window.insetsController?.let { c ->
            c.hide(WindowInsets.Type.statusBars() or WindowInsets.Type.navigationBars())
            c.systemBarsBehavior = WindowInsetsController.BEHAVIOR_SHOW_TRANSIENT_BARS_BY_SWIPE
        }
    }
}
