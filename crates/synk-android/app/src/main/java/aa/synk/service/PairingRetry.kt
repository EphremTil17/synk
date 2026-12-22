package aa.synk.service

import aa.synk.ConnectHelp

/**
 * The quiet retry after a PC refused a pairing because it was not in pairing mode
 * (`pairing_closed`): one attempt [RETRY_MS] after the last one ended, so at most one is in flight,
 * for [WINDOW_MS]. It stops on success, a pairing prompt, [cancel] (the user cancelled or started
 * another connect), or another kind of failure; when the window runs out [onExpired] is called.
 * [state] is what the user sees meanwhile; [onChange] is called when it changes.
 */
class PairingRetry(
    private val ticker: Ticker,
    private val connect: (Target) -> Unit,
    private val onChange: () -> Unit,
    private val onExpired: (Target) -> Unit,
) {

    data class Target(val ip: String, val port: Int, val pcName: String)

    companion object {
        const val RETRY_MS = 2_000L
        const val WINDOW_MS = 120_000L
    }

    var state: ConnectHelp.PairingClosed? = null
        private set

    /** Whether an attempt this retry started has not reported back yet. */
    var attemptInFlight = false
        private set

    private var staleInFlight = false
    private var target: Target? = null

    private val attempt = Runnable { attemptNow() }
    private val expire = Runnable {
        val ended = target
        stop(keepInFlight = true)
        staleInFlight = false
        if (ended != null) onExpired(ended)
    }

    /** A user's pairing attempt to [target] was refused: starts the retry, replacing any running one. */
    fun start(target: Target) {
        stop(keepInFlight = false)
        staleInFlight = false
        this.target = target
        ticker.post(WINDOW_MS, expire)
        ticker.post(RETRY_MS, attempt)
        setState(ConnectHelp.PairingClosed(target.pcName))
    }

    /**
     * The attempt in flight failed with engine error [code]. A refusal or a network error tries
     * again after [RETRY_MS]; anything else needs the user and ends the retry. Returns false when
     * the user must be told why it ended (not after the window ran out: [onExpired] told them).
     */
    fun onAttemptEnded(code: String): Boolean {
        attemptInFlight = false
        if (target == null) return true
        if (code == "pairing_closed" || code == "io") {
            ticker.post(RETRY_MS, attempt)
            return true
        }
        stop(keepInFlight = false)
        return false
    }

    /**
     * Handles an engine `Error` [code] for a retry attempt (active, ended by the window, or
     * cancelled while in flight). Returns true when this retry absorbed the error, so the service
     * must neither start a new retry nor toast it; false when the user must be told, as for a
     * connect they started.
     */
    fun onEngineError(code: String): Boolean {
        if (!ReconnectPolicy.endsConnectAttempt(code)) return false
        if (attemptInFlight) return onAttemptEnded(code)
        if (staleInFlight) {
            staleInFlight = false
            return true
        }
        return false
    }

    /**
     * The user cancelled, connected elsewhere, or the PC answered: stops at once. Set
     * [swallowInFlight] when cancelling without starting a new connection (the user tapped Cancel),
     * so one already-running engine attempt cannot restart the retry or toast when it finishes.
     */
    fun cancel(swallowInFlight: Boolean = false) {
        val wasInFlight = attemptInFlight
        stop(keepInFlight = false)
        staleInFlight = swallowInFlight && wasInFlight
    }

    private fun attemptNow() {
        val goal = target ?: return
        if (attemptInFlight) return
        attemptInFlight = true
        connect(goal)
    }

    // An attempt still in flight when the window closes is swallowed when it reports back.
    private fun stop(keepInFlight: Boolean) {
        ticker.cancel(attempt)
        ticker.cancel(expire)
        target = null
        if (!keepInFlight) attemptInFlight = false
        setState(null)
    }

    private fun setState(next: ConnectHelp.PairingClosed?) {
        if (next == state) return
        state = next
        onChange()
    }
}
