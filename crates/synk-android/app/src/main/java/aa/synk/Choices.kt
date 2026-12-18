package aa.synk

import aa.synk.trackpad.ScrollSpeed
import android.content.SharedPreferences
import androidx.core.content.edit

/** Choices the user makes in the app's own screens, kept in [prefs] across restarts. */
class Choices(private val prefs: SharedPreferences) {

    /** The trackpad page shows its media controls row. */
    var showMediaControls: Boolean
        get() = prefs.getBoolean(KEY_MEDIA, true)
        set(value) = prefs.edit { putBoolean(KEY_MEDIA, value) }

    /** The trackpad page shows its mouse buttons row. */
    var showMouseButtons: Boolean
        get() = prefs.getBoolean(KEY_MOUSE, true)
        set(value) = prefs.edit { putBoolean(KEY_MOUSE, value) }

    /** Two-finger scroll speed; [ScrollSpeed.NORMAL] until the user picks another. */
    var scrollSpeed: ScrollSpeed
        get() = ScrollSpeed.entries.firstOrNull { it.name == prefs.getString(KEY_SCROLL, null) } ?: ScrollSpeed.NORMAL
        set(value) = prefs.edit { putString(KEY_SCROLL, value.name) }

    /**
     * Two fingers spreading or closing zoom on the PC (Ctrl+wheel); off by default, so two fingers
     * always scroll: thumbs that spread as they scroll look like a pinch.
     */
    var pinchToZoom: Boolean
        get() = prefs.getBoolean(KEY_PINCH, false)
        set(value) = prefs.edit { putBoolean(KEY_PINCH, value) }

    companion object {
        const val KEY_MEDIA = "show_media_controls"
        const val KEY_MOUSE = "show_mouse_buttons"
        const val KEY_SCROLL = "scroll_speed"
        const val KEY_PINCH = "pinch_to_zoom"
    }
}
