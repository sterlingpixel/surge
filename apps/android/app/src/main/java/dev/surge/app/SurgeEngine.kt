package dev.surge.app

import android.content.Context
import android.content.Intent
import android.net.Uri
import android.net.wifi.WifiManager
import android.os.Build
import android.os.Environment
import android.provider.OpenableColumns
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.SupervisorJob
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.update
import kotlinx.coroutines.launch
import org.json.JSONArray
import org.json.JSONObject
import java.io.File
import java.nio.ByteBuffer
import java.util.concurrent.ConcurrentHashMap

data class PeerItem(
    val id: String,
    val name: String,
    val platform: String,
    val addrs: List<String>,
    val trusted: Boolean,
)

data class IncomingOffer(
    val request: Long,
    val fromId: String,
    val fromName: String,
    val files: Int,
    val totalBytes: Long,
    val pairingCode: String,
    val trusted: Boolean,
)

data class TransferItem(
    val id: Long,
    val direction: String,
    val peer: String,
    val doneBytes: Long = 0L,
    val totalBytes: Long = 0L,
    val pairingCode: String? = null,
    val mbps: Double? = null,
    val status: String = "active",
    val error: String? = null,
)

data class MediaSessionInfo(
    val session: Long,
    val peer: String,
    val name: String,
    val mime: String,
    val size: Long,
    val url: String,
)

data class ScreenSessionInfo(
    val session: Long,
    val peer: String,
    val name: String,
    val codec: String,
    val width: Int,
    val height: Int,
    val fps: Int,
    val controllable: Boolean,
)

typealias FrameSink = (ByteBuffer, Long, Boolean, Boolean) -> Unit

object SurgeEngine : SurgeListener {
    private val scope = CoroutineScope(SupervisorJob() + Dispatchers.IO)
    @Volatile var handle: Long = 0L
        private set

    private var appCtx: Context? = null
    private var multicastLock: WifiManager.MulticastLock? = null
    private val frameSinks = ConcurrentHashMap<Long, FrameSink>()
    private val csdCache = ConcurrentHashMap<Long, ByteArray>()

    private val _deviceName = MutableStateFlow(Build.MODEL ?: "Android")
    val deviceName: StateFlow<String> = _deviceName

    private val _deviceId = MutableStateFlow("")
    val deviceId: StateFlow<String> = _deviceId

    private val _peers = MutableStateFlow<List<PeerItem>>(emptyList())
    val peers: StateFlow<List<PeerItem>> = _peers

    private val _pendingOffer = MutableStateFlow<IncomingOffer?>(null)
    val pendingOffer: StateFlow<IncomingOffer?> = _pendingOffer

    private val _transfers = MutableStateFlow<Map<Long, TransferItem>>(emptyMap())
    val transfers: StateFlow<Map<Long, TransferItem>> = _transfers

    private val _screenSessions = MutableStateFlow<Map<Long, ScreenSessionInfo>>(emptyMap())
    val screenSessions: StateFlow<Map<Long, ScreenSessionInfo>> = _screenSessions

    @Synchronized
    fun ensureStarted(context: Context) {
        if (handle != 0L) return
        val ctx = context.applicationContext
        appCtx = ctx

        // Android filters multicast/broadcast packets on Wi-Fi unless acquired.
        val wifi = ctx.getSystemService(Context.WIFI_SERVICE) as? WifiManager
        multicastLock = wifi?.createMulticastLock("surge-discovery")?.apply {
            setReferenceCounted(false)
            acquire()
        }

        val configDir = File(ctx.filesDir, "surge").apply { mkdirs() }
        val downloads = File(
            Environment.getExternalStoragePublicDirectory(Environment.DIRECTORY_DOWNLOADS),
            "Surge",
        ).let { pub -> if (pub.mkdirs() || pub.exists()) pub else File(ctx.getExternalFilesDir(null), "Surge").apply { mkdirs() } }

        val name = "${Build.MANUFACTURER.replaceFirstChar { it.uppercase() }} ${Build.MODEL}".trim()
        _deviceName.value = name

        val cfg = JSONObject()
            .put("name", name)
            .put("port", 47800)
            .put("config_dir", configDir.absolutePath)
            .put("download_dir", downloads.absolutePath)
            .put("untrusted", "ask")
            .toString()

        val h = Native.start(cfg, this)
        check(h != 0L) { "Surge start failed: ${Native.lastError()}" }
        handle = h

        Native.info(h)?.let { raw ->
            val info = JSONObject(raw)
            _deviceId.value = info.optString("id")
        }
        refreshPeers()
    }

    @Synchronized
    fun shutdown() {
        val h = handle
        if (h != 0L) {
            handle = 0L
            Native.stop(h)
        }
        multicastLock?.let { if (it.isHeld) it.release() }
        multicastLock = null
    }

    fun refreshPeers() {
        val h = handle
        if (h == 0L) return
        val raw = Native.peers(h) ?: return
        val arr = JSONArray(raw)
        val list = ArrayList<PeerItem>(arr.length())
        for (i in 0 until arr.length()) {
            list += parsePeer(arr.getJSONObject(i))
        }
        _peers.value = list
    }

    fun respond(request: Long, accept: Boolean) {
        val h = handle
        if (h == 0L) return
        Native.respond(h, request, accept)
        _pendingOffer.update { cur -> if (cur?.request == request) null else cur }
    }

    fun sendUris(context: Context, target: String, uris: List<Uri>) {
        val h = handle
        if (h == 0L || uris.isEmpty()) return
        scope.launch {
            val staged = uris.mapNotNull { stageIfNeeded(context, it) }
            if (staged.isEmpty()) return@launch
            val arr = JSONArray()
            staged.forEach { arr.put(it.absolutePath) }
            Native.send(h, target, arr.toString())
        }
    }

    fun castMediaUri(context: Context, target: String, uri: Uri) {
        val h = handle
        if (h == 0L) return
        scope.launch {
            val file = stageIfNeeded(context, uri) ?: return@launch
            Native.castMedia(h, target, file.absolutePath)
        }
    }

    fun control(session: Long, payload: String) {
        val h = handle
        if (h != 0L) Native.control(h, session, payload)
    }

    fun attachFrameSink(session: Long, sink: FrameSink) {
        frameSinks[session] = sink
        csdCache[session]?.let { csd ->
            val direct = ByteBuffer.allocateDirect(csd.size).apply {
                put(csd)
                flip()
            }
            sink(direct, 0L, false, true)
        }
    }

    fun detachFrameSink(session: Long) {
        frameSinks.remove(session)
    }

    override fun onEvent(json: String) {
        val ev = runCatching { JSONObject(json) }.getOrNull() ?: return
        when (ev.optString("type")) {
            "peer_found" -> refreshPeers()
            "incoming_offer" -> {
                _pendingOffer.value = IncomingOffer(
                    request = ev.getLong("request"),
                    fromId = ev.optString("from_id"),
                    fromName = ev.optString("from_name"),
                    files = ev.optInt("files"),
                    totalBytes = ev.optLong("total_bytes"),
                    pairingCode = ev.optString("pairing_code"),
                    trusted = ev.optBoolean("trusted"),
                )
            }
            "transfer_started" -> {
                val id = ev.getLong("transfer")
                _transfers.update {
                    it + (id to TransferItem(
                        id = id,
                        direction = ev.optString("direction"),
                        peer = ev.optString("peer"),
                        totalBytes = ev.optLong("total_bytes"),
                    ))
                }
            }
            "connected" -> {
                val id = ev.getLong("transfer")
                val code = if (ev.optBoolean("trusted")) null else ev.optString("pairing_code")
                _transfers.update { map ->
                    val cur = map[id] ?: return@update map
                    map + (id to cur.copy(pairingCode = code))
                }
            }
            "transfer_progress" -> {
                val id = ev.getLong("transfer")
                _transfers.update { map ->
                    val cur = map[id] ?: return@update map
                    map + (id to cur.copy(doneBytes = ev.optLong("done"), totalBytes = ev.optLong("total")))
                }
            }
            "transfer_done" -> {
                val id = ev.getLong("transfer")
                _transfers.update { map ->
                    val cur = map[id] ?: return@update map
                    map + (id to cur.copy(
                        doneBytes = ev.optLong("bytes"),
                        totalBytes = ev.optLong("bytes"),
                        mbps = ev.optDouble("mbps"),
                        pairingCode = null,
                        status = "done",
                    ))
                }
            }
            "transfer_failed" -> {
                val id = ev.getLong("transfer")
                _transfers.update { map ->
                    val cur = map[id] ?: return@update map
                    map + (id to cur.copy(status = "failed", error = ev.optString("error"), pairingCode = null))
                }
            }
            "media_session" -> {
                val info = MediaSessionInfo(
                    session = ev.getLong("session"),
                    peer = ev.optString("peer"),
                    name = ev.optString("name"),
                    mime = ev.optString("mime"),
                    size = ev.optLong("size"),
                    url = ev.getString("url"),
                )
                appCtx?.let { ctx ->
                    ctx.startActivity(
                        Intent(ctx, MediaPlayerActivity::class.java).apply {
                            addFlags(Intent.FLAG_ACTIVITY_NEW_TASK)
                            putExtra("session", info.session)
                            putExtra("url", info.url)
                            putExtra("title", info.name)
                        },
                    )
                }
            }
            "screen_session" -> {
                val info = ScreenSessionInfo(
                    session = ev.getLong("session"),
                    peer = ev.optString("peer"),
                    name = ev.optString("name"),
                    codec = ev.optString("codec", "h264"),
                    width = ev.optInt("width", 1920),
                    height = ev.optInt("height", 1080),
                    fps = ev.optInt("fps", 60),
                    controllable = ev.optBoolean("controllable", false),
                )
                _screenSessions.update { it + (info.session to info) }
                appCtx?.let { ctx ->
                    ctx.startActivity(
                        Intent(ctx, MirrorViewerActivity::class.java).apply {
                            addFlags(Intent.FLAG_ACTIVITY_NEW_TASK)
                            putExtra("session", info.session)
                        },
                    )
                }
            }
            "session_ended" -> {
                val s = ev.optLong("session")
                frameSinks.remove(s)
                csdCache.remove(s)
                _screenSessions.update { it - s }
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

    private fun parsePeer(o: JSONObject): PeerItem {
        val addrsJson = o.optJSONArray("addrs") ?: JSONArray()
        val addrs = (0 until addrsJson.length()).map { addrsJson.getString(it) }
        return PeerItem(
            id = o.getString("id"),
            name = o.optString("name"),
            platform = o.optString("platform"),
            addrs = addrs,
            trusted = o.optBoolean("trusted"),
        )
    }

    private fun stageIfNeeded(context: Context, uri: Uri): File? {
        if (uri.scheme == "file") return uri.path?.let(::File)
        val name = queryDisplayName(context, uri) ?: "shared_${System.currentTimeMillis()}"
        val outDir = File(context.cacheDir, "surge_share").apply { mkdirs() }
        val dst = File(outDir, name.replace('/', '_'))
        context.contentResolver.openInputStream(uri)?.use { input ->
            dst.outputStream().use { output -> input.copyTo(output, bufferSize = 256 * 1024) }
        } ?: return null
        return dst
    }

    private fun queryDisplayName(context: Context, uri: Uri): String? =
        context.contentResolver.query(uri, arrayOf(OpenableColumns.DISPLAY_NAME), null, null, null)?.use { c ->
            if (c.moveToFirst()) c.getString(0) else null
        }
}
