package aa.synk.clipboard

import android.content.ClipData
import android.content.ClipDescription
import android.os.PersistableBundle

/**
 * The clip description's sensitive marker. Android documents the extras key from API 33, but
 * password managers set it, and keyboards read it, on every version since `ClipDescription`
 * extras exist (API 24), so it is read and written on all the versions the app supports.
 */
object ClipSensitivity {

    // ClipDescription.EXTRA_IS_SENSITIVE
    private const val KEY = "android.content.extra.IS_SENSITIVE"

    fun isMarked(description: ClipDescription): Boolean =
        description.extras?.getBoolean(KEY) == true

    fun mark(clip: ClipData) {
        clip.description.extras = PersistableBundle().apply { putBoolean(KEY, true) }
    }
}
