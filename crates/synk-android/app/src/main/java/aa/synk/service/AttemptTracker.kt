package aa.synk.service

/** Who started a connection attempt in the engine. */
enum class AttemptOwner {
    PAIRING_RETRY,
    AUTO_RECONNECT,
    BEACON_FOLLOW,
    USER_CONNECT,
    CONNECT_FOR_SEND,
    ;

    /** Whether this attempt was started directly by the user (`Hello.features` bit 0). */
    val userInitiated: Boolean get() = this == USER_CONNECT
}

/** Identifies one specific connection attempt so a late engine result credits only its own owner. */
data class AttemptToken(val id: Long, val owner: AttemptOwner)

/**
 * Single source of truth for the one connection attempt in flight in the engine.
 *
 * Starting an attempt replaces any earlier one and invokes [onReplaced] at once so the replaced
 * owner clears its in-flight state immediately. Engine results ([onConnected], [onError]) are
 * credited only to the attempt that is [current]; any result for a replaced or finished token is
 * ignored.
 */
class AttemptTracker(
    private val onReplaced: (AttemptToken) -> Unit = {},
) {
    private var nextId = 0L

    @Volatile
    var current: AttemptToken? = null
        private set

    /** True while an attempt is in flight. */
    val inFlight: Boolean get() = current != null

    /** True while the attempt in flight belongs to [owner]. */
    fun isInFlight(owner: AttemptOwner): Boolean = current?.owner == owner

    /** Starts a new attempt for [owner], replacing any earlier one and notifying [onReplaced]. */
    @Synchronized
    fun begin(owner: AttemptOwner): AttemptToken {
        val replaced = current
        val token = AttemptToken(++nextId, owner)
        current = token
        if (replaced != null) onReplaced(replaced)
        return token
    }

    /**
     * Begins an attempt for [owner] and invokes [connectHost] with `userInitiated` set only for
     * [AttemptOwner.USER_CONNECT].
     */
    fun start(
        owner: AttemptOwner,
        ip: String,
        port: Int,
        pairingMode: Boolean,
        connectHost: (ip: String, port: Int, pairingMode: Boolean, userInitiated: Boolean) -> Unit,
    ): AttemptToken {
        val token = begin(owner)
        connectHost(ip, port, pairingMode, owner.userInitiated)
        return token
    }

    /**
     * Records a `Connected` event associated with [token]. Returns the credited owner when [token]
     * matches [current], or null when [token] is stale (replaced or already finished). A null
     * [token] (unsolicited event when nothing was tracked) clears [current] and returns null.
     */
    @Synchronized
    fun onConnected(token: AttemptToken?): AttemptOwner? {
        if (token == null) {
            current = null
            return null
        }
        if (current != token) return null
        current = null
        return token.owner
    }

    /**
     * Records an engine `Error` with [code] associated with [token]. Errors that do not end a
     * connect attempt (such as `not_connected`) leave [current] untouched and return null. An
     * attempt-ending error credits [token]'s owner and clears [current] only if [token] is still
     * [current]; late errors from replaced attempts are ignored.
     */
    @Synchronized
    fun onError(token: AttemptToken?, code: String): AttemptOwner? {
        if (!ReconnectPolicy.endsConnectAttempt(code)) return null
        if (token == null || current != token) return null
        current = null
        return token.owner
    }

    /**
     * Records a `Disconnected` event with [code] associated with [token]. Clears [current] unless a
     * newer attempt has already replaced [token]. A `switched` disconnect ends the session that the
     * current attempt replaced, and the engine sends it after that attempt began, so it never clears it.
     */
    @Synchronized
    fun onDisconnected(token: AttemptToken?, code: String) {
        if (code == "switched") return
        if (token == null || current == token) current = null
    }

    /** Clears any active attempt (e.g. user cancelled without starting another connect). */
    @Synchronized
    fun clear() {
        current = null
    }
}
