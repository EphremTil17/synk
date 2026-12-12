package aa.synk.files

import org.junit.Assert.assertEquals
import org.junit.Test

class RateMeterTest {

    @Test
    fun aSteadyFlowIsMeasuredAndCloseSamplesAreFolded() {
        val meter = RateMeter()
        meter.update(0L, 0L)
        meter.update(500L, 50L)
        assertEquals("a 50 ms step is folded into the next", 0L, meter.bytesPerSec())
        for (step in 1..20) meter.update(step * 1_000L, step * 100L)
        assertEquals(10_000L, meter.bytesPerSec())
    }

    @Test
    fun aTotalThatGoesBackwardsStartsOver() {
        val meter = RateMeter()
        meter.update(0L, 0L)
        meter.update(10_000L, 1_000L)
        assertEquals(10_000L, meter.bytesPerSec())
        meter.update(100L, 1_100L)
        assertEquals(0L, meter.bytesPerSec())
    }
}
