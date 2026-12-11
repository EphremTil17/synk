package aa.synk.ui

/**
 * Defers a change to a later frame, keeping only the last value requested before it runs.
 * [post] schedules the callback it is given for the next frame.
 */
class DeferredCommit<T : Any>(private val post: (() -> Unit) -> Unit, private val commit: (T) -> Unit) {

    private var pending: T? = null

    fun request(value: T) {
        val scheduled = pending != null
        pending = value
        if (!scheduled) post(::flush)
    }

    /** Drops the pending value: a newer, direct change has overtaken it. */
    fun cancel() {
        pending = null
    }

    private fun flush() {
        val value = pending ?: return
        pending = null
        commit(value)
    }
}
