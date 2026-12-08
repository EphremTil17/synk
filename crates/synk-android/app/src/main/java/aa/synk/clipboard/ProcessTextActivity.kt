package aa.synk.clipboard

import aa.synk.nativebridge.SynkNative
import android.app.Activity
import android.content.ClipData
import android.content.ClipboardManager
import android.content.Intent
import android.os.Bundle
import android.widget.Toast

/**
 * Channel 2 (1 tap): Android native `ACTION_PROCESS_TEXT` toolbar action.
 *
 * Because this package is `aa.synk`, Android 17 ranks "Copy to PC" in the #1
 * third-party slot right below Google's system actions.
 */
class ProcessTextActivity : Activity() {
    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)

        val selected = intent?.getCharSequenceExtra(Intent.EXTRA_PROCESS_TEXT)?.toString()?.trim()
        if (!selected.isNullOrEmpty()) {
            // Mirror locally on Android clipboard AND push straight to Windows.
            val cm = getSystemService(ClipboardManager::class.java)
            cm?.setPrimaryClip(ClipData.newPlainText("Synk", selected))

            val isLikelyOtp = selected.length in 4..8 && selected.all { it.isDigit() }
            val sent = SynkNative.sendClipboardText(selected, isLikelyOtp)
            val msg = if (sent) "Copied to PC" else "Synk PC not connected"
            Toast.makeText(applicationContext, msg, Toast.LENGTH_SHORT).show()
        }

        finish()
    }
}
