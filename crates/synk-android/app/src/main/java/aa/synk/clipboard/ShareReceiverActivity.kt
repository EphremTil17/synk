package aa.synk.clipboard

import aa.synk.SynkApp
import aa.synk.service.Outbound
import aa.synk.service.Outgoing
import aa.synk.ui.Toasts
import android.app.Activity
import android.content.Intent
import android.net.Uri
import android.os.Build
import android.os.Bundle
import android.os.ParcelFileDescriptor
import java.util.concurrent.Executors

/**
 * Android share-sheet receiver (exported, so it treats every intent as untrusted input).
 *
 * - One image: copied to the PC clipboard.
 * - Any other file, or several files: saved on the PC.
 * - Text without a file: copied to the PC clipboard.
 *
 * Only `content://` URIs from other apps are read (never `file://`, never our own provider).
 * Provider access happens off the main thread. Each stream is opened as a file descriptor
 * before the activity finishes, so the share's temporary URI grant cannot expire mid-read; the
 * descriptor is then handed to [Outbound], which gives it to the Rust engine (or holds it while
 * the PC connects). Nothing is read into memory, and a share reports one summary toast.
 */
class ShareReceiverActivity : Activity() {

    companion object {
        private val io = Executors.newSingleThreadExecutor()
    }

    private class Item(val pfd: ParcelFileDescriptor, val name: String, val isImage: Boolean)

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)

        val shared = intent
        val action = shared?.action
        if (shared == null || (action != Intent.ACTION_SEND && action != Intent.ACTION_SEND_MULTIPLE)) {
            finish()
            return
        }

        val app = application as SynkApp
        if (!app.ensureEngine()) {
            Toasts.show(this, "Synk could not start")
            finish()
            return
        }

        val streams = streamUris(shared)
        val acceptable = streams.filter { UriPolicy.isAcceptable(it.scheme, it.authority) }
        if (streams.isNotEmpty() && acceptable.isEmpty()) {
            Toasts.show(this, "That item can't be shared to Synk")
            finish()
            return
        }

        if (acceptable.isEmpty()) {
            val text = shared.getCharSequenceExtra(Intent.EXTRA_TEXT)?.toString()
            if (text.isNullOrEmpty()) {
                Toasts.show(this, "Nothing to send")
                finish()
                return
            }
            io.execute {
                sendText(text)
                runOnUiThread { finish() }
            }
            return
        }

        val resolver = contentResolver
        val intentMime = shared.type.orEmpty()
        val multiple = action == Intent.ACTION_SEND_MULTIPLE
        io.execute {
            // Open everything first, while the activity (and with it the URI grant) is alive. The
            // activity stays up until the send is handed over: while it is visible Android lets the
            // app start the foreground service that connects to the PC.
            val items = acceptable.map { uri ->
                FdSender.open(resolver, uri)?.let { pfd ->
                    val mime = resolver.getType(uri) ?: intentMime
                    Item(pfd, FdSender.displayName(resolver, uri, mime), isImage = !multiple && mime.startsWith("image/"))
                }
            }
            try {
                sendAll(items)
            } finally {
                runOnUiThread { finish() }
            }
        }
    }

    private fun sendText(text: String) {
        val outcome = (application as SynkApp).outbound.send(Outgoing.Text(text, OtpExtractor.looksLikeOtp(text)))
        Toasts.show(this, ShareSummary.text(outcome, "Text copied to PC"))
    }

    // An item that could not be opened is null. Outbound owns each descriptor once it has the item.
    private fun sendAll(items: List<Item?>) {
        val first = items.firstOrNull { it != null }
        if (first == null) {
            Toasts.show(this, "Could not read the shared item")
            return
        }
        val outbound = (application as SynkApp).outbound
        val outcomes = ArrayList<Outbound.Outcome>(items.size)
        try {
            for (item in items) {
                outcomes += when {
                    item == null -> Outbound.Outcome.REJECTED
                    item.isImage -> outbound.send(Outgoing.Image(item.pfd))
                    else -> outbound.send(Outgoing.File(item.name, item.pfd))
                }
            }
        } catch (err: Exception) {
            items.drop(outcomes.size).forEach { it?.pfd?.close() }
            Toasts.show(this, "Share failed: ${err.message}")
            return
        }
        Toasts.show(this, ShareSummary.message(outcomes, first.name, first.isImage))
    }

    private fun streamUris(shared: Intent): List<Uri> =
        if (shared.action == Intent.ACTION_SEND_MULTIPLE) {
            val list = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU) {
                shared.getParcelableArrayListExtra(Intent.EXTRA_STREAM, Uri::class.java)
            } else {
                @Suppress("DEPRECATION")
                shared.getParcelableArrayListExtra(Intent.EXTRA_STREAM)
            }
            list.orEmpty()
        } else {
            val single = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU) {
                shared.getParcelableExtra(Intent.EXTRA_STREAM, Uri::class.java)
            } else {
                @Suppress("DEPRECATION")
                shared.getParcelableExtra(Intent.EXTRA_STREAM)
            }
            listOfNotNull(single)
        }
}
