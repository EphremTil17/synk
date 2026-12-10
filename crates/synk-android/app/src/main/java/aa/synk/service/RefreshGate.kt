package aa.synk.service

/**
 * Lets a burst of triggers become one refresh: at most one is pending at any time and two
 * refreshes start at least [minIntervalMs] apart on the monotonic millisecond clock [nowMs].
 * It holds a flag and a timestamp, never a queue, so a flood of triggers costs nothing.
 */
class RefreshGate(private val minIntervalMs: Long, private val nowMs: () -> Long) {

    private var pending = false
    private var lastRunMs = nowMs() - minIntervalMs

    /** Call on every trigger. Returns the delay before the refresh should run, or null when one is already pending. */
    @Synchronized
    fun request(): Long? {
        if (pending) return null
        pending = true
        return (minIntervalMs - (nowMs() - lastRunMs)).coerceIn(0L, minIntervalMs)
    }

    /** Call when the refresh starts running; the next trigger schedules a new one. */
    @Synchronized
    fun ran() {
        pending = false
        lastRunMs = nowMs()
    }
}
