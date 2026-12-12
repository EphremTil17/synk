package aa.synk.clipboard

import android.content.ContentResolver
import android.net.Uri
import android.os.ParcelFileDescriptor
import android.provider.OpenableColumns
import android.webkit.MimeTypeMap

/**
 * Opens content-provider streams as file descriptors for the share sheet and the clipboard grab,
 * so nothing is ever read into the Java heap. Every function blocks on provider I/O: call them off the
 * main thread.
 */
object FdSender {

    fun open(resolver: ContentResolver, uri: Uri): ParcelFileDescriptor? =
        try {
            resolver.openFileDescriptor(uri, "r")
        } catch (_: Exception) {
            null
        }

    /** The provider's display name; without one, the URI's last segment plus an extension from [mime]. */
    fun displayName(resolver: ContentResolver, uri: Uri, mime: String?): String {
        val name = try {
            resolver.query(uri, arrayOf(OpenableColumns.DISPLAY_NAME), null, null, null)?.use { cursor ->
                if (cursor.moveToFirst()) cursor.getString(0) else null
            }
        } catch (_: Exception) {
            null
        }
        val extension = mime?.let { MimeTypeMap.getSingleton().getExtensionFromMimeType(it) }
        return ShareFileName.resolve(name, uri.lastPathSegment, extension)
    }
}
