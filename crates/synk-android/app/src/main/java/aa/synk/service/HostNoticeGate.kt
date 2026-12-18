package aa.synk.service

import aa.synk.HostNotice

/**
 * Coalesces a burst of `HostNotice` events from the engine thread onto the main thread: at most
 * one main-thread delivery is pending at any time, only the latest notice is kept, and nothing is
 * delivered when the latest value matches what is already shown. [reset] invalidates any pending
 * delivery from an ended session on disconnect.
 */
class HostNoticeGate {

    private var latest: HostNotice? = null
    private var shown: HostNotice? = null
    private var pending = false
    private var generation = 0L

    /**
     * Records [notice] from the event thread. Returns the generation token to post to the main
     * thread when a delivery should be scheduled, or null when one is already pending or [notice]
     * already matches the shown state.
     */
    @Synchronized
    fun offer(notice: HostNotice): Long? {
        latest = notice
        if (pending || notice == shown) return null
        pending = true
        return generation
    }

    /**
     * Consumes the latest notice on the main thread for [gen]. Returns the new [HostNotice] if
     * [gen] is still current and the value differs from what is shown, or null.
     */
    @Synchronized
    fun drain(gen: Long): HostNotice? {
        if (gen != generation) return null
        pending = false
        val next = latest ?: return null
        if (next == shown) return null
        shown = next
        return next
    }

    /**
     * Takes [notice] on the event thread and, when a delivery should be scheduled, [post]s one to
     * the main thread that [show]s the latest notice if it differs from the shown one.
     */
    fun deliver(notice: HostNotice, post: (Runnable) -> Unit, show: (HostNotice) -> Unit) {
        val gen = offer(notice) ?: return
        post(Runnable { drain(gen)?.let(show) })
    }

    /** Called on the event thread when `Disconnected` arrives so stale notices cannot outlive it. */
    @Synchronized
    fun reset() {
        generation++
        latest = null
        shown = null
        pending = false
    }
}
