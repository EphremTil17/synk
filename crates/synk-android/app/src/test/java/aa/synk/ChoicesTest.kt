package aa.synk

import aa.synk.trackpad.ScrollSpeed
import android.content.SharedPreferences
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test

class ChoicesTest {

    @Test
    fun defaultsShowBothRowsAndNormalScroll() {
        val c = Choices(MemoryPrefs())
        assertTrue(c.showMediaControls)
        assertTrue(c.showMouseButtons)
        assertEquals(ScrollSpeed.NORMAL, c.scrollSpeed)
        assertFalse(c.pinchToZoom)
    }

    @Test
    fun choicesSurviveANewInstanceOverTheSameStore() {
        val store = MemoryPrefs()
        Choices(store).apply {
            showMediaControls = false
            showMouseButtons = false
            scrollSpeed = ScrollSpeed.FAST
            pinchToZoom = true
        }
        val again = Choices(store)
        assertFalse(again.showMediaControls)
        assertFalse(again.showMouseButtons)
        assertEquals(ScrollSpeed.FAST, again.scrollSpeed)
        assertTrue(again.pinchToZoom)
        assertEquals("FAST", store.getString(Choices.KEY_SCROLL, null))
    }

    @Test
    fun anUnknownStoredScrollSpeedReadsAsNormal() {
        val store = MemoryPrefs()
        store.edit().putString(Choices.KEY_SCROLL, "WARP").apply()
        assertEquals(ScrollSpeed.NORMAL, Choices(store).scrollSpeed)
    }

    /** A SharedPreferences kept in a map, enough for [Choices]. */
    internal class MemoryPrefs : SharedPreferences {
        val values = mutableMapOf<String, Any?>()

        override fun getAll(): MutableMap<String, *> = values
        override fun getString(key: String, defValue: String?): String? = values[key] as? String ?: defValue
        override fun getStringSet(key: String, defValues: MutableSet<String>?): MutableSet<String>? = defValues
        override fun getInt(key: String, defValue: Int): Int = values[key] as? Int ?: defValue
        override fun getLong(key: String, defValue: Long): Long = values[key] as? Long ?: defValue
        override fun getFloat(key: String, defValue: Float): Float = values[key] as? Float ?: defValue
        override fun getBoolean(key: String, defValue: Boolean): Boolean = values[key] as? Boolean ?: defValue
        override fun contains(key: String): Boolean = key in values
        override fun registerOnSharedPreferenceChangeListener(listener: SharedPreferences.OnSharedPreferenceChangeListener?) = Unit
        override fun unregisterOnSharedPreferenceChangeListener(listener: SharedPreferences.OnSharedPreferenceChangeListener?) = Unit

        override fun edit(): SharedPreferences.Editor = object : SharedPreferences.Editor {
            override fun putString(key: String, value: String?) = also { values[key] = value }
            override fun putStringSet(key: String, values: MutableSet<String>?) = this
            override fun putInt(key: String, value: Int) = also { values[key] = value }
            override fun putLong(key: String, value: Long) = also { values[key] = value }
            override fun putFloat(key: String, value: Float) = also { values[key] = value }
            override fun putBoolean(key: String, value: Boolean) = also { values[key] = value }
            override fun remove(key: String) = also { values.remove(key) }
            override fun clear() = also { values.clear() }
            override fun commit() = true
            override fun apply() = Unit
        }
    }
}
