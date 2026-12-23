package aa.synk.files

import android.content.SharedPreferences
import androidx.core.content.edit

/**
 * When the user last looked at the transfer list, in unix seconds, kept in [prefs]. Without a
 * saved time (a first start, or an update from before 0.6.1) everything until now counts as viewed.
 */
class Viewed(private val prefs: SharedPreferences, private val nowSecs: () -> Long) {

    init {
        if (!prefs.contains(KEY)) mark()
    }

    val at: Long get() = prefs.getLong(KEY, 0L)

    fun mark() = prefs.edit { putLong(KEY, nowSecs()) }

    private companion object {
        const val KEY = "files_viewed_at"
    }
}
