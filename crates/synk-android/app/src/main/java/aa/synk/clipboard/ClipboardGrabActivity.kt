package aa.synk.clipboard

import aa.synk.SynkApp
import aa.synk.service.Outbound
import aa.synk.service.Outgoing
import aa.synk.ui.Toasts
import android.app.Activity
import android.content.ClipboardManager
import java.util.concurrent.Executors

/**
 * Sends the Android clipboard to the PC. Launched by the Quick Settings tile and the
 * notification button; it is a transparent activity because Android 10+ only lets the focused
 * app read the clipboard.
 *
 * Only the clip itself is read on the UI thread. An image is opened as a file descriptor and
 * streamed by the engine; text is sent as clipboard text, flagged sensitive when the source app
 * marked the clip sensitive or it reads like a one-time code. A URI item that is not an image
 * (or that [UriPolicy] refuses) is never read through its URI: only the text the item carries is
 * sent. All provider I/O runs on a background thread. The activity lives in a task of its own
 * (empty task affinity), so finishing it returns to the app the user was in.
 */
class ClipboardGrabActivity : Activity() {

    companion object {
        private val io = Executors.newSingleThreadExecutor()
    }

    private var handled = false

    override fun onWindowFocusChanged(hasFocus: Boolean) {
        super.onWindowFocusChanged(hasFocus)
        if (!hasFocus || handled) return
        handled = true

        val app = application as SynkApp
        if (!app.ensureEngine()) {
            Toasts.show(this, "Synk could not start")
            finish()
            return
        }

        val cm = getSystemService(ClipboardManager::class.java)
        val clip = cm?.primaryClip
        if (clip == null || clip.itemCount == 0) {
            Toasts.show(this, "Clipboard is empty")
            finish()
            return
        }

        val item = clip.getItemAt(0)
        val markedSensitive = ClipSensitivity.isMarked(clip.description)
        val uri = item.uri
        val resolver = contentResolver
        val outbound = app.outbound

        if (uri != null && clip.description.hasMimeType("image/*") && UriPolicy.isAcceptable(uri.scheme, uri.authority)) {
            io.execute {
                val pfd = FdSender.open(resolver, uri)
                val message = if (pfd == null) {
                    "Could not read the clipboard image"
                } else {
                    when (outbound.send(Outgoing.Image(pfd))) {
                        Outbound.Outcome.SENT -> "Sending clipboard image to PC"
                        Outbound.Outcome.PENDING -> "Connecting to the PC to send the image"
                        Outbound.Outcome.TOO_LARGE -> "Clipboard image is too large to send"
                        Outbound.Outcome.NO_PC -> ShareSummary.NOT_CONNECTED
                        Outbound.Outcome.REJECTED -> "Couldn't send the clipboard image"
                    }
                }
                done(message)
            }
            return
        }

        io.execute {
            // coerceToText would stream a URI's content into memory, so a URI item only sends its own text.
            val text = if (uri == null) item.coerceToText(applicationContext)?.toString() else item.text?.toString()
            done(
                if (text.isNullOrEmpty()) {
                    "Unsupported clipboard item"
                } else {
                    val outcome = outbound.send(Outgoing.Text(text, markedSensitive || OtpExtractor.looksLikeOtp(text)))
                    ShareSummary.text(outcome, "Clipboard sent to PC")
                },
            )
        }
    }

    // The activity stays up until the send has been handed over: while it is visible Android lets
    // the app start the foreground service that connects to the PC.
    private fun done(message: String) {
        runOnUiThread { finish() }
        Toasts.show(this, message)
    }
}
