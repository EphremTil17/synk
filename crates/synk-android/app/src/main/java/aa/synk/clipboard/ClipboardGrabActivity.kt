package aa.synk.clipboard

import aa.synk.nativebridge.SynkNative
import android.app.Activity
import android.content.ClipboardManager
import android.os.Bundle
import android.widget.Toast

/**
 * Channel 4: Transparent ~50ms foreground focus grabber launched by the Quick Settings Tile
 * or persistent notification button to read Android 10+ clipboard (text OR image URI) cleanly.
 */
class ClipboardGrabActivity : Activity() {

    private var handled = false

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
    }

    override fun onWindowFocusChanged(hasFocus: Boolean) {
        super.onWindowFocusChanged(hasFocus)
        if (!hasFocus || handled) return
        handled = true

        val cm = getSystemService(ClipboardManager::class.java)
        val clip = cm?.primaryClip
        if (clip == null || clip.itemCount == 0) {
            Toast.makeText(applicationContext, "Clipboard is empty", Toast.LENGTH_SHORT).show()
            finish()
            return
        }

        val item = clip.getItemAt(0)
        val uri = item.uri
        if (uri != null) {
            try {
                val bytes = contentResolver.openInputStream(uri)?.use { it.readBytes() }
                if (bytes != null && bytes.isNotEmpty()) {
                    val ok = SynkNative.sendClipboardImage(bytes)
                    Toast.makeText(
                        applicationContext,
                        if (ok) "Clipboard image sent to PC" else "Synk PC not connected",
                        Toast.LENGTH_SHORT,
                    ).show()
                    finish()
                    return
                }
            } catch (_: Exception) {
                // Fall back to text below if URI cannot be opened.
            }
        }

        val text = item.coerceToText(this)?.toString()
        if (!text.isNullOrEmpty()) {
            val isOtp = text.length in 4..8 && text.all { it.isDigit() }
            val ok = SynkNative.sendClipboardText(text, isOtp)
            Toast.makeText(
                applicationContext,
                if (ok) "Clipboard sent to PC" else "Synk PC not connected",
                Toast.LENGTH_SHORT,
            ).show()
        }

        finish()
    }
}
