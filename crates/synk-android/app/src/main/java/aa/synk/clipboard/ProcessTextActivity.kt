package aa.synk.clipboard

import aa.synk.SynkApp
import aa.synk.service.Outgoing
import aa.synk.ui.Toasts
import android.app.Activity
import android.content.Intent
import android.os.Bundle

/**
 * Android's text-selection "Send to PC" action (`ACTION_PROCESS_TEXT`). It sends the selected
 * text to the PC clipboard and nothing else: the Android clipboard is left alone and no text is
 * returned to the calling app. The text is flagged sensitive when it reads like a one-time code
 * message or is a bare 6 or 8 digit code. Without a session it is sent once the service has
 * connected to the paired PC. A link handed over with `ACTION_VIEW` is sent the same way.
 */
class ProcessTextActivity : Activity() {

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)

        val selected = (
            intent?.getCharSequenceExtra(Intent.EXTRA_PROCESS_TEXT)?.toString()
                ?: intent?.takeIf { it.action == Intent.ACTION_VIEW }?.dataString
            )?.trim()
        if (!selected.isNullOrEmpty()) {
            val app = application as SynkApp
            if (app.ensureEngine()) {
                val outcome = app.outbound.send(Outgoing.Text(selected, OtpExtractor.looksLikeOtp(selected)))
                Toasts.show(this, ShareSummary.text(outcome, "Sent to PC"))
            } else {
                Toasts.show(this, "Synk could not start")
            }
        }

        setResult(RESULT_CANCELED)
        finish()
    }
}
