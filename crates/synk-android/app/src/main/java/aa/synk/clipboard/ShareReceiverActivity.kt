package aa.synk.clipboard

import aa.synk.nativebridge.SynkNative
import android.app.Activity
import android.content.Intent
import android.net.Uri
import android.os.Build
import android.os.Bundle
import android.provider.OpenableColumns
import android.widget.Toast
import java.util.concurrent.Executors

/**
 * Channel 3 (2 taps): Android Share Sheet receiver.
 *
 * - Images (image MIME types): pushed straight to Windows clipboard (PNG + CF_DIB, sanitized in Rust)
 * - Plain text: pushed straight to Windows clipboard
 * - Other media/files: streamed in 64 KB chunks with SHA-256 verification to `Downloads\Synk`
 */
class ShareReceiverActivity : Activity() {

    companion object {
        private val ioExecutor = Executors.newSingleThreadExecutor()
        private const val MAX_CLIPBOARD_IMAGE_BYTES = 25 * 1024 * 1024
        private const val MAX_DIRECT_FILE_BYTES = 150 * 1024 * 1024
    }

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)

        val incoming = intent
        if (incoming?.action != Intent.ACTION_SEND) {
            finish()
            return
        }

        val mime = incoming.type.orEmpty()
        if (mime == "text/plain") {
            val text = incoming.getStringExtra(Intent.EXTRA_TEXT)
            if (!text.isNullOrEmpty()) {
                val ok = SynkNative.sendClipboardText(text, false)
                showToast(if (ok) "Text copied to PC" else "Synk PC not connected")
            }
            finish()
            return
        }

        val uri: Uri? = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU) {
            incoming.getParcelableExtra(Intent.EXTRA_STREAM, Uri::class.java)
        } else {
            @Suppress("DEPRECATION")
            incoming.getParcelableExtra(Intent.EXTRA_STREAM)
        }

        if (uri == null) {
            finish()
            return
        }

        val resolver = contentResolver
        val fileName = queryFileName(uri) ?: "shared_file"
        val isImage = mime.startsWith("image/")

        ioExecutor.execute {
            try {
                val bytes = resolver.openInputStream(uri)?.use { it.readBytes() }
                if (bytes == null || bytes.isEmpty()) {
                    showToast("Could not read shared item")
                    return@execute
                }

                val sent = if (isImage && bytes.size <= MAX_CLIPBOARD_IMAGE_BYTES) {
                    SynkNative.sendClipboardImage(bytes)
                } else if (bytes.size <= MAX_DIRECT_FILE_BYTES) {
                    SynkNative.sendFileBytes(fileName, bytes)
                } else {
                    showToast("File exceeds 150 MB limit")
                    return@execute
                }

                val label = when {
                    !sent -> "Synk PC not connected"
                    isImage -> "Image copied to PC clipboard"
                    else -> "Sent $fileName to PC"
                }
                showToast(label)
            } catch (err: Exception) {
                showToast("Share failed: ${err.message}")
            }
        }

        finish()
    }

    private fun queryFileName(uri: Uri): String? {
        return contentResolver.query(uri, arrayOf(OpenableColumns.DISPLAY_NAME), null, null, null)
            ?.use { cursor ->
                if (cursor.moveToFirst()) cursor.getString(0) else null
            }
    }

    private fun showToast(message: String) {
        runOnUiThread {
            Toast.makeText(applicationContext, message, Toast.LENGTH_SHORT).show()
        }
    }
}
