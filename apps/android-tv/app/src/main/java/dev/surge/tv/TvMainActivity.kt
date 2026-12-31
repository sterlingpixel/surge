package dev.surge.tv

import android.app.Activity
import android.content.Context
import android.content.Intent
import android.media.MediaCodec
import android.media.MediaFormat
import android.net.wifi.WifiManager
import android.os.Build
import android.os.Bundle
import android.os.Environment
import android.view.KeyEvent
import android.view.SurfaceHolder
import android.view.SurfaceView
import android.view.WindowManager
import androidx.activity.ComponentActivity
import androidx.activity.compose.setContent
import androidx.compose.foundation.layout.*
import androidx.compose.material3.*
import androidx.compose.runtime.*
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.focus.FocusRequester
import androidx.compose.ui.focus.focusRequester
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import androidx.media3.common.MediaItem
import androidx.media3.exoplayer.ExoPlayer
import androidx.media3.ui.PlayerView
import dev.surge.app.Native
import dev.surge.app.SurgeListener
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import org.json.JSONObject
import java.io.File
import java.nio.ByteBuffer
import java.util.concurrent.ConcurrentHashMap

data class TvOffer(
    val request: Long,
    val fromName: String,
    val files: Int,
    val totalBytes: Long,
    val pairingCode: String,
    val trusted: Boolean,
)

object TvEngine : SurgeListener {
    @Volatile var handle: Long = 0L
        private set

    private var appCtx: Context? = null
    private var multicastLock: WifiManager.MulticastLock? = null
    val frameSinks = ConcurrentHashMap<Long, (ByteBuffer, Long, Boolean, Boolean) -> Unit>()
    val csdCache = ConcurrentHashMap<Long, ByteArray>()

    private val _tvName = MutableStateFlow(Build.MODEL ?: "Living Room TV")
    val tvName: StateFlow<String> = _tvName

    private val _tvId = MutableStateFlow("")
    val tvId: StateFlow<String> = _tvId

    private val _status = MutableStateFlow("Waiting for casts or file transfers…")
    val status: StateFlow<String> = _status

    private val _offer = MutableStateFlow<TvOffer?>(null)
    val offer: StateFlow<TvOffer?> = _offer

    @Synchronized
    fun ensureStarted(context: Context) {
        if (handle != 0L) return
        val ctx = context.applicationContext
        appCtx = ctx
        val wifi = ctx.getSystemService(Context.WIFI_SERVICE) as? WifiManager
        multicastLock = wifi?.createMulticastLock("surge-tv")?.apply {
            setReferenceCounted(false)
            acquire()
        }

        val cfgDir = File(ctx.filesDir, "surge").apply { mkdirs() }
        val dlDir = File(
            Environment.getExternalStoragePublicDirectory(Environment.DIRECTORY_DOWNLOADS),
            "Surge",
        ).let { d -> if (d.mkdirs() || d.exists()) d else File(ctx.getExternalFilesDir(null), "Surge").apply { mkdirs() } }

        val name = "${Build.MODEL ?: "Android"} TV".trim()
        _tvName.value = name
        val cfg = JSONObject()
            .put("name", name)
            .put("port", 47800)
            .put("config_dir", cfgDir.absolutePath)
            .put("download_dir", dlDir.absolutePath)
            .put("untrusted", "ask")
            .toString()

        val h = Native.start(cfg, this)
        check(h != 0L) { "Surge TV start failed: ${Native.lastError()}" }
        handle = h
        Native.info(h)?.let { _tvId.value = JSONObject(it).optString("id") }
    }

    fun respond(request: Long, accept: Boolean) {
        if (handle != 0L) Native.respond(handle, request, accept)
        _offer.value = null
    }

    fun control(session: Long, json: String) {
        if (handle != 0L) Native.control(handle, session, json)
    }

    override fun onEvent(json: String) {
        val ev = runCatching { JSONObject(json) }.getOrNull() ?: return
        when (ev.optString("type")) {
            "incoming_offer" -> {
                _offer.value = TvOffer(
                    request = ev.getLong("request"),
                    fromName = ev.optString("from_name"),
                    files = ev.optInt("files"),
                    totalBytes = ev.optLong("total_bytes"),
                    pairingCode = ev.optString("pairing_code"),
                    trusted = ev.optBoolean("trusted"),
                )
            }
            "transfer_progress" -> {
                val mb = ev.optLong("done") / (1024 * 1024)
                val total = ev.optLong("total") / (1024 * 1024)
                _status.value = "Receiving files: $mb / $total MB"
            }
            "transfer_done" -> {
                val mbps = ev.optDouble("mbps")
                _status.value = "Saved ${ev.optInt("files")} file(s) at %.1f MB/s".format(mbps)
            }
            "media_session" -> {
                appCtx?.startActivity(
                    Intent(appCtx, TvCastPlayerActivity::class.java).apply {
                        addFlags(Intent.FLAG_ACTIVITY_NEW_TASK)
                        putExtra("mode", "media")
                        putExtra("session", ev.getLong("session"))
                        putExtra("url", ev.getString("url"))
                    },
                )
            }
            "screen_session" -> {
                appCtx?.startActivity(
                    Intent(appCtx, TvCastPlayerActivity::class.java).apply {
                        addFlags(Intent.FLAG_ACTIVITY_NEW_TASK)
                        putExtra("mode", "screen")
                        putExtra("session", ev.getLong("session"))
                        putExtra("codec", ev.optString("codec", "h264"))
                        putExtra("width", ev.optInt("width", 1920))
                        putExtra("height", ev.optInt("height", 1080))
                        putExtra("controllable", ev.optBoolean("controllable", false))
                    },
                )
            }
            "session_ended" -> {
                val s = ev.optLong("session")
                frameSinks.remove(s)
                csdCache.remove(s)
            }
        }
    }

    override fun onFrame(session: Long, buf: ByteBuffer, ptsUs: Long, keyframe: Boolean, config: Boolean) {
        if (config) {
            val copy = ByteArray(buf.remaining())
            buf.duplicate().get(copy)
            csdCache[session] = copy
        }
        frameSinks[session]?.invoke(buf, ptsUs, keyframe, config)
    }
}

class TvMainActivity : ComponentActivity() {
    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        window.addFlags(WindowManager.LayoutParams.FLAG_KEEP_SCREEN_ON)
        TvEngine.ensureStarted(this)

        setContent {
            MaterialTheme(colorScheme = darkColorScheme()) {
                val name by TvEngine.tvName.collectAsState()
                val id by TvEngine.tvId.collectAsState()
                val status by TvEngine.status.collectAsState()
                val offer by TvEngine.offer.collectAsState()
                val acceptFocus = remember { FocusRequester() }

                Surface(modifier = Modifier.fillMaxSize()) {
                    Box(modifier = Modifier.fillMaxSize().padding(56.dp)) {
                        Column(
                            modifier = Modifier.align(Alignment.CenterStart),
                            verticalArrangement = Arrangement.spacedBy(16.dp),
                        ) {
                            Text("Surge TV", fontSize = 44.sp, fontWeight = FontWeight.Bold)
                            Text(
                                "Visible on Wi-Fi / Ethernet as \"$name\" (${id.take(8)})",
                                fontSize = 22.sp,
                                fontFamily = FontFamily.Monospace,
                            )
                            Text(status, fontSize = 20.sp, color = MaterialTheme.colorScheme.secondary)
                        }

                        offer?.let { inc ->
                            LaunchedEffect(inc.request) { acceptFocus.requestFocus() }
                            Card(
                                modifier = Modifier.align(Alignment.Center).widthIn(max = 560.dp),
                            ) {
                                Column(
                                    modifier = Modifier.padding(32.dp),
                                    verticalArrangement = Arrangement.spacedBy(18.dp),
                                ) {
                                    Text("Incoming from ${inc.fromName}", fontSize = 28.sp, fontWeight = FontWeight.Bold)
                                    Text("${inc.files} file(s) · ${inc.totalBytes / (1024 * 1024)} MB", fontSize = 20.sp)
                                    if (!inc.trusted) {
                                        Text(
                                            inc.pairingCode.chunked(3).joinToString(" "),
                                            fontSize = 48.sp,
                                            fontFamily = FontFamily.Monospace,
                                            fontWeight = FontWeight.Bold,
                                        )
                                    }
                                    Row(horizontalArrangement = Arrangement.spacedBy(16.dp)) {
                                        Button(
                                            onClick = { TvEngine.respond(inc.request, true) },
                                            modifier = Modifier.focusRequester(acceptFocus),
                                        ) { Text(if (inc.trusted) "Accept" else "Accept & Pair") }
                                        OutlinedButton(
                                            onClick = { TvEngine.respond(inc.request, false) },
                                        ) { Text("Decline") }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    }
}

/**
 * Unified 10-foot fullscreen receiver for both original-quality media casts
 * (ExoPlayer + D-pad 10s seek) and low-latency screen mirrors (MediaCodec +
 * D-pad remote control back to source).
 */
class TvCastPlayerActivity : Activity(), SurfaceHolder.Callback {
    private var mode = "media"
    private var session = 0L
    private var controllable = false
    private var player: ExoPlayer? = null
    private var decoder: MediaCodec? = null

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        window.addFlags(WindowManager.LayoutParams.FLAG_KEEP_SCREEN_ON)
        mode = intent.getStringExtra("mode") ?: "media"
        session = intent.getLongExtra("session", 0L)
        controllable = intent.getBooleanExtra("controllable", false)

        if (mode == "media") {
            val url = intent.getStringExtra("url") ?: run { finish(); return }
            val pv = PlayerView(this)
            setContentView(pv)
            player = ExoPlayer.Builder(this).build().also { exo ->
                pv.player = exo
                exo.setMediaItem(MediaItem.fromUri(url))
                exo.prepare()
                exo.playWhenReady = true
            }
        } else {
            val sv = SurfaceView(this).apply { holder.addCallback(this@TvCastPlayerActivity) }
            setContentView(sv)
        }
    }

    override fun surfaceCreated(holder: SurfaceHolder) {
        val codecName = intent.getStringExtra("codec") ?: "h264"
        val w = intent.getIntExtra("width", 1920)
        val h = intent.getIntExtra("height", 1080)
        val mime = when (codecName) {
            "h265", "hevc" -> MediaFormat.MIMETYPE_VIDEO_HEVC
            "av1" -> "video/av01"
            else -> MediaFormat.MIMETYPE_VIDEO_AVC
        }
        val fmt = MediaFormat.createVideoFormat(mime, w, h).apply {
            setInteger(MediaFormat.KEY_PRIORITY, 0)
            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) {
                setInteger(MediaFormat.KEY_LOW_LATENCY, 1)
            }
        }
        val dec = MediaCodec.createDecoderByType(mime)
        dec.configure(fmt, holder.surface, null, 0)
        dec.start()
        decoder = dec

        val info = MediaCodec.BufferInfo()
        val sink: (ByteBuffer, Long, Boolean, Boolean) -> Unit = { buf, ptsUs, key, cfg ->
            synchronized(this) {
                val d = decoder
                if (d != null) {
                    val idx = d.dequeueInputBuffer(8_000L)
                    if (idx >= 0) {
                        val inBuf = d.getInputBuffer(idx)
                        val len = buf.remaining()
                        inBuf?.clear()
                        inBuf?.put(buf)
                        var flags = 0
                        if (cfg) flags = flags or MediaCodec.BUFFER_FLAG_CODEC_CONFIG
                        if (key) flags = flags or MediaCodec.BUFFER_FLAG_KEY_FRAME
                        d.queueInputBuffer(idx, 0, len, ptsUs, flags)
                    }
                    while (true) {
                        val out = d.dequeueOutputBuffer(info, 0L)
                        if (out >= 0) d.releaseOutputBuffer(out, true) else break
                    }
                }
            }
        }
        TvEngine.frameSinks[session] = sink
        TvEngine.csdCache[session]?.let { csd ->
            sink(ByteBuffer.allocateDirect(csd.size).apply { put(csd); flip() }, 0L, false, true)
        }
        TvEngine.control(session, "\"keyframe\"")
    }

    override fun surfaceChanged(holder: SurfaceHolder, format: Int, width: Int, height: Int) = Unit

    override fun surfaceDestroyed(holder: SurfaceHolder) {
        TvEngine.frameSinks.remove(session)
        synchronized(this) {
            runCatching { decoder?.stop() }
            runCatching { decoder?.release() }
            decoder = null
        }
    }

    override fun onKeyDown(keyCode: Int, event: KeyEvent?): Boolean {
        if (mode == "media") {
            val exo = player ?: return super.onKeyDown(keyCode, event)
            when (keyCode) {
                KeyEvent.KEYCODE_DPAD_RIGHT, KeyEvent.KEYCODE_MEDIA_FAST_FORWARD -> {
                    exo.seekTo((exo.currentPosition + 10_000L).coerceAtMost(exo.duration.coerceAtLeast(0L)))
                    return true
                }
                KeyEvent.KEYCODE_DPAD_LEFT, KeyEvent.KEYCODE_MEDIA_REWIND -> {
                    exo.seekTo((exo.currentPosition - 10_000L).coerceAtLeast(0L))
                    return true
                }
                KeyEvent.KEYCODE_DPAD_CENTER, KeyEvent.KEYCODE_MEDIA_PLAY_PAUSE -> {
                    exo.playWhenReady = !exo.playWhenReady
                    return true
                }
            }
        } else if (controllable) {
            val nav = when (keyCode) {
                KeyEvent.KEYCODE_MEDIA_PLAY_PAUSE -> "PlayPause"
                KeyEvent.KEYCODE_HOME -> "Home"
                else -> null
            }
            if (nav != null) {
                TvEngine.control(session, JSONObject().put("Nav", nav).toString())
                return true
            }
            when (keyCode) {
                KeyEvent.KEYCODE_DPAD_UP,
                KeyEvent.KEYCODE_DPAD_DOWN,
                KeyEvent.KEYCODE_DPAD_LEFT,
                KeyEvent.KEYCODE_DPAD_RIGHT,
                KeyEvent.KEYCODE_DPAD_CENTER -> {
                    val key = JSONObject().put(
                        "Key",
                        JSONObject().put("code", keyCode).put("down", true).put("mods", 0),
                    )
                    TvEngine.control(session, key.toString())
                    return true
                }
            }
        }
        return super.onKeyDown(keyCode, event)
    }

    override fun onDestroy() {
        TvEngine.frameSinks.remove(session)
        player?.release()
        player = null
        if (session != 0L) TvEngine.control(session, "\"stop\"")
        super.onDestroy()
    }
}
