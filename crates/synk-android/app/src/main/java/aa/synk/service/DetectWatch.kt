package aa.synk.service

import aa.synk.ConnectHelp

/** What the phone knows about its networks when it looks for a PC. */
data class NetFacts(
    /** Wi-Fi (or Ethernet) is connected. */
    val localNetwork: Boolean,
    /** This phone shares its connection as a hotspot (or by USB or Bluetooth tethering). */
    val hotspot: Boolean,
    val vpn: Boolean,
    /** Android's local-network permission is granted (always true before Android 17). */
    val permitted: Boolean,
)

/**
 * Says why no PC is found while the user is looking for one ([setSearching]: Devices or the
 * trackpad on screen with no PC connected). A denied permission and no local network show at
 * once; otherwise no PC seen for [NO_BEACON_MS] (a beacon clears it), or connect attempts failing
 * on the network for [UNREACHABLE_MS] since the first of them started, give [ConnectHelp.Reason.NOTHING_FOUND]
 * ([ConnectHelp.Reason.VPN] when a VPN is active). [probe] is read on each change; [onChange] is
 * called when [reason] changes.
 */
class DetectWatch(
    private val ticker: Ticker,
    private val probe: () -> NetFacts,
    private val onChange: () -> Unit,
) {

    companion object {
        const val NO_BEACON_MS = 8_000L
        const val UNREACHABLE_MS = 10_000L
        private const val NONE = Long.MIN_VALUE
    }

    var help: ConnectHelp.NotDetecting? = null
        private set

    val reason: ConnectHelp.Reason? get() = help?.reason

    private var searching = false
    private var hostsSeen = false
    private var quietSinceMs = 0L
    private var attemptStartMs = NONE
    private var failingSinceMs = NONE

    // A blocking reason was shown last: the wait for beacons starts again once it is gone.
    private var blocked = false

    private val check = Runnable { evaluate() }

    fun setSearching(value: Boolean) {
        if (value && !searching) {
            quietSinceMs = ticker.nowMs()
            attemptStartMs = NONE
            failingSinceMs = NONE
            blocked = false
        }
        searching = value
        evaluate()
    }

    /**
     * The engine lists [count] PCs heard recently. [targetBeacon] is true when a fresh beacon
     * from the PC being reached arrived, clearing any "known PC unreachable" mark.
     */
    fun onHosts(count: Int, targetBeacon: Boolean = count > 0 && !hostsSeen) {
        val seen = count > 0
        if (!seen && hostsSeen) quietSinceMs = ticker.nowMs()
        hostsSeen = seen
        if (targetBeacon) {
            attemptStartMs = NONE
            failingSinceMs = NONE
        }
        evaluate()
    }

    fun onAttemptStarted() {
        if (failingSinceMs == NONE) attemptStartMs = ticker.nowMs()
    }

    /** A connect attempt failed; [network] when the PC could not be reached at all (`io`). */
    fun onAttemptFailed(network: Boolean) {
        if (network) {
            if (failingSinceMs == NONE) failingSinceMs = if (attemptStartMs != NONE) attemptStartMs else ticker.nowMs()
        } else {
            attemptStartMs = NONE
            failingSinceMs = NONE
        }
        evaluate()
    }

    fun onConnected() {
        attemptStartMs = NONE
        failingSinceMs = NONE
        evaluate()
    }

    /** The networks may have changed. */
    fun refresh() = evaluate()

    private fun evaluate() {
        ticker.cancel(check)
        val next = compute()
        if (next != help) {
            help = next
            onChange()
        }
    }

    private fun compute(): ConnectHelp.NotDetecting? {
        if (!searching) return null
        val facts = probe()
        val now = ticker.nowMs()
        val block = if (!hostsSeen) {
            when {
                !facts.permitted -> ConnectHelp.Reason.PERMISSION_DENIED
                !facts.localNetwork && !facts.hotspot -> ConnectHelp.Reason.NO_LOCAL_NETWORK
                else -> null
            }
        } else {
            null
        }
        if (block != null) {
            blocked = true
            return ConnectHelp.NotDetecting(block, facts.hotspot)
        }
        if (blocked) {
            blocked = false
            quietSinceMs = now
        }
        var wait = Long.MAX_VALUE
        var lost = false
        if (!hostsSeen) {
            val left = quietSinceMs + NO_BEACON_MS - now
            if (left <= 0) lost = true else wait = left
        }
        if (failingSinceMs != NONE) {
            val left = failingSinceMs + UNREACHABLE_MS - now
            if (left <= 0) lost = true else wait = minOf(wait, left)
        }
        if (!lost) {
            if (wait != Long.MAX_VALUE) ticker.post(wait, check)
            return null
        }
        val reason = if (facts.vpn) ConnectHelp.Reason.VPN else ConnectHelp.Reason.NOTHING_FOUND
        return ConnectHelp.NotDetecting(reason, facts.hotspot)
    }
}
