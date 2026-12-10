package aa.synk.service

/**
 * Remembers which transfers have a progress notification up and when it was last posted on the
 * monotonic millisecond clock [nowMs], so progress is posted at most once per [minIntervalMs] for
 * each transfer. Android drops notification updates that come too fast, so the engine's
 * four-per-second progress is thinned out here. Main thread only.
 */
class ProgressThrottle(private val minIntervalMs: Long, private val nowMs: () -> Long) {

    private val postedAt = HashMap<Int, Long>()

    /** Returns whether a progress notification for [id] may be posted now, and counts it as posted when so. */
    fun allow(id: Int): Boolean {
        val now = nowMs()
        val last = postedAt[id]
        if (last != null && now - last < minIntervalMs) return false
        postedAt[id] = now
        return true
    }

    /** [id] has no progress notification any more. */
    fun forget(id: Int) {
        postedAt.remove(id)
    }

    /** Removes and returns every id that has a progress notification up. */
    fun takeAll(): List<Int> {
        val ids = postedAt.keys.toList()
        postedAt.clear()
        return ids
    }
}
