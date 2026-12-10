package aa.synk.service

import org.junit.Assert.assertEquals
import org.junit.Assert.assertNull
import org.junit.Test

class RefreshGateTest {

    private var now = 10_000L
    private val gate = RefreshGate(500L) { now }

    @Test
    fun theFirstTriggerRunsAtOnce() {
        assertEquals(0L, gate.request())
    }

    @Test
    fun aFloodWhileOneIsPendingSchedulesNothingMore() {
        assertEquals(0L, gate.request())
        repeat(1_000) { assertNull(gate.request()) }
    }

    @Test
    fun aTriggerRightAfterARunWaitsForTheRestOfTheInterval() {
        gate.request()
        gate.ran()
        now += 120
        assertEquals(380L, gate.request())
    }

    @Test
    fun aTriggerAfterTheIntervalRunsAtOnce() {
        gate.request()
        gate.ran()
        now += 500
        assertEquals(0L, gate.request())
    }

    @Test
    fun aThousandTriggersInTwoSecondsRunAtMostFourRefreshes() {
        var runs = 0
        var runAt = Long.MIN_VALUE
        val start = now
        for (i in 0 until 1_000) {
            now = start + i * 2L
            if (runAt != Long.MIN_VALUE && now >= runAt) {
                gate.ran()
                runs++
                runAt = Long.MIN_VALUE
            }
            gate.request()?.let { runAt = now + it }
        }
        assertEquals(4, runs)
    }
}
