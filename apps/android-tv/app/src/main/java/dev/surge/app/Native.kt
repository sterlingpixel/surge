package dev.surge.app

import java.nio.ByteBuffer

/**
 * Shared JNI binding package (`dev.surge.app.Native`) matching the symbols
 * exported by `crates/surge-android` (`libsurge_android.so`).
 */
interface SurgeListener {
    fun onEvent(json: String)
    fun onFrame(session: Long, buf: ByteBuffer, ptsUs: Long, keyframe: Boolean, config: Boolean)
}

interface InputListener {
    fun onInput(json: String)
}

object Native {
    init {
        System.loadLibrary("surge_android")
    }

    @JvmStatic external fun start(config: String?, listener: SurgeListener): Long
    @JvmStatic external fun stop(h: Long)
    @JvmStatic external fun info(h: Long): String?
    @JvmStatic external fun peers(h: Long): String?
    @JvmStatic external fun send(h: Long, target: String, pathsJson: String): Long
    @JvmStatic external fun castMedia(h: Long, target: String, path: String): Long
    @JvmStatic external fun respond(h: Long, request: Long, accept: Boolean): Boolean
    @JvmStatic external fun control(h: Long, session: Long, json: String): Int
    @JvmStatic external fun lastError(): String?
    @JvmStatic external fun version(): String
}
