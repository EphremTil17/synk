package aa.synk.service

/**
 * The foreground service's automatic connecting, apart from Android so tests drive it with an
 * injected clock: reconnecting to the last PC after a drop ([policy]), following its beacon, and
 * holding back an address whose beacon-started attempt failed the pinned certificate (for
 * [HostFollow.REJECT_COOLDOWN_MS], silently, with reconnecting kept armed) or a PC that answered
 * `host_busy` (for [HostStatus.BUSY_COOLDOWN_MS]).
 *
 * [lastHost] and [lastHostId] are the remembered PC, which only a successful connection changes;
 * [connected] says whether a session is up; [schedule] sets the one pending automatic attempt
 * to run after a delay, or cancels it for null; [connect] starts an engine attempt. Main thread only.
 */
class AutoConnect(
    private val hostStatus: HostStatus,
    private val nowMs: () -> Long,
    private val lastHost: () -> HostFollow.Endpoint?,
    private val lastHostId: () -> String?,
    private val connected: () -> Boolean,
    private val schedule: (delayMs: Long?) -> Unit,
    private val connect: (owner: AttemptOwner, target: HostFollow.Endpoint) -> Unit,
) {
    /** What an automatic attempt's engine error means for the service to show. */
    data class Failure(val toast: Boolean, val hostStatusChanged: Boolean, val countsAsMiss: Boolean)

    val policy = ReconnectPolicy(nowMs)

    private val beaconBlocklist = HostFollow.BeaconBlocklist()

    // The (PC id, address) a beacon-started attempt dials, until its result.
    private var beaconTarget: Pair<String, String>? = null

    // A beacon attempt failed the pinned certificate: the engine's Disconnected that follows must not disarm.
    private var absorbDisconnect = false
    private var lastBeaconAttemptMs: Long? = null

    /** The ongoing notification's line ([SynkForegroundService.notificationText]) for this reconnect state. */
    fun notificationText(connectedHost: String?, noLocalNetwork: Boolean, lastHostName: String?): String =
        SynkForegroundService.notificationText(
            connectedHost,
            policy.armed,
            noLocalNetwork,
            lastHostName,
            inUse = hostStatus.messageFor(lastHostId(), lastHost()?.ip, nowMs()) != null,
        )

    /** After a process restart with a remembered PC: try it now. */
    fun resume() {
        policy.arm()
        schedule(0L)
    }

    /** A session with the PC [deviceId] at [ip] is up. */
    fun onConnected(deviceId: String?, ip: String) {
        hostStatus.clear(deviceId, ip)
        deviceId?.let { beaconBlocklist.clear(it, ip) }
        beaconTarget = null
        absorbDisconnect = false
        policy.onConnected()
        schedule(null)
    }

    /** The user started a connect: nothing automatic until the next connection. */
    fun onUserConnect() {
        schedule(null)
        policy.disarm()
        beaconTarget = null
        absorbDisconnect = false
    }

    /** Something waits to be sent: try now, even after reconnecting stopped. */
    fun connectForSend() {
        policy.arm()
        schedule(null)
        attempt(AttemptOwner.CONNECT_FOR_SEND)
    }

    /** A Wi-Fi or Ethernet network came up while nothing is in flight: try now instead of after the backoff. */
    fun onNetworkAvailable() {
        if (!policy.armed) return
        schedule(null)
        attempt(AttemptOwner.AUTO_RECONNECT)
    }

    /**
     * Starts an automatic attempt for [owner] at [target] (the remembered PC by default), unless
     * reconnecting is off, a session is up, or the PC answered `host_busy` less than
     * [HostStatus.BUSY_COOLDOWN_MS] ago (then it waits out the rest).
     */
    fun attempt(owner: AttemptOwner, target: HostFollow.Endpoint? = lastHost()) {
        val to = target ?: return
        if (!policy.armed || connected()) return
        val busyWait = hostStatus.autoBlockRemainingMs(lastHostId(), to.ip, nowMs())
        if (busyWait > 0L) {
            schedule(busyWait)
            return
        }
        if (owner != AttemptOwner.BEACON_FOLLOW) beaconTarget = null
        absorbDisconnect = false
        connect(owner, to)
    }

    /**
     * The PCs heard now: hides the busy or replaced line of a PC no longer heard, and follows the
     * remembered PC to the address it beacons from, when [idle]. Returns whether a line went.
     */
    fun onHosts(seen: List<HostFollow.Seen>, idle: Boolean): Boolean {
        val linesChanged = hostStatus.hideUnheard(seen)
        follow(seen, idle)
        return linesChanged
    }

    private fun follow(seen: List<HostFollow.Seen>, idle: Boolean) {
        val lastId = lastHostId() ?: return
        val now = nowMs()
        val target = HostFollow.target(lastId, seen, policy.armed, idle, now, lastBeaconAttemptMs) { id, ip ->
            beaconBlocklist.isBlocked(id, ip, now) || hostStatus.isAutoBlocked(id, ip, now)
        } ?: return
        beaconTarget = lastId to target.ip
        lastBeaconAttemptMs = now
        schedule(null)
        attempt(AttemptOwner.BEACON_FOLLOW, target)
    }

    /**
     * An automatic attempt by [owner] to the PC [targetId] at [targetIp] ended with engine error
     * [code] and [message]. Schedules the next attempt.
     */
    fun onAttemptFailed(owner: AttemptOwner, code: String, message: String, targetId: String?, targetIp: String?): Failure {
        val beacon = owner == AttemptOwner.BEACON_FOLLOW
        val target = beaconTarget
        beaconTarget = null
        if (beacon && ReconnectPolicy.isIdentityMismatch(code)) {
            target?.let { beaconBlocklist.block(it.first, it.second, nowMs()) }
            absorbDisconnect = true
            schedule(policy.onAttemptFailed(code, beaconFollow = true))
            return Failure(toast = false, hostStatusChanged = false, countsAsMiss = false)
        }
        if (code == "host_busy") {
            hostStatus.markBusy(targetId, targetIp, message, nowMs())
            schedule(policy.onAttemptFailed(code, beaconFollow = beacon))
            return Failure(toast = false, hostStatusChanged = true, countsAsMiss = true)
        }
        hostStatus.clear(targetId, targetIp)
        schedule(policy.onAttemptFailed(code, beaconFollow = beacon))
        return Failure(ReconnectPolicy.shouldToast(code, automaticAttempt = true, beaconFollow = beacon), hostStatusChanged = false, countsAsMiss = true)
    }

    /**
     * The engine's `Disconnected` [code]. The one that follows a silent beacon identity failure
     * (`peer_mismatch`, or `rejected` after `handshake_rejected`) keeps the retry already scheduled.
     */
    fun onDisconnected(code: String) {
        if (absorbDisconnect && (code == "peer_mismatch" || code == "rejected")) {
            absorbDisconnect = false
            return
        }
        schedule(policy.onDisconnected(code))
    }
}
