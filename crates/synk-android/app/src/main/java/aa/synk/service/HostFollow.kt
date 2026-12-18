package aa.synk.service

/**
 * Reconnects to the PC this phone was connected to as soon as it is heard: at its remembered
 * address instead of waiting out the backoff, and at another address when it moved network or
 * onto the phone's hotspot. Safe because a paired PC's certificate is pinned: a different machine
 * at that address fails the handshake.
 */
object HostFollow {

    /** Beacons start at most one attempt per this long, so a flapping beacon cannot flood the PC. */
    const val MIN_GAP_MS = 2_000L

    /** How long a `(deviceId, ip)` that failed pinned-cert verification on beacon-follow is ignored. */
    const val REJECT_COOLDOWN_MS = 5L * 60_000L

    /**
     * Remembers `(deviceId, ip)` pairs whose beacon-triggered attempt failed certificate
     * verification, so a forged beacon cannot repeatedly derail reconnection. Bounded to
     * [maxEntries] (oldest evicted first).
     */
    class BeaconBlocklist(
        private val ttlMs: Long = REJECT_COOLDOWN_MS,
        private val maxEntries: Int = 64,
    ) {
        private val blockedUntil = LinkedHashMap<Pair<String, String>, Long>()

        fun block(deviceId: String, ip: String, nowMs: Long) {
            prune(nowMs)
            val key = deviceId to ip
            blockedUntil.remove(key)
            blockedUntil[key] = nowMs + ttlMs
            while (blockedUntil.size > maxEntries) {
                val oldest = blockedUntil.keys.first()
                blockedUntil.remove(oldest)
            }
        }

        fun isBlocked(deviceId: String, ip: String, nowMs: Long): Boolean {
            val key = deviceId to ip
            val until = blockedUntil[key] ?: return false
            if (nowMs >= until) {
                blockedUntil.remove(key)
                return false
            }
            return true
        }

        fun clear(deviceId: String, ip: String) {
            blockedUntil.remove(deviceId to ip)
        }

        private fun prune(nowMs: Long) {
            val it = blockedUntil.entries.iterator()
            while (it.hasNext()) {
                if (nowMs >= it.next().value) it.remove()
            }
        }
    }

    /** A PC heard on the network, from the engine's `discovered_hosts`. */
    data class Seen(
        val deviceId: String,
        val ip: String,
        val port: Int,
        val trusted: Boolean,
        val compatible: Boolean,
        val name: String = "",
    )

    data class Endpoint(val ip: String, val port: Int)

    /** A pinned PC from the engine's `trusted_hosts`. */
    data class TrustedHost(val deviceId: String, val deviceName: String, val ip: String)

    /**
     * Picks the pinned device id for a completed connection to [hostName] at [hostIp], or null
     * when no trusted host matches unambiguously.
     */
    fun resolveLastHostId(
        trusted: List<TrustedHost>,
        hostIp: String,
        hostName: String,
        preferredId: String? = null,
    ): String? {
        if (!preferredId.isNullOrEmpty()) {
            trusted.firstOrNull { it.deviceId == preferredId }?.let { return it.deviceId }
        }
        val matches = trusted.filter { it.ip == hostIp && it.deviceName == hostName && it.deviceId.isNotEmpty() }
        return matches.singleOrNull()?.deviceId
    }

    /**
     * Where to connect now, or null. Only while the phone [wantsLink] (reconnecting is armed) and
     * is [idle] (not connected, no attempt in flight), at least [MIN_GAP_MS] after the last
     * beacon-started attempt ([lastTriggerMs], null for none), and only for the last PC ([lastId])
     * when it is paired and speaks this protocol, at whatever address it is heard.
     */
    fun target(
        lastId: String?,
        seen: List<Seen>,
        wantsLink: Boolean,
        idle: Boolean,
        nowMs: Long,
        lastTriggerMs: Long?,
        blocked: (deviceId: String, ip: String) -> Boolean = { _, _ -> false },
    ): Endpoint? {
        if (!wantsLink || !idle || lastId == null) return null
        if (lastTriggerMs != null && nowMs - lastTriggerMs < MIN_GAP_MS) return null
        val host = seen.firstOrNull {
            it.deviceId == lastId && it.trusted && it.compatible && !blocked(it.deviceId, it.ip)
        } ?: return null
        return Endpoint(host.ip, host.port)
    }
}
