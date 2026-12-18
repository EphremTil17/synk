package aa.synk.service

/**
 * Tracks per-PC busy/replaced messages shown on the Devices screen and enforces the 60 s
 * cooldown before automatic attempts retry a PC that answered `host_busy`. A line shows for at
 * most [LINE_MS], and goes sooner when the PC connects or is no longer heard. Bounded to
 * [maxEntries] (oldest evicted first). Main thread only.
 */
class HostStatus(
    private val cooldownMs: Long = BUSY_COOLDOWN_MS,
    private val maxEntries: Int = 32,
) {
    companion object {
        const val BUSY_COOLDOWN_MS = 60_000L

        /** How long a busy or replaced line stays on Devices at most. */
        const val LINE_MS = 5L * 60_000L
        private const val HIDDEN = Long.MIN_VALUE
    }

    private data class Entry(
        val deviceId: String?,
        val ip: String?,
        val message: String,
        val shownUntilMs: Long,
        val blockedUntilMs: Long,
    )

    private val entries = LinkedHashMap<String, Entry>()

    /** Records a `host_busy` answer for the targeted PC and starts its automatic-attempt cooldown. */
    fun markBusy(deviceId: String?, ip: String?, message: String, nowMs: Long) {
        val text = message.ifBlank { ErrorText.describe("host_busy", "") }
        put(deviceId, ip, text, nowMs + LINE_MS, nowMs + cooldownMs)
    }

    /** Records that another phone took over [pcName] and returns the message to display. */
    fun markReplaced(deviceId: String?, ip: String?, pcName: String, nowMs: Long): String {
        val text = ErrorText.replaced(pcName)
        put(deviceId, ip, text, nowMs + LINE_MS, nowMs)
        return text
    }

    /** Returns the status message to show on the PC's Devices row, or null when none applies. */
    fun messageFor(deviceId: String?, ip: String?, nowMs: Long): String? =
        find(deviceId, ip)?.takeIf { nowMs < it.shownUntilMs }?.message

    /** Hides the line of every PC not in [seen] (its beacon is gone). Returns whether a line went. */
    fun hideUnheard(seen: List<HostFollow.Seen>): Boolean {
        var changed = false
        for (entry in entries.entries) {
            val e = entry.value
            val heard = if (e.deviceId != null) seen.any { it.deviceId == e.deviceId } else seen.any { it.ip == e.ip }
            if (heard || e.shownUntilMs == HIDDEN) continue
            entry.setValue(e.copy(shownUntilMs = HIDDEN))
            changed = true
        }
        return changed
    }

    /** Whether automatic attempts to this PC are still inside the `host_busy` cooldown at [nowMs]. */
    fun isAutoBlocked(deviceId: String?, ip: String?, nowMs: Long): Boolean =
        autoBlockRemainingMs(deviceId, ip, nowMs) > 0L

    /** Remaining milliseconds in the `host_busy` cooldown for this PC at [nowMs], or 0. */
    fun autoBlockRemainingMs(deviceId: String?, ip: String?, nowMs: Long): Long {
        val entry = find(deviceId, ip) ?: return 0L
        return (entry.blockedUntilMs - nowMs).coerceAtLeast(0L)
    }

    /** Clears any stored busy/replaced status for this PC (e.g. on connect, forget, or other error). */
    fun clear(deviceId: String?, ip: String?) {
        val id = deviceId?.takeIf { it.isNotBlank() }
        val addr = ip?.takeIf { it.isNotBlank() }
        if (id == null && addr == null) return
        val it = entries.entries.iterator()
        while (it.hasNext()) {
            val e = it.next().value
            if ((id != null && e.deviceId == id) || (addr != null && e.ip == addr)) it.remove()
        }
    }

    private fun put(deviceId: String?, ip: String?, message: String, shownUntilMs: Long, blockedUntilMs: Long) {
        val id = deviceId?.takeIf { it.isNotBlank() }
        val addr = ip?.takeIf { it.isNotBlank() }
        val key = id ?: addr ?: return
        clear(id, addr)
        entries[key] = Entry(id, addr, message, shownUntilMs, blockedUntilMs)
        while (entries.size > maxEntries) {
            val oldest = entries.keys.first()
            entries.remove(oldest)
        }
    }

    private fun find(deviceId: String?, ip: String?): Entry? {
        val id = deviceId?.takeIf { it.isNotBlank() }
        if (id != null) {
            entries[id]?.let { return it }
        }
        val addr = ip?.takeIf { it.isNotBlank() } ?: return null
        entries[addr]?.let { return it }
        return entries.values.firstOrNull { it.ip == addr }
    }
}
