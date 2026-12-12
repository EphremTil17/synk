package aa.synk.ui

import aa.synk.files.TransferHub
import android.content.Intent

/** Release builds have no demo state: the debug source set's version provides one for renders. */
object Demo {
    fun hub(intent: Intent): TransferHub? = null

    fun tab(intent: Intent): Tab? = null
}
