package aa.synk.clipboard

import android.content.ClipData
import android.content.ClipboardManager
import android.content.Context
import androidx.core.content.FileProvider
import java.io.File

/**
 * Puts what the PC copied onto the Android clipboard. Safe to call from any thread; the engine
 * event thread calls it so the main thread never decodes or touches files.
 */
object IncomingClipboard {

    private const val TEXT_LABEL = "Synk PC"
    private const val KEEP_IMAGES = 3

    /**
     * Sensitive text is flagged with [ClipSensitivity] so Android and keyboards hide it from
     * clipboard previews and history. It is not cleared later: from the background Android 10+ gives this app
     * no way to check that the clip is still ours, and clearing blindly would wipe a newer copy.
     */
    fun setText(context: Context, text: String, sensitive: Boolean) {
        if (text.isEmpty()) return
        val cm = context.getSystemService(ClipboardManager::class.java) ?: return
        val clip = ClipData.newPlainText(TEXT_LABEL, text)
        if (sensitive) ClipSensitivity.mark(clip)
        try {
            cm.setPrimaryClip(clip)
        } catch (_: SecurityException) {
            // The system refused the write; there is nothing to retry.
        }
    }

    /** [path] is a PNG the engine wrote under `<cacheDir>/clipboard/`. */
    fun setImage(context: Context, path: String) {
        val dir = File(context.cacheDir, "clipboard")
        val file = File(path)
        if (!file.isFile || file.parentFile?.canonicalFile != dir.canonicalFile) return
        val cm = context.getSystemService(ClipboardManager::class.java) ?: return
        try {
            val uri = FileProvider.getUriForFile(context, UriPolicy.OWN_AUTHORITY, file)
            cm.setPrimaryClip(ClipData.newUri(context.contentResolver, "Synk Image", uri))
        } catch (_: IllegalArgumentException) {
            return
        } catch (_: SecurityException) {
            return
        }
        pruneImages(dir)
    }

    private fun pruneImages(dir: File) {
        dir.listFiles()
            ?.sortedByDescending { it.lastModified() }
            ?.drop(KEEP_IMAGES)
            ?.forEach { it.delete() }
    }
}
