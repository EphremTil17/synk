package aa.synk.clipboard

import aa.synk.SynkApp
import aa.synk.files.SynkTransferHub
import aa.synk.service.Outgoing
import aa.synk.ui.Toasts
import android.app.Activity
import android.content.Intent
import android.net.Uri
import android.os.Build
import android.os.Bundle
import java.util.concurrent.Executors

/**
 * Android share-sheet receiver (exported, so it treats every intent as untrusted input).
 *
 * - Files, one image included: sent through the transfer list ([SynkApp.hub]), where they wait
 *   for the PC without expiring. A single shared image is also put on the PC clipboard
 *   ([ShareRoute.toClipboard]); several items are only saved.
 * - Text without a file: put on the PC clipboard.
 *
 * Only `content://` URIs from other apps are read (never `file://`, never our own provider).
 * Provider access happens off the main thread. Each stream is opened before the activity
 * finishes, so the share's temporary URI grant cannot expire before the hub has kept the grant or
 * the descriptor. Nothing is read into memory, and a share reports one summary toast.
 */
class ShareReceiverActivity : Activity() {

    companion object {
        private val io = Executors.newSingleThreadExecutor()
    }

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
        val text = shared.getCharSequenceExtra(Intent.EXTRA_TEXT)?.toString()
        when (ShareRoute.of(streams.size, acceptable.size, text)) {
            ShareRoute.REFUSED -> {
                Toasts.show(this, "That item can't be shared to Synk")
                finish()
            }
            ShareRoute.NOTHING -> {
                Toasts.show(this, "Nothing to send")
                finish()
            }
            ShareRoute.TEXT -> io.execute {
                sendText(text.orEmpty())
                runOnUiThread { finish() }
            }
            ShareRoute.FILES -> {
                val resolver = contentResolver
                val intentMime = shared.type.orEmpty()
                io.execute {
                    // Open everything while the activity (and with it the URI grant) is alive. The
                    // activity stays up until the hub has the items: while it is visible Android
                    // lets the app start the foreground service that connects to the PC.
                    try {
                        val shares = acceptable.mapNotNull { uri ->
                            FdSender.open(resolver, uri)?.let { pfd ->
                                val mime = resolver.getType(uri) ?: intentMime
                                SynkTransferHub.Share(uri, FdSender.displayName(resolver, uri, mime), pfd, mime)
                            }
                        }
                        app.hub.sendShared(shares, ShareRoute.toClipboard(streams.size, shares.singleOrNull()?.mime))
                        val name = shares.firstOrNull()?.name.orEmpty()
                        Toasts.show(this, ShareSummary.files(acceptable.size, shares.size, name, app.connectedHost != null))
                    } finally {
                        runOnUiThread { finish() }
                    }
                }
            }
        }
    }

    private fun sendText(text: String) {
        val outcome = (application as SynkApp).outbound.send(Outgoing.Text(text, OtpExtractor.looksLikeOtp(text)))
        Toasts.show(this, ShareSummary.text(outcome, "Text sent to PC"))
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
