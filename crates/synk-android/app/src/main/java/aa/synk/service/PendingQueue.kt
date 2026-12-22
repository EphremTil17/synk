package aa.synk.service

/**
 * A small first-in first-out queue of items waiting for a connection. It holds at most
 * [capacity] items and every item lives [ttlMs] on the monotonic millisecond clock [nowMs].
 * An item that expires is handed to [discard] (which releases whatever it owns, such as a
 * file descriptor) and counted, so the caller can report it once.
 */
class PendingQueue<T>(
    private val capacity: Int,
    private val ttlMs: Long,
    private val nowMs: () -> Long,
    private val discard: (T) -> Unit,
) {

    private class Entry<T>(val item: T, val deadlineMs: Long)

    private val entries = ArrayDeque<Entry<T>>()

    /** Queues [item]. Returns false, without taking it, when the queue is full of live items. */
    @Synchronized
    fun offer(item: T): Boolean {
        purgeExpiredLocked()
        if (entries.size >= capacity) return false
        entries.addLast(Entry(item, nowMs() + ttlMs))
        return true
    }

    /** Removes and returns the items that have not expired, oldest first; expired ones are discarded. */
    @Synchronized
    fun takeLive(): List<T> {
        purgeExpiredLocked()
        val live = entries.map { it.item }
        entries.clear()
        return live
    }

    /** Whether an item that has not expired is waiting. */
    @Synchronized
    fun hasLive(): Boolean = entries.lastOrNull()?.let { it.deadlineMs > nowMs() } == true

    /** Discards the expired items and returns how many there were. */
    @Synchronized
    fun purgeExpired(): Int = purgeExpiredLocked()

    /** Milliseconds until the next item expires, or null when the queue is empty. */
    @Synchronized
    fun msUntilNextExpiry(): Long? =
        entries.firstOrNull()?.let { (it.deadlineMs - nowMs()).coerceAtLeast(0L) }

    private fun purgeExpiredLocked(): Int {
        val now = nowMs()
        var purged = 0
        while (entries.isNotEmpty() && entries.first().deadlineMs <= now) {
            discard(entries.removeFirst().item)
            purged++
        }
        return purged
    }
}
