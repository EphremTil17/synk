package aa.synk.service

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test

class ProgressThrottleTest {

    private var now = 5_000L
    private val throttle = ProgressThrottle(1_000L) { now }

    @Test
    fun fourUpdatesPerSecondBecomeOne() {
        var posted = 0
        repeat(40) {
            if (throttle.allow(7)) posted++
            now += 250
        }
        assertEquals(10, posted)
    }

    @Test
    fun theFirstUpdateOfEachTransferIsAlwaysPosted() {
        assertTrue(throttle.allow(1))
        assertTrue(throttle.allow(2))
        assertFalse(throttle.allow(1))
    }

    @Test
    fun aForgottenTransferStartsFresh() {
        assertTrue(throttle.allow(1))
        throttle.forget(1)
        assertTrue(throttle.allow(1))
    }

    @Test
    fun takeAllReturnsTheOpenTransfersOnce() {
        throttle.allow(1)
        throttle.allow(2)
        assertEquals(setOf(1, 2), throttle.takeAll().toSet())
        assertTrue(throttle.takeAll().isEmpty())
    }
}
