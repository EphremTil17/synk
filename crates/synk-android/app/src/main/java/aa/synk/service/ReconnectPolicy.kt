package aa.synk.service

/**
 * Decides when to reconnect to the last host after the link drops.
 *
 * Reconnecting is armed by a successful connection and disarmed by anything that means "stop":
 * a user disconnect, a replaced or rejected session, a PC that ended the session or whose
 * identity does not match. Retries back off 1, 2, 4 ... up to [MAX_DELAY_MS]. A connection resets
 * the backoff only after it has stayed up for [STABLE_LINK_MS]: two phones that keep evicting each
 * other (or a PC that drops every session at once) therefore slow down instead of looping at 1 s.
 * A connection the user starts disarms it until the next successful connection.
 *
 * [nowMs] is a monotonic millisecond clock, injected so tests control time.
 */
class ReconnectPolicy(private val nowMs: () -> Long = { System.nanoTime() / 1_000_000L }) {

    companion object {
        private const val MAX_DELAY_MS = 30_000L
        private const val STABLE_LINK_MS = 10_000L
        private const val NOT_UP = -1L

        // Errors that need the user to act; retrying cannot fix them.
        private val NEEDS_USER = setOf("pairing_required", "handshake_rejected", "pairing_failed", "peer_mismatch")

        /**
         * Whether an engine error is worth a toast. Errors from our own background retries stay
         * silent (the PC is usually just off or asleep) unless they need the user to act.
         */
        fun shouldToast(code: String, automaticAttempt: Boolean): Boolean =
            !automaticAttempt || code in NEEDS_USER

        /**
         * Whether an engine error ends a connection attempt. Others (a clipboard send while
         * disconnected reports `not_connected`) can arrive during a retry and must not end it.
         */
        fun endsConnectAttempt(code: String): Boolean = code != "not_connected"
    }

    var armed: Boolean = false
        private set

    private var attempt = 0
    private var upSinceMs = NOT_UP

    /** Starts retrying without a connection, for a process that restarts while a host is remembered. */
    fun arm() {
        armed = true
    }

    fun onConnected() {
        armed = true
        upSinceMs = nowMs()
    }

    fun disarm() {
        armed = false
    }

    /** Returns the delay before the next attempt, or null when nothing should be retried. */
    fun onDisconnected(code: String): Long? {
        if (code != "timeout" && code != "error") {
            armed = false
            return null
        }
        return nextDelay()
    }

    /** An attempt we started failed with an engine error code; same rules as [onDisconnected]. */
    fun onAttemptFailed(code: String): Long? {
        if (code in NEEDS_USER) {
            armed = false
            return null
        }
        return nextDelay()
    }

    private fun nextDelay(): Long? {
        if (upSinceMs != NOT_UP && nowMs() - upSinceMs >= STABLE_LINK_MS) attempt = 0
        upSinceMs = NOT_UP
        if (!armed) return null
        val delay = (1_000L shl attempt.coerceAtMost(5)).coerceAtMost(MAX_DELAY_MS)
        attempt++
        return delay
    }
}
