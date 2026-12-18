package aa.synk.service

import android.os.Handler
import android.os.SystemClock

/** A monotonic millisecond clock with delayed tasks, injected so tests control time. */
interface Ticker {
    fun nowMs(): Long

    fun post(delayMs: Long, task: Runnable)

    fun cancel(task: Runnable)
}

/** Runs tasks on [handler]'s thread, timed by [SystemClock.elapsedRealtime]. */
class HandlerTicker(private val handler: Handler) : Ticker {
    override fun nowMs(): Long = SystemClock.elapsedRealtime()

    override fun post(delayMs: Long, task: Runnable) {
        handler.postDelayed(task, delayMs)
    }

    override fun cancel(task: Runnable) {
        handler.removeCallbacks(task)
    }
}
