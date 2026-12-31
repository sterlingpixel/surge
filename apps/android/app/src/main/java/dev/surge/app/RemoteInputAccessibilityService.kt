package dev.surge.app

import android.accessibilityservice.AccessibilityService
import android.accessibilityservice.GestureDescription
import android.content.ClipData
import android.content.ClipboardManager
import android.content.Context
import android.graphics.Path
import android.media.AudioManager
import android.os.Build
import android.os.Bundle
import android.view.KeyEvent
import android.view.accessibility.AccessibilityNodeInfo
import org.json.JSONObject
import java.util.concurrent.ConcurrentHashMap

/**
 * Injects remote control events received from a Surge viewer during an active
 * phone mirror session:
 * - Touch Down/Move/Up (normalized 0..1) via [dispatchGesture] with stroke continuation
 * - Scroll via directional swipe gesture
 * - Navigation keys (Back, Home, Recents, Power, Volume, PlayPause)
 * - Text input & clipboard sync
 */
class RemoteInputAccessibilityService : AccessibilityService() {

    private data class ActiveStroke(
        val x: Float,
        val y: Float,
        val stroke: GestureDescription.StrokeDescription?,
    )

    private val strokes = ConcurrentHashMap<Int, ActiveStroke>()

    override fun onServiceConnected() {
        super.onServiceConnected()
        instance = this
    }

    override fun onDestroy() {
        if (instance === this) instance = null
        super.onDestroy()
    }

    override fun onAccessibilityEvent(event: android.view.accessibility.AccessibilityEvent?) = Unit
    override fun onInterrupt() = Unit

    fun handleInputJson(raw: String, screenWidth: Int, screenHeight: Int) {
        val obj = runCatching { JSONObject(raw) }.getOrNull() ?: return
        when {
            obj.has("Touch") -> handleTouch(obj.getJSONObject("Touch"), screenWidth, screenHeight)
            obj.has("Scroll") -> handleScroll(obj.getJSONObject("Scroll"), screenWidth, screenHeight)
            obj.has("Nav") -> handleNav(obj.getString("Nav"))
            obj.has("Text") -> injectText(obj.getString("Text"))
            obj.has("Clipboard") -> setClipboard(obj.getString("Clipboard"))
        }
    }

    private fun handleTouch(t: JSONObject, w: Int, h: Int) {
        val action = t.optString("action")
        val pointer = t.optInt("pointer", 0)
        val x = (t.optDouble("x", 0.5).toFloat().coerceIn(0f, 1f) * w).coerceIn(1f, (w - 1).toFloat())
        val y = (t.optDouble("y", 0.5).toFloat().coerceIn(0f, 1f) * h).coerceIn(1f, (h - 1).toFloat())

        when (action) {
            "Down" -> {
                val path = Path().apply { moveTo(x, y) }
                val stroke = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.O) {
                    GestureDescription.StrokeDescription(path, 0L, 16L, true)
                } else {
                    GestureDescription.StrokeDescription(path, 0L, 40L)
                }
                strokes[pointer] = ActiveStroke(x, y, stroke)
                dispatchGesture(GestureDescription.Builder().addStroke(stroke).build(), null, null)
            }
            "Move" -> {
                val prev = strokes[pointer] ?: return
                if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.O && prev.stroke != null) {
                    val path = Path().apply {
                        moveTo(prev.x, prev.y)
                        lineTo(x, y)
                    }
                    val next = prev.stroke.continueStroke(path, 0L, 16L, true)
                    strokes[pointer] = ActiveStroke(x, y, next)
                    dispatchGesture(GestureDescription.Builder().addStroke(next).build(), null, null)
                }
            }
            "Up" -> {
                val prev = strokes.remove(pointer)
                if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.O && prev?.stroke != null) {
                    val path = Path().apply {
                        moveTo(prev.x, prev.y)
                        lineTo(x, y)
                    }
                    val end = prev.stroke.continueStroke(path, 0L, 16L, false)
                    dispatchGesture(GestureDescription.Builder().addStroke(end).build(), null, null)
                } else if (prev != null) {
                    val path = Path().apply {
                        moveTo(prev.x, prev.y)
                        lineTo(x, y)
                    }
                    val tap = GestureDescription.StrokeDescription(path, 0L, 45L)
                    dispatchGesture(GestureDescription.Builder().addStroke(tap).build(), null, null)
                }
            }
        }
    }

    private fun handleScroll(s: JSONObject, w: Int, h: Int) {
        val cx = (s.optDouble("x", 0.5).toFloat() * w).coerceIn(10f, w - 10f)
        val cy = (s.optDouble("y", 0.5).toFloat() * h).coerceIn(10f, h - 10f)
        val dx = (s.optDouble("dx", 0.0).toFloat() * w * 0.25f)
        val dy = (s.optDouble("dy", 0.0).toFloat() * h * 0.25f)
        val ex = (cx + dx).coerceIn(10f, w - 10f)
        val ey = (cy + dy).coerceIn(10f, h - 10f)
        val path = Path().apply {
            moveTo(cx, cy)
            lineTo(ex, ey)
        }
        val stroke = GestureDescription.StrokeDescription(path, 0L, 110L)
        dispatchGesture(GestureDescription.Builder().addStroke(stroke).build(), null, null)
    }

    private fun handleNav(nav: String) {
        val audio = getSystemService(Context.AUDIO_SERVICE) as AudioManager
        when (nav) {
            "Back" -> performGlobalAction(GLOBAL_ACTION_BACK)
            "Home" -> performGlobalAction(GLOBAL_ACTION_HOME)
            "Recents" -> performGlobalAction(GLOBAL_ACTION_RECENTS)
            "Power" -> if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.P) {
                performGlobalAction(GLOBAL_ACTION_LOCK_SCREEN)
            }
            "VolumeUp" -> audio.adjustVolume(AudioManager.ADJUST_RAISE, AudioManager.FLAG_SHOW_UI)
            "VolumeDown" -> audio.adjustVolume(AudioManager.ADJUST_LOWER, AudioManager.FLAG_SHOW_UI)
            "PlayPause" -> {
                audio.dispatchMediaKeyEvent(KeyEvent(KeyEvent.ACTION_DOWN, KeyEvent.KEYCODE_MEDIA_PLAY_PAUSE))
                audio.dispatchMediaKeyEvent(KeyEvent(KeyEvent.ACTION_UP, KeyEvent.KEYCODE_MEDIA_PLAY_PAUSE))
            }
        }
    }

    private fun setClipboard(text: String) {
        val cm = getSystemService(Context.CLIPBOARD_SERVICE) as ClipboardManager
        cm.setPrimaryClip(ClipData.newPlainText("surge", text))
    }

    private fun injectText(text: String) {
        setClipboard(text)
        val focused = rootInActiveWindow?.findFocus(AccessibilityNodeInfo.FOCUS_INPUT) ?: return
        val existing = focused.text?.toString().orEmpty()
        val args = Bundle().apply {
            putCharSequence(AccessibilityNodeInfo.ACTION_ARGUMENT_SET_TEXT_CHARSEQUENCE, existing + text)
        }
        if (!focused.performAction(AccessibilityNodeInfo.ACTION_SET_TEXT, args)) {
            focused.performAction(AccessibilityNodeInfo.ACTION_PASTE)
        }
    }

    companion object {
        @Volatile var instance: RemoteInputAccessibilityService? = null
            private set
    }
}
