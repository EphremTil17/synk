package aa.synk.service

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test

class PendingQueueTest {

    private var now = 0L
    private val discarded = mutableListOf<String>()

    private fun queue(capacity: Int = 8) = PendingQueue<String>(capacity, 10_000L, { now }) { discarded += it }

    @Test
    fun holdsAtMostEightItemsAndRefusesTheNinth() {
        val queue = queue()
        repeat(8) { assertTrue(queue.offer("item$it")) }
        assertFalse(queue.offer("ninth"))
        assertEquals(List(8) { "item$it" }, queue.takeLive())
    }

    @Test
    fun takeLiveReturnsItemsOldestFirstAndEmptiesTheQueue() {
        val queue = queue()
        queue.offer("a")
        now += 100
        queue.offer("b")
        assertEquals(listOf("a", "b"), queue.takeLive())
        assertTrue(queue.takeLive().isEmpty())
        assertNull(queue.msUntilNextExpiry())
        assertTrue(discarded.isEmpty())
    }

    @Test
    fun onlyAnItemThatHasNotExpiredIsLive() {
        val queue = queue()
        assertFalse(queue.hasLive())
        queue.offer("a")
        now += 5_000
        queue.offer("b")
        now += 5_000
        assertTrue("b has 5 s left", queue.hasLive())
        now += 5_000
        assertFalse(queue.hasLive())
        assertEquals("asking discards nothing", emptyList<String>(), discarded)
    }

    @Test
    fun anItemExpiresAfterTenSecondsAndIsDiscarded() {
        val queue = queue()
        queue.offer("a")
        now += 9_999
        assertEquals(0, queue.purgeExpired())
        now += 1
        assertEquals(1, queue.purgeExpired())
        assertEquals(listOf("a"), discarded)
        assertTrue(queue.takeLive().isEmpty())
    }

    @Test
    fun expiredItemsAreDiscardedInsteadOfBeingSentLate() {
        val queue = queue()
        queue.offer("old")
        now += 6_000
        queue.offer("new")
        now += 5_000
        assertEquals(listOf("new"), queue.takeLive())
        assertEquals(listOf("old"), discarded)
    }

    @Test
    fun expiryOnlyCountsItemsThatReallyExpired() {
        val queue = queue()
        queue.offer("a")
        now += 4_000
        queue.offer("b")
        now += 6_000
        assertEquals(1, queue.purgeExpired())
        assertEquals(4_000L, queue.msUntilNextExpiry())
        now += 4_000
        assertEquals(1, queue.purgeExpired())
        assertEquals(listOf("a", "b"), discarded)
    }

    @Test
    fun aFullQueueMakesRoomOnceItemsExpire() {
        val queue = queue(capacity = 2)
        queue.offer("a")
        queue.offer("b")
        assertFalse(queue.offer("c"))
        now += 10_000
        assertTrue(queue.offer("c"))
        assertEquals(listOf("a", "b"), discarded)
        assertEquals(listOf("c"), queue.takeLive())
    }
}
