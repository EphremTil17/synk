package aa.synk.trackpad

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test
import kotlin.math.abs

class TrackpadGesturesTest {

    private class Rig(val density: Float) {
        data class Step(val dx: Int, val dy: Int, val wheelX: Int, val wheelY: Int)

        val steps = mutableListOf<Step>()
        val masks = mutableListOf<Int>()
        var linkUp = true
        var attempts = 0
        val buttons = ButtonState { masks += it }
        val gestures = TrackpadGestures(
            density,
            PointerSink { dx, dy, wx, wy, _ ->
                attempts++
                if (linkUp) steps += Step(dx.toInt(), dy.toInt(), wx.toInt(), wy.toInt())
                linkUp
            },
            buttons,
        )

        val totalDx get() = steps.sumOf { it.dx }
        val totalDy get() = steps.sumOf { it.dy }
        val totalWheelX get() = steps.sumOf { it.wheelX }
        val totalWheelY get() = steps.sumOf { it.wheelY }

        fun move(x: Float, y: Float, count: Int = 1, t: Long = 0L) =
            gestures.move(x, y, count, inside = true, eventTimeNanos = t)
    }

    private val left = 1
    private val right = 2

    @Test
    fun quantizerCarriesRemainderSoNoMotionIsLost() {
        // 0.3 px at 2.625 density is 0.1143 dp = 0.9143 units: never a whole unit per sample.
        val q = Quantizer(8.0 / 2.625)
        var emitted = 0
        repeat(1000) { emitted += q.push(0.3f) }
        // The exact total is 914.2857: the carry holds the 0.2857 that was never emitted.
        assertEquals(914, emitted)
    }

    @Test
    fun quantizerTotalMatchesInputToWithinOneUnit() {
        val q = Quantizer(8.0)
        var emitted = 0
        repeat(1000) { emitted += q.push(0.3f) }
        assertTrue(emitted == 2399 || emitted == 2400)
    }

    @Test
    fun quantizerTruncatesTowardZeroForNegativeDeltas() {
        val q = Quantizer(1.0)
        assertEquals(0, q.push(-0.6f))
        assertEquals(-1, q.push(-0.6f))
        // The carried -0.2 plus -0.6 is still short of a whole unit.
        assertEquals(0, q.push(-0.6f))
        assertEquals(-1, q.push(-0.6f))
    }

    @Test
    fun quantizerGivesBackUnitsThatWereNotSent() {
        val q = Quantizer(1.0)
        assertEquals(7, q.push(7.4f))
        q.giveBack(7)
        assertEquals(7, q.push(0f))
        assertEquals(1, q.push(0.7f))
    }

    @Test
    fun quantizerKeepsGivenBackUnitsWithinTheShortRange() {
        val q = Quantizer(1.0)
        q.giveBack(30_000)
        q.giveBack(30_000)
        assertEquals(Short.MAX_VALUE.toInt(), q.push(0f))
    }

    @Test
    fun thousandSmallMovesProduceExactTotalThroughTheGestureEngine() {
        val rig = Rig(2.625f)
        rig.gestures.down(100f, 100f, 0)
        var x = 100f
        val start = x
        repeat(1000) {
            x += 0.3f
            rig.move(x, 100f)
        }
        val expected = ((x - start) * 8.0 / 2.625)
        assertEquals(expected.toInt(), rig.totalDx)
        assertEquals(0, rig.totalDy)
    }

    @Test
    fun jitterAroundOnePointIsATapNotAMove() {
        val rig = Rig(2f)
        rig.gestures.down(100f, 100f, 0)
        // 200 samples of +-0.4 px noise: long path, tiny displacement.
        for (i in 0 until 200) rig.move(100f + if (i % 2 == 0) 0.4f else -0.4f, 100f)
        assertTrue(rig.gestures.up(150, cancelled = false, inside = true))
        assertEquals(listOf(left, 0), rig.masks)
    }

    @Test
    fun slowDriftBeyondSlopIsNotATap() {
        val rig = Rig(2f)
        rig.gestures.down(100f, 100f, 0)
        // 20 px at density 2 is 10 dp, over the 8 dp slop.
        for (i in 1..20) rig.move(100f + i, 100f)
        assertFalse(rig.gestures.up(150, cancelled = false, inside = true))
        assertTrue(rig.masks.isEmpty())
    }

    @Test
    fun tapMustBeShort() {
        val onTime = Rig(2f)
        onTime.gestures.down(10f, 10f, 1000)
        assertTrue(onTime.gestures.up(1220, cancelled = false, inside = true))

        val tooLong = Rig(2f)
        tooLong.gestures.down(10f, 10f, 1000)
        assertFalse(tooLong.gestures.up(1221, cancelled = false, inside = true))
        assertTrue(tooLong.masks.isEmpty())
    }

    @Test
    fun cancelledGestureNeverClicks() {
        val rig = Rig(2f)
        rig.gestures.down(10f, 10f, 0)
        assertFalse(rig.gestures.up(50, cancelled = true, inside = true))
        assertTrue(rig.masks.isEmpty())
    }

    @Test
    fun twoFingerTapIsARightClickEvenIfTheFirstFingerLiftsFirst() {
        val rig = Rig(2f)
        rig.gestures.down(100f, 100f, 0)
        rig.gestures.pointerCountChanged(150f, 100f, count = 2, inside = true)
        // First finger lifts; the centroid is now the second finger, 100 px away from the old one.
        rig.gestures.pointerCountChanged(200f, 100f, count = 1, inside = true)
        assertTrue(rig.gestures.up(120, cancelled = false, inside = true))
        assertEquals(listOf(right, 0), rig.masks)
        assertTrue(rig.steps.isEmpty())
    }

    @Test
    fun liftingTheFirstFingerAfterScrollingDoesNotJumpTheCursor() {
        val rig = Rig(1f)
        rig.gestures.down(100f, 100f, 0)
        rig.gestures.pointerCountChanged(150f, 100f, count = 2, inside = true)
        for (i in 1..10) rig.move(150f, 100f + i * 5f, count = 2)
        val wheelBefore = rig.steps.size

        // Finger A lifts: the centroid moves from between the fingers onto finger B.
        rig.gestures.pointerCountChanged(220f, 150f, count = 1, inside = true)
        rig.move(220f, 150f, count = 1)
        assertEquals(wheelBefore, rig.steps.size)

        // Moving finger B afterwards is ordinary motion from where it is now.
        rig.move(230f, 150f, count = 1)
        assertEquals(Rig.Step(80, 0, 0, 0), rig.steps.last())
    }

    @Test
    fun twoFingerScrollUsesWheelUnitsPerDpAndLocksToTheDominantAxis() {
        val rig = Rig(1f)
        rig.gestures.down(100f, 100f, 0)
        rig.gestures.pointerCountChanged(100f, 100f, count = 2, inside = true)
        // 100 px down with 1 px of sideways noise per step.
        for (i in 1..10) rig.move(100f + i, 100f + i * 10f, count = 2)
        assertEquals(0, rig.totalWheelX)
        assertTrue(rig.totalWheelY in 839..840)
        assertTrue(rig.steps.all { it.dx == 0 && it.dy == 0 })
    }

    @Test
    fun horizontalScrollHasOppositeSignAndItsOwnGain() {
        val rig = Rig(1f)
        rig.gestures.down(100f, 100f, 0)
        rig.gestures.pointerCountChanged(100f, 100f, count = 2, inside = true)
        for (i in 1..10) rig.move(100f + i * 5f, 100f, count = 2)
        assertEquals(0, rig.totalWheelY)
        assertTrue(rig.totalWheelX in -330..-329)
    }

    @Test
    fun scrollGainIsPerDpSoItIsDensityIndependent() {
        val low = Rig(1f)
        val high = Rig(3f)
        for (rig in listOf(low, high)) {
            rig.gestures.down(0f, 0f, 0)
            rig.gestures.pointerCountChanged(0f, 0f, count = 2, inside = true)
            // 30 dp of travel in px for each density.
            val px = 30f * rig.density
            for (i in 1..10) rig.move(0f, px * i / 10f, count = 2)
        }
        assertTrue(abs(low.totalWheelY - high.totalWheelY) <= 1)
    }

    @Test
    fun tapThenPressHoldsLeftUntilLiftAndDragsWithMotion() {
        val rig = Rig(2f)
        rig.gestures.down(100f, 100f, 0)
        assertTrue(rig.gestures.up(100, cancelled = false, inside = true))
        assertEquals(listOf(left, 0), rig.masks)

        rig.gestures.down(104f, 100f, 250)
        assertEquals(listOf(left, 0, left), rig.masks)

        for (i in 1..20) rig.move(104f + i * 5f, 100f)
        assertTrue(rig.totalDx > 0)
        assertEquals(listOf(left, 0, left), rig.masks)

        assertFalse(rig.gestures.up(900, cancelled = false, inside = true))
        assertEquals(listOf(left, 0, left, 0), rig.masks)
    }

    @Test
    fun tapThenPressWithoutMovingIsADoubleClick() {
        val rig = Rig(2f)
        rig.gestures.down(100f, 100f, 0)
        rig.gestures.up(100, cancelled = false, inside = true)
        rig.gestures.down(100f, 100f, 300)
        assertTrue(rig.gestures.up(380, cancelled = false, inside = true))
        assertEquals(listOf(left, 0, left, 0), rig.masks)
        assertTrue(rig.steps.isEmpty())
    }

    @Test
    fun secondPressTooLateOrTooFarIsAnOrdinaryTouch() {
        val late = Rig(2f)
        late.gestures.down(100f, 100f, 0)
        late.gestures.up(100, cancelled = false, inside = true)
        late.gestures.down(100f, 100f, 351)
        assertEquals(listOf(left, 0), late.masks)

        val far = Rig(2f)
        far.gestures.down(100f, 100f, 0)
        far.gestures.up(100, cancelled = false, inside = true)
        far.gestures.down(100f + 49f, 100f, 200)
        assertEquals(listOf(left, 0), far.masks)
    }

    @Test
    fun dragIsReleasedWhenTheGestureIsCancelledOrAborted() {
        val cancelled = Rig(2f)
        cancelled.gestures.down(0f, 0f, 0)
        cancelled.gestures.up(50, cancelled = false, inside = true)
        cancelled.gestures.down(0f, 0f, 100)
        cancelled.gestures.up(500, cancelled = true, inside = true)
        assertEquals(listOf(left, 0, left, 0), cancelled.masks)

        val aborted = Rig(2f)
        aborted.gestures.down(0f, 0f, 0)
        aborted.gestures.up(50, cancelled = false, inside = true)
        aborted.gestures.down(0f, 0f, 100)
        aborted.gestures.abort()
        assertEquals(listOf(left, 0, left, 0), aborted.masks)
    }

    @Test
    fun leavingThePadCutsOffMotionAndReEntryDoesNotJump() {
        val rig = Rig(1f)
        rig.gestures.down(10f, 10f, 0)
        rig.move(20f, 10f)
        val sent = rig.steps.size

        rig.gestures.move(500f, 10f, 1, inside = false, eventTimeNanos = 0)
        assertEquals(sent, rig.steps.size)
        rig.gestures.move(30f, 10f, 1, inside = true, eventTimeNanos = 0)
        assertEquals(sent, rig.steps.size)

        rig.move(31f, 10f)
        assertEquals(Rig.Step(8, 0, 0, 0), rig.steps.last())
    }

    @Test
    fun motionIsDelayedNotLostWhenTheSinkFailsOnce() {
        val rig = Rig(1f)
        rig.gestures.down(0f, 0f, 0)
        rig.move(5f, 3f)
        assertEquals(40, rig.totalDx)

        rig.linkUp = false
        rig.move(10f, 6f)
        assertEquals(40, rig.totalDx)

        rig.linkUp = true
        rig.move(11f, 6f)
        // 5 px sent before, 5 px refused, 1 px now: every unit arrives once the sink works again.
        assertEquals(88, rig.totalDx)
        assertEquals(48, rig.totalDy)
        assertEquals(Rig.Step(48, 24, 0, 0), rig.steps.last())
    }

    @Test
    fun motionCarriedAcrossSeveralFailuresIsSentWhole() {
        val rig = Rig(1f)
        rig.gestures.down(0f, 0f, 0)
        rig.linkUp = false
        for (i in 1..5) rig.move(i * 2f, 0f)
        assertEquals(5, rig.attempts)
        assertTrue(rig.steps.isEmpty())
        rig.linkUp = true
        rig.move(11f, 0f)
        assertEquals(88, rig.totalDx)
    }

    @Test
    fun scrollStepsThatFailAreCarriedToo() {
        val rig = Rig(1f)
        rig.gestures.down(100f, 100f, 0)
        rig.gestures.pointerCountChanged(100f, 100f, count = 2, inside = true)
        rig.move(100f, 110f, count = 2)
        val sent = rig.totalWheelY
        rig.linkUp = false
        rig.move(100f, 120f, count = 2)
        assertEquals(sent, rig.totalWheelY)
        rig.linkUp = true
        rig.move(100f, 130f, count = 2)
        assertTrue(rig.totalWheelY in 3 * 84 - 1..3 * 84 + 1)
    }

    private val ms = 1_000_000L

    // A two-finger vertical scroll at `dpPerSecond` for 200 ms, one sample every 8 ms. Returns the time of the last sample.
    private fun flick(rig: Rig, dpPerSecond: Float): Long {
        var t = 0L
        rig.gestures.down(100f, 100f, 0)
        rig.gestures.pointerCountChanged(100f, 100f, count = 2, inside = true)
        var y = 100f
        rig.gestures.move(100f, y, 2, inside = true, eventTimeNanos = t)
        repeat(25) {
            t += 8 * ms
            y += dpPerSecond * rig.density * 0.008f
            rig.gestures.move(100f, y, 2, inside = true, eventTimeNanos = t)
        }
        return t
    }

    private fun coast(rig: Rig, from: Long, frameMs: Long = 16, maxMs: Long = 3_000): Long {
        var t = from
        while (rig.gestures.flingStep(t + frameMs * ms) && t - from < maxMs * ms) t += frameMs * ms
        return t + frameMs * ms
    }

    @Test
    fun aFastTwoFingerScrollKeepsSendingDecayingWheelStepsAfterTheLift() {
        val rig = Rig(2f)
        val last = flick(rig, 600f)
        val before = rig.steps.size
        rig.gestures.up(last / ms + 4, cancelled = false, inside = true)
        assertTrue(rig.gestures.startFling(last + 4 * ms))

        val end = coast(rig, last + 4 * ms)
        val fling = rig.steps.drop(before)
        assertTrue(fling.size > 5)
        assertTrue(fling.all { it.dx == 0 && it.dy == 0 && it.wheelX == 0 && it.wheelY > 0 })
        assertTrue("steps decay", fling.first().wheelY > fling.last().wheelY)
        assertTrue((end - last) <= 1_600 * ms)
    }

    @Test
    fun aSlowScrollDoesNotFling() {
        val rig = Rig(2f)
        val last = flick(rig, 50f)
        rig.gestures.up(last / ms + 4, cancelled = false, inside = true)
        assertFalse(rig.gestures.startFling(last + 4 * ms))
    }

    @Test
    fun aNewTouchStopsTheFlingAtOnce() {
        val rig = Rig(2f)
        val last = flick(rig, 600f)
        rig.gestures.up(last / ms + 4, cancelled = false, inside = true)
        assertTrue(rig.gestures.startFling(last + 4 * ms))
        assertTrue(rig.gestures.flingStep(last + 20 * ms))
        val sent = rig.steps.size

        rig.gestures.down(50f, 50f, last / ms + 40)
        assertFalse(rig.gestures.flingStep(last + 36 * ms))
        assertEquals(sent, rig.steps.size)
    }

    @Test
    fun aRefusedPacketEndsTheFlingBecauseTheLinkIsGone() {
        val rig = Rig(2f)
        val last = flick(rig, 600f)
        rig.gestures.up(last / ms + 4, cancelled = false, inside = true)
        assertTrue(rig.gestures.startFling(last + 4 * ms))
        rig.linkUp = false
        assertFalse(rig.gestures.flingStep(last + 20 * ms))
        rig.linkUp = true
        assertFalse(rig.gestures.flingStep(last + 36 * ms))
    }

    @Test
    fun abortingTheViewEndsTheFling() {
        val rig = Rig(2f)
        val last = flick(rig, 600f)
        rig.gestures.up(last / ms + 4, cancelled = false, inside = true)
        assertTrue(rig.gestures.startFling(last + 4 * ms))
        rig.gestures.abort()
        assertFalse(rig.gestures.flingStep(last + 20 * ms))
    }

    @Test
    fun theFlingSurvivesTheFirstFingerLiftingBeforeTheSecond() {
        val rig = Rig(2f)
        val last = flick(rig, 600f)
        rig.gestures.pointerCountChanged(100f, 200f, count = 1, inside = true)
        rig.gestures.up(last / ms + 6, cancelled = false, inside = true)
        assertTrue(rig.gestures.startFling(last + 6 * ms))
        assertTrue(rig.gestures.flingStep(last + 22 * ms))
        assertTrue(rig.steps.last().wheelY > 0)
    }

    @Test
    fun buttonStateKeepsOtherHeldBits() {
        val masks = mutableListOf<Int>()
        val state = ButtonState { masks += it }
        state.press(1)
        state.press(2)
        state.release(1)
        state.release(1)
        state.releaseAll()
        assertEquals(listOf(1, 3, 2, 0), masks)
    }

    @Test
    fun buttonStaysDownUntilEveryHolderReleasesIt() {
        val masks = mutableListOf<Int>()
        val state = ButtonState { masks += it }
        state.press(left)
        state.press(left)
        state.release(left)
        assertEquals(left, state.mask)
        state.release(left)
        assertEquals(0, state.mask)
        assertEquals(listOf(left, 0), masks)
    }

    @Test
    fun padTapDoesNotDropAnOnScreenLeftHold() {
        val rig = Rig(2f)
        rig.buttons.press(left)
        rig.gestures.down(10f, 10f, 0)
        rig.gestures.up(100, cancelled = false, inside = true)
        assertEquals(left, rig.buttons.mask)
        assertEquals(listOf(left), rig.masks)
        rig.buttons.release(left)
        assertEquals(listOf(left, 0), rig.masks)
    }
}
