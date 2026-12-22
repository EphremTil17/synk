package aa.synk.service

/**
 * Decides when to reconnect to the last host after the link drops.
 *
 * Reconnecting is armed by a successful connection and disarmed by anything that means "stop":
 * a user disconnect, a replaced or rejected session, a PC whose identity does not match. A PC that
 * ended the session (Synk quit there) stops the retries too, but [waitingForPc] stays set, so the
 * phone connects once it hears that PC again; its retries then last only while that PC is heard
 * ([onPcHeard], [onPcSilent]). Retries back off 1, 2, 4 ... up to [MAX_DELAY_MS]. A connection resets
 * the backoff only after it has stayed up for [STABLE_LINK_MS]: two phones that keep evicting each
 * other (or a PC that drops every session at once) therefore slow down instead of looping at 1 s.
 * A connection the user starts disarms it until the next successful connection.
 *
 * [nowMs] is a monotonic millisecond clock, injected so tests control time.
 */
class ReconnectPolicy(private val nowMs: () -> Long = { System.nanoTime() / 1_000_000L }) {

    companion object {
        private const val MAX_DELAY_MS = 30_000L
        const val BUSY_DELAY_MS = 60_000L
        private const val STABLE_LINK_MS = 10_000L
        private const val NOT_UP = -1L

        // Errors that need the user to act; retrying cannot fix them.
        private val NEEDS_USER = setOf("pairing_required", "handshake_rejected", "pairing_closed", "pairing_failed", "peer_mismatch")

        /** Whether [code] indicates the reached endpoint failed pinned-certificate verification. */
        fun isIdentityMismatch(code: String): Boolean = code == "peer_mismatch" || code == "handshake_rejected"

        /**
         * Whether an engine error is worth a toast. Errors from our own background retries stay
         * silent (the PC is usually just off or asleep) unless they need the user to act, and an
         * error the connection help already explains on screen ([shownAsHelp]) is said there only.
         * Identity warnings (`peer_mismatch`) appear only for a user-started connect, and a
         * beacon-triggered identity mismatch is always silent.
         */
        fun shouldToast(
            code: String,
            automaticAttempt: Boolean,
            shownAsHelp: Boolean = false,
            beaconFollow: Boolean = false,
        ): Boolean {
            if (shownAsHelp) return false
            if (code == "peer_mismatch") return !automaticAttempt
            if (beaconFollow && code == "handshake_rejected") return false
            return !automaticAttempt || code in NEEDS_USER
        }

        /**
         * Whether an engine error ends a connection attempt. Others (a clipboard send while
         * disconnected reports `not_connected`) can arrive during a retry and must not end it.
         */
        fun endsConnectAttempt(code: String): Boolean = code != "not_connected"
    }

    var armed: Boolean = false
        private set

    /** The PC ended the session: no retries until its beacon is heard. Never set while [armed]. */
    var waitingForPc: Boolean = false
        private set

    // Armed only because the PC that ended the session was heard again.
    private var whileHeard = false

    private var attempt = 0
    private var upSinceMs = NOT_UP

    /** Starts retrying without a connection, for a process that restarts while a host is remembered. */
    fun arm() {
        armed = true
        waitingForPc = false
        whileHeard = false
    }

    /** The PC that ended the session is heard again: retries are on until [onPcSilent]. */
    fun onPcHeard() {
        arm()
        whileHeard = true
    }

    /**
     * The last PC is not heard. Goes back to [waitingForPc] when only its beacon had started the
     * retries, and returns whether it did; retries after a drop go on.
     */
    fun onPcSilent(): Boolean {
        if (!armed || !whileHeard) return false
        armed = false
        waitingForPc = true
        return true
    }

    fun onConnected() {
        arm()
        upSinceMs = nowMs()
    }

    fun disarm() {
        armed = false
        waitingForPc = false
    }

    /** Returns the delay before the next attempt, or null when nothing should be retried. */
    fun onDisconnected(code: String): Long? {
        if (code != "timeout" && code != "error") {
            val ended = code == "host_closed" && (armed || waitingForPc)
            disarm()
            waitingForPc = ended
            return null
        }
        return nextDelay()
    }

    /**
     * An attempt we started failed with an engine error code; same rules as [onDisconnected], except
     * a beacon-follow attempt that hit an unverified endpoint (`peer_mismatch` /
     * `handshake_rejected`) keeps reconnecting armed.
     */
    fun onAttemptFailed(code: String, beaconFollow: Boolean = false): Long? {
        if (code == "host_busy") {
            val delay = nextDelay() ?: return null
            return maxOf(delay, BUSY_DELAY_MS)
        }
        if (beaconFollow && isIdentityMismatch(code)) return nextDelay()
        if (code in NEEDS_USER) {
            armed = false
            return null
        }
        return nextDelay()
    }

    /** The delay before the next attempt, one backoff step further on; null when disarmed. */
    fun nextDelay(): Long? {
        if (upSinceMs != NOT_UP && nowMs() - upSinceMs >= STABLE_LINK_MS) attempt = 0
        upSinceMs = NOT_UP
        if (!armed) return null
        val delay = (1_000L shl attempt.coerceAtMost(5)).coerceAtMost(MAX_DELAY_MS)
        attempt++
        return delay
    }
}
