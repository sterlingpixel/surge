package dev.surge.app

import android.app.Activity
import android.app.Notification
import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.PendingIntent
import android.app.Service
import android.content.Context
import android.content.Intent
import android.hardware.display.DisplayManager
import android.hardware.display.VirtualDisplay
import android.media.MediaCodec
import android.media.MediaCodecInfo
import android.media.MediaFormat
import android.media.projection.MediaProjection
import android.media.projection.MediaProjectionManager
import android.os.Build
import android.os.Bundle
import android.os.IBinder
import android.util.DisplayMetrics
import android.view.Surface
import android.view.WindowManager
import org.json.JSONObject
import kotlin.concurrent.thread

/**
 * Low-latency whole-phone screen capture:
 * MediaProjection -> VirtualDisplay -> hardware MediaCodec Surface encoder
 * -> zero-copy direct ByteBuffer -> Native.screenPush (QUIC).
 */
class ScreenCaptureService : Service(), InputListener {
    @Volatile private var running = false
    @Volatile private var screenHandle: Long = 0L
    private var projection: MediaProjection? = null
    private var virtualDisplay: VirtualDisplay? = null
    private var codec: MediaCodec? = null
    private var inputSurface: Surface? = null
    private var encodeWidth = 1080
    private var encodeHeight = 2400
    private var displayWidth = 1080
    private var displayHeight = 2400

    override fun onStartCommand(intent: Intent?, flags: Int, startId: Int): Int {
        if (intent?.action == ACTION_STOP) {
            teardown()
            stopForeground(STOP_FOREGROUND_REMOVE)
            stopSelf()
            return START_NOT_STICKY
        }

        val target = intent?.getStringExtra(EXTRA_TARGET) ?: return START_NOT_STICKY
        val resultCode = intent.getIntExtra(EXTRA_RESULT_CODE, Activity.RESULT_CANCELED)
        val resultData: Intent = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU) {
            intent.getParcelableExtra(EXTRA_RESULT_DATA, Intent::class.java)
        } else {
            @Suppress("DEPRECATION")
            intent.getParcelableExtra(EXTRA_RESULT_DATA)
        } ?: return START_NOT_STICKY

        startForegroundNotification(target)
        SurgeEngine.ensureStarted(this)

        val mpm = getSystemService(Context.MEDIA_PROJECTION_SERVICE) as MediaProjectionManager
        val mp = mpm.getMediaProjection(resultCode, resultData) ?: return START_NOT_STICKY
        projection = mp

        val wm = getSystemService(Context.WINDOW_SERVICE) as WindowManager
        val metrics = DisplayMetrics()
        @Suppress("DEPRECATION")
        wm.defaultDisplay.getRealMetrics(metrics)
        displayWidth = metrics.widthPixels
        displayHeight = metrics.heightPixels
        // Align to 16 px macroblocks while keeping native aspect ratio.
        val scale = minOf(1f, 1920f / maxOf(displayWidth, displayHeight))
        encodeWidth = ((displayWidth * scale).toInt() / 16 * 16).coerceAtLeast(320)
        encodeHeight = ((displayHeight * scale).toInt() / 16 * 16).coerceAtLeast(320)
        val dpi = metrics.densityDpi

        running = true
        thread(name = "surge-screen-enc", isDaemon = true) {
            runEncoderLoop(mp, target, dpi)
        }
        return START_NOT_STICKY
    }

    private fun runEncoderLoop(mp: MediaProjection, target: String, dpi: Int) {
        val h = SurgeEngine.handle
        if (h == 0L) return
        val controllable = RemoteInputAccessibilityService.instance != null
        val params = JSONObject()
            .put("width", encodeWidth)
            .put("height", encodeHeight)
            .put("fps", 60)
            .put("bitrate_kbps", 12_000)
            .put("codec", "h264")
            .put("controllable", controllable)
            .toString()

        val sh = Native.screenStart(h, target, params, this)
        if (sh == 0L) {
            stopSelf()
            return
        }
        screenHandle = sh

        try {
            val format = MediaFormat.createVideoFormat(MediaFormat.MIMETYPE_VIDEO_AVC, encodeWidth, encodeHeight).apply {
                setInteger(MediaFormat.KEY_COLOR_FORMAT, MediaCodecInfo.CodecCapabilities.COLOR_FormatSurface)
                setInteger(MediaFormat.KEY_BIT_RATE, 12_000_000)
                setInteger(MediaFormat.KEY_FRAME_RATE, 60)
                setInteger(MediaFormat.KEY_I_FRAME_INTERVAL, 2)
                setInteger(MediaFormat.KEY_MAX_B_FRAMES, 0)
                setInteger(MediaFormat.KEY_PRIORITY, 0) // real-time
                if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) {
                    setInteger(MediaFormat.KEY_LOW_LATENCY, 1)
                }
                // Repeat last frame after 16 ms so static screens immediately appear on new viewers.
                setLong(MediaFormat.KEY_REPEAT_PREVIOUS_FRAME_AFTER, 16_666L)
            }

            val enc = MediaCodec.createEncoderByType(MediaFormat.MIMETYPE_VIDEO_AVC)
            enc.configure(format, null, null, MediaCodec.CONFIGURE_FLAG_ENCODE)
            val surface = enc.createInputSurface()
            codec = enc
            inputSurface = surface

            mp.registerCallback(object : MediaProjection.Callback() {
                override fun onStop() {
                    running = false
                }
            }, null)

            virtualDisplay = mp.createVirtualDisplay(
                "SurgeMirror",
                encodeWidth,
                encodeHeight,
                dpi,
                DisplayManager.VIRTUAL_DISPLAY_FLAG_AUTO_MIRROR,
                surface,
                null,
                null,
            )
            enc.start()

            val info = MediaCodec.BufferInfo()
            while (running) {
                if (Native.screenTakeKeyframeRequest(sh)) {
                    requestSyncFrame(enc)
                }
                val idx = enc.dequeueOutputBuffer(info, 16_000L)
                if (idx >= 0) {
                    val outBuf = enc.getOutputBuffer(idx)
                    if (outBuf != null && info.size > 0) {
                        val isConfig = (info.flags and MediaCodec.BUFFER_FLAG_CODEC_CONFIG) != 0
                        val isKey = (info.flags and MediaCodec.BUFFER_FLAG_KEY_FRAME) != 0
                        val rc = Native.screenPush(
                            sh,
                            outBuf,
                            info.offset,
                            info.size,
                            info.presentationTimeUs,
                            isKey,
                            isConfig,
                        )
                        if (rc == 0) {
                            // Surge dropped a stale frame to keep latency near zero; emit IDR next.
                            requestSyncFrame(enc)
                        } else if (rc < 0) {
                            running = false
                        }
                    }
                    enc.releaseOutputBuffer(idx, false)
                }
            }
        } finally {
            teardown()
            stopForeground(STOP_FOREGROUND_REMOVE)
            stopSelf()
        }
    }

    override fun onInput(json: String) {
        when (json) {
            "\"keyframe\"" -> codec?.let(::requestSyncFrame)
            "\"stop\"" -> running = false
            else -> {
                if (json.startsWith("{\"Bitrate\"")) {
                    val kbps = runCatching { JSONObject(json).getInt("Bitrate") }.getOrNull() ?: return
                    codec?.setParameters(Bundle().apply {
                        putInt(MediaCodec.PARAMETER_KEY_VIDEO_BITRATE, kbps * 1000)
                    })
                } else {
                    RemoteInputAccessibilityService.instance?.handleInputJson(json, displayWidth, displayHeight)
                }
            }
        }
    }

    private fun requestSyncFrame(enc: MediaCodec) {
        enc.setParameters(Bundle().apply {
            putInt(MediaCodec.PARAMETER_KEY_REQUEST_SYNC_FRAME, 0)
        })
    }

    @Synchronized
    private fun teardown() {
        running = false
        runCatching { virtualDisplay?.release() }
        virtualDisplay = null
        runCatching { codec?.stop() }
        runCatching { codec?.release() }
        codec = null
        runCatching { inputSurface?.release() }
        inputSurface = null
        runCatching { projection?.stop() }
        projection = null
        val sh = screenHandle
        if (sh != 0L) {
            screenHandle = 0L
            Native.screenStop(sh)
        }
    }

    override fun onDestroy() {
        teardown()
        super.onDestroy()
    }

    override fun onBind(intent: Intent?): IBinder? = null

    private fun startForegroundNotification(target: String) {
        val mgr = getSystemService(NotificationManager::class.java)
        mgr.createNotificationChannel(
            NotificationChannel(CHANNEL_ID, "Surge Screen Cast", NotificationManager.IMPORTANCE_LOW),
        )
        val stopPending = PendingIntent.getService(
            this,
            1,
            Intent(this, ScreenCaptureService::class.java).setAction(ACTION_STOP),
            PendingIntent.FLAG_IMMUTABLE,
        )
        val stopIcon = android.graphics.drawable.Icon.createWithResource(this, android.R.drawable.ic_media_pause)
        val notif = Notification.Builder(this, CHANNEL_ID)
            .setContentTitle("Casting screen to $target")
            .setContentText("Tap Stop to end mirroring")
            .setSmallIcon(android.R.drawable.presence_video_online)
            .addAction(Notification.Action.Builder(stopIcon, "Stop", stopPending).build())
            .setOngoing(true)
            .build()
        startForeground(NOTIFICATION_ID, notif)
    }

    companion object {
        const val CHANNEL_ID = "surge_cast"
        const val NOTIFICATION_ID = 4781
        const val ACTION_STOP = "dev.surge.app.STOP_CAST"
        const val EXTRA_TARGET = "target"
        const val EXTRA_RESULT_CODE = "result_code"
        const val EXTRA_RESULT_DATA = "result_data"
    }
}
