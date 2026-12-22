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
 * to run after a delay, or cancels it for null; [connect] starts an engine attempt;
 * [onNotificationChanged] is called when the PCs heard changed [notificationText]. Main thread only.
 */
class AutoConnect(
    private val hostStatus: HostStatus,
    private val nowMs: () -> Long,
    private val lastHost: () -> HostFollow.Endpoint?,
    private val lastHostId: () -> String?,
    private val connected: () -> Boolean,
    private val schedule: (delayMs: Long?) -> Unit,
    private val connect: (owner: AttemptOwner, target: HostFollow.Endpoint) -> Unit,
    private val onNotificationChanged: () -> Unit,
) {
    companion object {
        /**
         * After the PC ended the session: when to look once for it among the PCs heard. Longer than
         * the engine keeps a silent PC (10 s), so a beacon from before the end is gone by then.
         */
        const val ENDED_CHECK_MS = 12_000L
    }

    /** What an automatic attempt's engine error means for the service to show. */
    data class Failure(val toast: Boolean, val hostStatusChanged: Boolean, val countsAsMiss: Boolean)

    val policy = ReconnectPolicy(nowMs)

    private val beaconBlocklist = HostFollow.BeaconBlocklist()

    // The (PC id, address) a beacon-started attempt dials, until its result.
    private var beaconTarget: Pair<String, HostFollow.Endpoint>? = null

    // Beacon addresses other than the remembered one that failed since that one was dialed: the PC
    // may beacon from an address where it can't be reached, or somebody else in its name.
    private val failedBeacons = mutableSetOf<HostFollow.Endpoint>()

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
        failedBeacons.clear()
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

    /**
     * Something waits to be sent: try now, even after reconnecting stopped, when [idle] (no
     * session, attempt or pairing retry); otherwise it waits for that one.
     */
    fun connectForSend(idle: Boolean) {
        if (!idle) return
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
     * [HostStatus.BUSY_COOLDOWN_MS] ago (then it waits out the rest). With no PC to reach (it was
     * forgotten), reconnecting stops.
     */
    fun attempt(owner: AttemptOwner, target: HostFollow.Endpoint? = lastHost()) {
        if (target == null) {
            policy.disarm()
            return
        }
        if (!policy.armed || connected()) return
        val busyWait = hostStatus.autoBlockRemainingMs(lastHostId(), target.ip, nowMs())
        if (busyWait > 0L) {
            schedule(busyWait)
            return
        }
        if (owner != AttemptOwner.BEACON_FOLLOW) beaconTarget = null
        if (target == lastHost()) failedBeacons.clear()
        absorbDisconnect = false
        connect(owner, target)
    }

    /**
     * The PCs heard now: hides the busy or replaced line of a PC no longer heard, and follows the
     * remembered PC to the address it beacons from, when [idle]. A PC that ended the session and
     * is quiet again is waited for. Returns whether a line went.
     */
    fun onHosts(seen: List<HostFollow.Seen>, idle: Boolean): Boolean {
        val linesChanged = hostStatus.hideUnheard(seen)
        val armed = policy.armed
        if (!onPcBack(seen, idle) && !(idle && onPcSilent(seen))) follow(seen, idle)
        if (linesChanged || policy.armed != armed) onNotificationChanged()
        return linesChanged
    }

    private fun isLastPcHeard(seen: List<HostFollow.Seen>): Boolean {
        val lastId = lastHostId() ?: return false
        return seen.any { it.deviceId == lastId && it.trusted && it.compatible }
    }

    /**
     * The PC that ended the session is heard again: reconnecting is on again, with an attempt now
     * or, when one can't start yet, scheduled. Returns whether it did that.
     */
    private fun onPcBack(seen: List<HostFollow.Seen>, idle: Boolean): Boolean {
        if (!policy.waitingForPc || connected() || !isLastPcHeard(seen)) return false
        policy.onPcHeard()
        if (follow(seen, idle)) return true
        if (idle && failedBeacons.isNotEmpty()) {
            // Now, not after the backoff: a PC heard only now and then may be gone by then.
            schedule(null)
            attempt(AttemptOwner.AUTO_RECONNECT)
        } else {
            schedule(policy.nextDelay())
        }
        return true
    }

    /**
     * The PC that ended the session was heard, but is not any more: back to waiting for its
     * beacon, with the one check. Returns whether it did that.
     */
    private fun onPcSilent(seen: List<HostFollow.Seen>): Boolean {
        if (connected() || isLastPcHeard(seen) || !policy.onPcSilent()) return false
        schedule(ENDED_CHECK_MS)
        return true
    }

    /**
     * The scheduled reconnect: follows the remembered PC's beacon in [seen] (a PC that moved during
     * a dial may keep beaconing without another HostsChanged), else dials its saved address, which
     * also has a turn after each dial to another address that failed. When not [idle] (a pairing
     * retry runs) it is scheduled again, after the next backoff step. After the PC ended the
     * session this only looks whether it is heard ([ENDED_CHECK_MS]).
     */
    fun retry(seen: List<HostFollow.Seen>, idle: Boolean) {
        if (onPcBack(seen, idle)) return
        if (connected() || !policy.armed || onPcSilent(seen)) return
        if (!idle) {
            schedule(policy.nextDelay())
            return
        }
        val last = lastBeaconAttemptMs
        if (last != null) {
            val wait = last + HostFollow.MIN_GAP_MS - nowMs()
            if (wait > 0L) {
                schedule(wait)
                return
            }
        }
        if (!follow(seen, idle)) attempt(AttemptOwner.AUTO_RECONNECT)
    }

    private fun follow(seen: List<HostFollow.Seen>, idle: Boolean): Boolean {
        val lastId = lastHostId() ?: return false
        val now = nowMs()
        val target = HostFollow.target(lastId, seen, policy.armed, idle, now, lastBeaconAttemptMs) { id, ip ->
            beaconBlocklist.isBlocked(id, ip, now) || hostStatus.isAutoBlocked(id, ip, now)
        } ?: return false
        if (target in failedBeacons) return false
        beaconTarget = lastId to target
        lastBeaconAttemptMs = now
        schedule(null)
        attempt(AttemptOwner.BEACON_FOLLOW, target)
        return true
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
            target?.let { beaconBlocklist.block(it.first, it.second.ip, nowMs()) }
            absorbDisconnect = true
            schedule(policy.onAttemptFailed(code, beaconFollow = true))
            return Failure(toast = false, hostStatusChanged = false, countsAsMiss = false)
        }
        if (code == "host_busy") {
            hostStatus.markBusy(targetId, targetIp, message, nowMs())
            schedule(policy.onAttemptFailed(code, beaconFollow = beacon))
            return Failure(toast = false, hostStatusChanged = true, countsAsMiss = true)
        }
        if (beacon && target != null && target.second != lastHost()) failedBeacons += target.second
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
        val delay = policy.onDisconnected(code)
        schedule(if (policy.waitingForPc) ENDED_CHECK_MS else delay)
    }
}
