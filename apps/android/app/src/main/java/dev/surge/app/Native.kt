package dev.surge.app

import java.nio.ByteBuffer

/**
 * Callbacks invoked on Surge worker threads. Do not retain [buf] past [onFrame];
 * copy it directly into a [android.media.MediaCodec] input buffer.
 */
interface SurgeListener {
    fun onEvent(json: String)
    fun onFrame(session: Long, buf: ByteBuffer, ptsUs: Long, keyframe: Boolean, config: Boolean)
}

interface InputListener {
    fun onInput(json: String)
}

/**
 * JNI declarations backed by `crates/surge-android` (`libsurge_android.so`).
 */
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

    @JvmStatic external fun screenStart(h: Long, target: String, paramsJson: String, listener: InputListener): Long
    @JvmStatic external fun screenPush(
        s: Long,
        buf: ByteBuffer,
        offset: Int,
        len: Int,
        ptsUs: Long,
        keyframe: Boolean,
        config: Boolean,
    ): Int
    @JvmStatic external fun screenTakeKeyframeRequest(s: Long): Boolean
    @JvmStatic external fun screenStop(s: Long)

    @JvmStatic external fun lastError(): String?
    @JvmStatic external fun version(): String
}
