package aa.synk.trackpad

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test
import kotlin.math.abs
import kotlin.math.exp

class ScrollInertiaTest {

    private val ms = 1_000_000L

    // Scrolls at `unitsPerSecond` for `durationMs`, one sample every 8 ms; returns the time of the last sample.
    private fun scroll(inertia: ScrollInertia, unitsPerSecond: Double, durationMs: Int, from: Long = 0L): Long {
        var t = from
        inertia.track(0.0, t)
        repeat(durationMs / 8) {
            t += 8 * ms
            inertia.track(unitsPerSecond * 0.008, t)
        }
        return t
    }

    @Test
    fun aFastScrollKeepsCoastingAfterTheLift() {
        val inertia = ScrollInertia()
        val last = scroll(inertia, 5_000.0, 200)
        assertTrue(inertia.start(last + 10 * ms, last + 10 * ms))
        assertTrue(inertia.active)
        assertTrue(inertia.step(last + 26 * ms) > 0.0)
    }

    @Test
    fun aSlowScrollDoesNotCoast() {
        val inertia = ScrollInertia()
        val last = scroll(inertia, 1_000.0, 200)
        assertFalse(inertia.start(last, last))
        assertFalse(inertia.active)
        assertEquals(0.0, inertia.step(last + 16 * ms), 0.0)
    }

    @Test
    fun pausingBeforeTheLiftDoesNotCoast() {
        val inertia = ScrollInertia()
        val last = scroll(inertia, 8_000.0, 200)
        assertFalse(inertia.start(last + ScrollInertia.STALE_NS + ms, last + ScrollInertia.STALE_NS + ms))
    }

    @Test
    fun speedDecaysExponentiallyAndTheDistanceMatchesTheMaths() {
        val inertia = ScrollInertia()
        val last = scroll(inertia, 6_000.0, 240)
        assertTrue(inertia.start(last, last))
        var t = last
        var total = 0.0
        var previous = Double.MAX_VALUE
        while (inertia.active) {
            t += 16 * ms
            val units = inertia.step(t)
            assertTrue("steps shrink", abs(units) <= previous + 1e-9)
            previous = abs(units)
            total += units
        }
        // distance = v0 * tau * (1 - exp(-t / tau)), with v0 near 6000 units/s.
        val elapsed = (t - last) / 1e9
        val expected = 6_000.0 * ScrollInertia.DECAY_S * (1 - exp(-elapsed / ScrollInertia.DECAY_S))
        assertEquals(expected, total, expected * 0.05)
    }

    @Test
    fun coastingStopsWhenTheSpeedFallsBelowTheThreshold() {
        val inertia = ScrollInertia()
        val last = scroll(inertia, 3_000.0, 200)
        assertTrue(inertia.start(last, last))
        var t = last
        var steps = 0
        while (inertia.active && steps < 1_000) {
            t += 16 * ms
            inertia.step(t)
            steps++
        }
        assertFalse(inertia.active)
        // 3000 -> 400 units/s takes tau * ln(7.5), about 0.65 s: well under the time cap.
        assertTrue((t - last) < 900 * ms)
        assertEquals(0.0, inertia.step(t + 16 * ms), 0.0)
    }

    @Test
    fun coastingNeverLastsLongerThanAboutOneAndAHalfSeconds() {
        val inertia = ScrollInertia()
        val last = scroll(inertia, 60_000.0, 200)
        assertTrue(inertia.start(last, last))
        var t = last
        while (inertia.active) {
            t += 16 * ms
            inertia.step(t)
        }
        assertTrue((t - last) <= ScrollInertia.MAX_DURATION_NS + 16 * ms)
    }

    @Test
    fun aNewTouchStopsCoastingAtOnce() {
        val inertia = ScrollInertia()
        val last = scroll(inertia, 8_000.0, 200)
        assertTrue(inertia.start(last, last))
        inertia.step(last + 16 * ms)
        inertia.stop()
        assertFalse(inertia.active)
        assertEquals(0.0, inertia.step(last + 32 * ms), 0.0)
    }

    @Test
    fun scrollingBackwardsCoastsBackwards() {
        val inertia = ScrollInertia()
        val last = scroll(inertia, -5_000.0, 200)
        assertTrue(inertia.start(last, last))
        assertTrue(inertia.step(last + 16 * ms) < 0.0)
    }

    @Test
    fun theFirstSampleOnlySetsTheBaseline() {
        val inertia = ScrollInertia()
        inertia.track(500.0, 1_000 * ms)
        assertFalse(inertia.start(1_001 * ms, 1_001 * ms))
    }

    @Test
    fun freshnessIsJudgedAtTheLastContact() {
        val inertia = ScrollInertia()
        val last = scroll(inertia, 5_000.0, 200)
        assertTrue(inertia.start(last + 120 * ms, last + 10 * ms))

        val stale = ScrollInertia()
        val end = scroll(stale, 5_000.0, 200)
        assertFalse(stale.start(end + 120 * ms, end + 120 * ms))
    }
}
