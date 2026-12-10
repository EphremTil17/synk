package aa.synk.service

import aa.synk.SynkApp
import aa.synk.nativebridge.SynkNative
import aa.synk.ui.Toasts
import android.os.Handler
import android.os.Looper
import android.os.ParcelFileDescriptor
import android.os.SystemClock
import java.util.concurrent.Executors

/** What a zero-tap channel wants on the PC. A file or image owns its file descriptor. */
sealed class Outgoing {
    class Text(val text: String, val sensitive: Boolean) : Outgoing()
    class Image(val pfd: ParcelFileDescriptor) : Outgoing()
    class File(val name: String, val pfd: ParcelFileDescriptor) : Outgoing()

    fun close() {
        when (this) {
            is Image -> pfd.close()
            is File -> pfd.close()
            is Text -> Unit
        }
    }
}

/**
 * The one way the share sheet, the clipboard grabber and "Copy to PC" put something on the PC.
 * With a session up it goes straight to the engine. Without one (after a reboot or process
 * death) and with a paired PC known, it waits in a small queue while the service connects to
 * that PC, and [flush] sends it when the connection is up. Waiting items expire after
 * [PENDING_TTL_MS], close their descriptors and are reported once.
 *
 * Every function is safe to call from any thread, but provider I/O must not happen on the main one.
 */
class Outbound(private val app: SynkApp) {

    enum class Outcome { SENT, PENDING, TOO_LARGE, NO_PC, REJECTED }

    companion object {
        const val MAX_IMAGE_BYTES = 32L * 1024 * 1024
        const val MAX_FILE_BYTES = 4096L * 1024 * 1024
        const val MAX_PENDING = 8
        const val PENDING_TTL_MS = 10_000L
        private const val EXPIRY_SLACK_MS = 50L

        private val io = Executors.newSingleThreadExecutor()
    }

    private val main = Handler(Looper.getMainLooper())
    private val queue = PendingQueue<Outgoing>(MAX_PENDING, PENDING_TTL_MS, SystemClock::elapsedRealtime) { it.close() }
    private val expire = Runnable { expirePending() }
    private val deliverLock = Any()

    /** Sends [item] now, or queues it until the service has connected to the paired PC. */
    fun send(item: Outgoing): Outcome {
        if (!app.ensureEngine()) {
            item.close()
            return Outcome.REJECTED
        }
        if (tooLarge(item)) {
            item.close()
            return Outcome.TOO_LARGE
        }
        if (app.connectedHost != null) {
            // Anything queued earlier goes first, so the PC always ends on the newest item.
            synchronized(deliverLock) {
                deliverQueued()
                return deliver(item)
            }
        }
        if (!app.lastHostIsPaired()) {
            item.close()
            return Outcome.NO_PC
        }
        if (!queue.offer(item)) {
            item.close()
            return Outcome.REJECTED
        }
        scheduleExpiry()
        SynkForegroundService.start(app, SynkForegroundService.ACTION_CONNECT_FOR_SEND)
        // The connection may have come up between the check above and the offer.
        if (app.connectedHost != null) flush()
        return Outcome.PENDING
    }

    /** Called when a session is up: sends everything that is still waiting. */
    fun flush() {
        io.execute { synchronized(deliverLock) { deliverQueued() } }
    }

    // Caller holds deliverLock, so queued items and a send that arrives meanwhile never overtake each other.
    private fun deliverQueued() {
        val items = queue.takeLive()
        if (items.isEmpty()) return
        val failed = items.count { deliver(it) != Outcome.SENT }
        Toasts.show(
            app,
            if (failed == 0) "Sent to PC" else "Couldn't send $failed of ${items.size} to the PC",
        )
    }

    private fun tooLarge(item: Outgoing): Boolean = when (item) {
        is Outgoing.Image -> item.pfd.statSize > MAX_IMAGE_BYTES
        is Outgoing.File -> item.pfd.statSize > MAX_FILE_BYTES
        is Outgoing.Text -> false
    }

    // statSize is -1 when the provider cannot say; the engine then enforces the limit while reading.
    // The engine owns a descriptor from the moment it is detached, whatever it returns.
    private fun deliver(item: Outgoing): Outcome {
        val sent = when (item) {
            is Outgoing.Text -> SynkNative.sendClipboardText(item.text, item.sensitive)
            is Outgoing.Image -> {
                val size = item.pfd.statSize
                SynkNative.sendImageFd(item.pfd.detachFd(), size)
            }
            is Outgoing.File -> {
                val size = item.pfd.statSize
                SynkNative.sendFileFd(item.name, item.pfd.detachFd(), size)
            }
        }
        return if (sent) Outcome.SENT else Outcome.REJECTED
    }

    private fun scheduleExpiry() {
        main.removeCallbacks(expire)
        val wait = queue.msUntilNextExpiry() ?: return
        main.postDelayed(expire, wait + EXPIRY_SLACK_MS)
    }

    private fun expirePending() {
        val expired = queue.purgeExpired()
        if (expired > 0) {
            Toasts.show(
                app,
                if (expired == 1) "Couldn't send to the PC: it did not connect in time"
                else "Couldn't send $expired items to the PC: it did not connect in time",
            )
        }
        scheduleExpiry()
    }
}
