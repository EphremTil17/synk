package aa.synk.service

import aa.synk.HostNotice
import aa.synk.LinkFacts
import org.junit.Assert.assertEquals
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test

class HostNoticeGateTest {

    @Test
    fun ac6TenThousandAlternatingHostNoticesQueueAtMostOneMainPostAndMatchLast() {
        val gate = HostNoticeGate()
        val link = LinkFacts("0.5.0")
        val mainQueue = ArrayDeque<Runnable>()
        var maxPending = 0
        var announces = 0

        // As the service's event thread does.
        fun offer(block: Int) {
            gate.deliver(HostNotice.of(block, helperOn = false), { mainQueue.addLast(it) }) { next ->
                if (link.onHostNotice(next.inputBlock, next.helperOn)) announces++
            }
            if (mainQueue.size > maxPending) maxPending = mainQueue.size
        }

        // 10,000 alternating 1 and 0 in a single burst before main drains (last is 0).
        for (i in 0 until 10_000) {
            offer(if (i % 2 == 0) 1 else 0)
        }
        assertEquals(1, maxPending)
        assertEquals(1, mainQueue.size)

        while (mainQueue.isNotEmpty()) mainQueue.removeFirst().run()
        assertEquals(HostNotice(0, false), link.hostNotice)
        assertEquals(1, announces)

        // Burst ending on 1 (odd count: 9,999 alternating 1 and 0 -> last is 1).
        for (i in 0 until 9_999) {
            offer(if (i % 2 == 0) 1 else 0)
        }
        assertEquals(1, maxPending)
        assertEquals(1, mainQueue.size)
        while (mainQueue.isNotEmpty()) mainQueue.removeFirst().run()
        assertEquals(HostNotice(1, false), link.hostNotice)
        assertEquals(2, announces)

        // Interleaved drains during an alternating burst never exceed 1 pending post.
        for (i in 0 until 10_000) {
            offer(if (i % 2 == 0) 0 else 1)
            if (i % 13 == 0 && mainQueue.isNotEmpty()) mainQueue.removeFirst().run()
        }
        assertTrue("pending main posts exceeded 1: $maxPending", maxPending <= 1)
        while (mainQueue.isNotEmpty()) mainQueue.removeFirst().run()
        assertEquals(HostNotice(1, false), link.hostNotice)
    }

    @Test
    fun identicalNoticesMatchingShownValuePostNothingToMain() {
        val gate = HostNoticeGate()
        val firstGen = requireNotNull(gate.offer(HostNotice(1, false)))
        assertEquals(HostNotice(1, false), gate.drain(firstGen))

        repeat(10_000) {
            assertNull(gate.offer(HostNotice(1, false)))
        }
    }

    @Test
    fun alternatingBurstReturningToShownValueProducesNoUpdateOnDrain() {
        val gate = HostNoticeGate()
        val initial = requireNotNull(gate.offer(HostNotice(1, false)))
        assertEquals(HostNotice(1, false), gate.drain(initial))

        val gen = requireNotNull(gate.offer(HostNotice(0, false)))
        assertNull(gate.offer(HostNotice(1, false)))
        assertNull(gate.offer(HostNotice(0, false)))
        assertNull(gate.offer(HostNotice(1, false)))
        assertNull(gate.drain(gen))
    }

    @Test
    fun resetOnDisconnectDropsStalePostAndAllowsNextSessionNotice() {
        val gate = HostNoticeGate()
        val oldGen = requireNotNull(gate.offer(HostNotice(1, false)))
        gate.reset()
        assertNull(gate.drain(oldGen))

        val newGen = requireNotNull(gate.offer(HostNotice(2, false)))
        assertEquals(HostNotice(2, false), gate.drain(newGen))
    }
}
