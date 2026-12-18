package aa.synk.service

/** A [Ticker] whose time moves only in [advance], running due tasks in time order. */
class FakeTicker : Ticker {
    private var now = 0L
    private val tasks = mutableListOf<Pair<Long, Runnable>>()

    override fun nowMs(): Long = now

    override fun post(delayMs: Long, task: Runnable) {
        tasks += now + delayMs to task
    }

    override fun cancel(task: Runnable) {
        tasks.removeAll { it.second === task }
    }

    val pending: Int get() = tasks.size

    fun advance(ms: Long) {
        val end = now + ms
        while (true) {
            val next = tasks.filter { it.first <= end }.minByOrNull { it.first } ?: break
            tasks.remove(next)
            now = next.first
            next.second.run()
        }
        now = end
    }
}
