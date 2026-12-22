package aa.synk.trackpad

import aa.synk.nativebridge.SynkNative
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test
import kotlin.math.abs

class TrackpadGesturesTest {

    private class Rig(val density: Float) {
        data class Step(val dx: Int, val dy: Int, val wheelX: Int, val wheelY: Int, val modifiers: Int = 0)

        val steps = mutableListOf<Step>()
        val times = mutableListOf<Long>()
        val masks = mutableListOf<Int>()

        // The button mask when each step was sent.
        val stepMasks = mutableListOf<Int>()
        val drags = mutableListOf<Boolean>()
        var linkUp = true
        var attempts = 0
        var scrollSpeed = ScrollSpeed.NORMAL

        // On here so the pinch tests test pinching; the app's default is off.
        var pinchToZoom = true
        val buttons = ButtonState { masks += it }
        val gestures = TrackpadGestures(
            density,
            PointerSink { dx, dy, wx, wy, timeNanos, modifiers ->
                attempts++
                if (linkUp) {
                    steps += Step(dx.toInt(), dy.toInt(), wx.toInt(), wy.toInt(), modifiers)
                    times += timeNanos
                    stepMasks += buttons.mask
                }
                linkUp
            },
            buttons,
            DragListener { drags += it },
        )

        val totalDx get() = steps.sumOf { it.dx }
        val totalDy get() = steps.sumOf { it.dy }
        val totalWheelX get() = steps.sumOf { it.wheelX }
        val totalWheelY get() = steps.sumOf { it.wheelY }

        fun down(x: Float, y: Float, timeMs: Long) =
            gestures.down(x, y, timeMs, timeMs * 1_000_000L, accel = null, scrollSpeed = scrollSpeed, pinchToZoom = pinchToZoom)

        fun up(timeMs: Long) = gestures.up(timeMs, cancelled = false, inside = true)

        // Two or more fingers stay SPAN px apart unless a test moves them.
        fun countChanged(x: Float, y: Float, count: Int, inside: Boolean, span: Float = spanOf(count), timeNanos: Long = 0L) =
            gestures.pointerCountChanged(x, y, count, span, inside, timeNanos = timeNanos)

        fun move(x: Float, y: Float, count: Int = 1, t: Long = 0L, span: Float = spanOf(count)) =
            gestures.move(x, y, count, span, inside = true, eventTimeNanos = t)

        private fun spanOf(count: Int) = if (count >= 2) SPAN else 0f
    }

    private companion object {
        const val SPAN = 200f
        val NORMAL = TrackpadGestures.scrollFactor(ScrollSpeed.NORMAL)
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
        rig.down(100f, 100f, 0)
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
        rig.down(100f, 100f, 0)
        // 200 samples of +-0.4 px noise: long path, tiny displacement.
        for (i in 0 until 200) rig.move(100f + if (i % 2 == 0) 0.4f else -0.4f, 100f)
        assertTrue(rig.gestures.up(150, cancelled = false, inside = true))
        assertEquals(listOf(left), rig.masks)
    }

    @Test
    fun slowDriftBeyondSlopIsNotATap() {
        val rig = Rig(2f)
        rig.down(100f, 100f, 0)
        // 20 px at density 2 is 10 dp, over the 8 dp slop.
        for (i in 1..20) rig.move(100f + i, 100f)
        assertFalse(rig.gestures.up(150, cancelled = false, inside = true))
        assertTrue(rig.masks.isEmpty())
    }

    @Test
    fun tapMustBeShort() {
        val onTime = Rig(2f)
        onTime.down(10f, 10f, 1000)
        assertTrue(onTime.gestures.up(1220, cancelled = false, inside = true))

        val tooLong = Rig(2f)
        tooLong.down(10f, 10f, 1000)
        assertFalse(tooLong.gestures.up(1221, cancelled = false, inside = true))
        assertTrue(tooLong.masks.isEmpty())
    }

    @Test
    fun cancelledGestureNeverClicks() {
        val rig = Rig(2f)
        rig.down(10f, 10f, 0)
        assertFalse(rig.gestures.up(50, cancelled = true, inside = true))
        assertTrue(rig.masks.isEmpty())
    }

    @Test
    fun twoFingerTapIsARightClickEvenIfTheFirstFingerLiftsFirst() {
        val rig = Rig(2f)
        rig.down(100f, 100f, 0)
        rig.countChanged(150f, 100f, count = 2, inside = true)
        // First finger lifts; the centroid is now the second finger, 100 px away from the old one.
        rig.countChanged(200f, 100f, count = 1, inside = true)
        assertTrue(rig.gestures.up(120, cancelled = false, inside = true))
        assertEquals(listOf(right, 0), rig.masks)
        assertTrue(rig.steps.isEmpty())
    }

    @Test
    fun liftingTheFirstFingerAfterScrollingDoesNotJumpTheCursor() {
        val rig = Rig(1f)
        rig.down(100f, 100f, 0)
        rig.countChanged(150f, 100f, count = 2, inside = true)
        for (i in 1..10) rig.move(150f, 100f + i * 5f, count = 2, t = 8L * i * ms)
        val wheelBefore = rig.steps.size

        // Finger A lifts: the centroid moves from between the fingers onto finger B.
        rig.countChanged(220f, 150f, count = 1, inside = true, timeNanos = 80 * ms)
        rig.move(220f, 150f, count = 1, t = 88 * ms)
        assertEquals(wheelBefore, rig.steps.size)

        // Once the count-drop debounce is over, moving finger B is ordinary motion from where it is then.
        rig.move(220f, 150f, count = 1, t = (80 + TrackpadGestures.SCROLL_LIFT_MS) * ms)
        rig.move(230f, 150f, count = 1, t = (88 + TrackpadGestures.SCROLL_LIFT_MS) * ms)
        assertEquals(Rig.Step(80, 0, 0, 0), rig.steps.last())
    }

    @Test
    fun twoFingerScrollUsesWheelUnitsPerDpAndLocksToTheDominantAxis() {
        val rig = Rig(1f)
        rig.down(100f, 100f, 0)
        rig.countChanged(100f, 100f, count = 2, inside = true)
        // 100 px down with 1 px of sideways noise per step.
        for (i in 1..10) rig.move(100f + i, 100f + i * 10f, count = 2)
        assertEquals(0, rig.totalWheelX)
        // 100 dp at 8.4 units per dp, times the Normal factor.
        assertTrue(rig.totalWheelY in (840 * NORMAL).toInt() - 1..(840 * NORMAL).toInt() + 1)
        assertTrue(rig.steps.all { it.dx == 0 && it.dy == 0 })
    }

    @Test
    fun horizontalScrollHasOppositeSignAndItsOwnGain() {
        val rig = Rig(1f)
        rig.down(100f, 100f, 0)
        rig.countChanged(100f, 100f, count = 2, inside = true)
        for (i in 1..10) rig.move(100f + i * 5f, 100f, count = 2)
        assertEquals(0, rig.totalWheelY)
        assertTrue(rig.totalWheelX in (-330 * NORMAL).toInt() - 1..(-330 * NORMAL).toInt() + 1)
    }

    @Test
    fun scrollGainIsPerDpSoItIsDensityIndependent() {
        val low = Rig(1f)
        val high = Rig(3f)
        for (rig in listOf(low, high)) {
            rig.down(0f, 0f, 0)
            rig.countChanged(0f, 0f, count = 2, inside = true)
            // 30 dp of travel in px for each density.
            val px = 30f * rig.density
            for (i in 1..10) rig.move(0f, px * i / 10f, count = 2)
        }
        assertTrue(abs(low.totalWheelY - high.totalWheelY) <= 1)
    }

    @Test
    fun tapThenPressHoldsLeftUntilLiftAndDragsWithMotion() {
        val rig = Rig(2f)
        rig.down(100f, 100f, 0)
        assertTrue(rig.gestures.up(100, cancelled = false, inside = true))
        assertEquals(listOf(left), rig.masks)

        rig.down(104f, 100f, 250)
        assertEquals(listOf(left), rig.masks)

        for (i in 1..20) rig.move(104f + i * 5f, 100f)
        assertTrue(rig.totalDx > 0)
        assertEquals(listOf(left), rig.masks)

        // A drag that moved stays held after the lift until the hold runs out.
        assertFalse(rig.gestures.up(900, cancelled = false, inside = true))
        assertEquals(listOf(left), rig.masks)
        rig.gestures.holdExpired()
        assertEquals(listOf(left, 0), rig.masks)
    }

    @Test
    fun tapThenPressWithoutMovingIsADoubleClick() {
        val rig = Rig(2f)
        rig.down(100f, 100f, 0)
        rig.gestures.up(100, cancelled = false, inside = true)
        rig.down(100f, 100f, 250)
        assertTrue(rig.gestures.up(330, cancelled = false, inside = true))
        assertEquals(listOf(left, 0, left, 0), rig.masks)
        assertTrue(rig.steps.isEmpty())
    }

    @Test
    fun secondPressTooLateOrTooFarIsAnOrdinaryTouch() {
        val late = Rig(2f)
        late.down(100f, 100f, 0)
        late.gestures.up(100, cancelled = false, inside = true)
        late.down(100f, 100f, 100 + TrackpadGestures.TAP_RELEASE_MS + 1)
        assertEquals(listOf(left, 0), late.masks)

        val far = Rig(2f)
        far.down(100f, 100f, 0)
        far.gestures.up(100, cancelled = false, inside = true)
        far.down(100f + 65f, 100f, 200)
        assertEquals(listOf(left, 0), far.masks)
    }

    @Test
    fun dragIsReleasedWhenTheGestureIsCancelledOrAborted() {
        val cancelled = Rig(2f)
        cancelled.down(0f, 0f, 0)
        cancelled.gestures.up(50, cancelled = false, inside = true)
        cancelled.down(0f, 0f, 100)
        cancelled.gestures.up(500, cancelled = true, inside = true)
        assertEquals(listOf(left, 0), cancelled.masks)

        val aborted = Rig(2f)
        aborted.down(0f, 0f, 0)
        aborted.gestures.up(50, cancelled = false, inside = true)
        aborted.down(0f, 0f, 100)
        aborted.gestures.abort()
        assertEquals(listOf(left, 0), aborted.masks)
    }

    @Test
    fun leavingThePadCutsOffMotionAndReEntryDoesNotJump() {
        val rig = Rig(1f)
        rig.down(10f, 10f, 0)
        rig.move(20f, 10f)
        val sent = rig.steps.size

        rig.gestures.move(500f, 10f, 1, 0f, inside = false, eventTimeNanos = 0)
        assertEquals(sent, rig.steps.size)
        rig.gestures.move(30f, 10f, 1, 0f, inside = true, eventTimeNanos = 0)
        assertEquals(sent, rig.steps.size)

        rig.move(31f, 10f)
        assertEquals(Rig.Step(8, 0, 0, 0), rig.steps.last())
    }

    @Test
    fun motionIsDelayedNotLostWhenTheSinkFailsOnce() {
        val rig = Rig(1f)
        rig.down(0f, 0f, 0)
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
        rig.down(0f, 0f, 0)
        rig.linkUp = false
        // The first 2 px (2 dp) is held back until the second sample passes the 3 dp motion start.
        for (i in 1..5) rig.move(i * 2f, 0f)
        assertEquals(4, rig.attempts)
        assertTrue(rig.steps.isEmpty())
        rig.linkUp = true
        rig.move(11f, 0f)
        assertEquals(88, rig.totalDx)
    }

    @Test
    fun scrollStepsThatFailAreCarriedToo() {
        val rig = Rig(1f)
        rig.down(100f, 100f, 0)
        rig.countChanged(100f, 100f, count = 2, inside = true)
        rig.move(100f, 110f, count = 2)
        val sent = rig.totalWheelY
        rig.linkUp = false
        rig.move(100f, 120f, count = 2)
        assertEquals(sent, rig.totalWheelY)
        rig.linkUp = true
        rig.move(100f, 130f, count = 2)
        assertTrue(rig.totalWheelY in (3 * 84 * NORMAL).toInt() - 1..(3 * 84 * NORMAL).toInt() + 1)
    }

    private val ms = 1_000_000L

    // A two-finger vertical scroll at `dpPerSecond` for 200 ms, one sample every 8 ms. Returns the time of the last sample.
    private fun flick(rig: Rig, dpPerSecond: Float): Long {
        var t = 0L
        rig.down(100f, 100f, 0)
        rig.countChanged(100f, 100f, count = 2, inside = true)
        var y = 100f
        rig.gestures.move(100f, y, 2, SPAN, inside = true, eventTimeNanos = t)
        repeat(25) {
            t += 8 * ms
            y += dpPerSecond * rig.density * 0.008f
            rig.gestures.move(100f, y, 2, SPAN, inside = true, eventTimeNanos = t)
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

        rig.down(50f, 50f, last / ms + 40)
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
        rig.countChanged(100f, 200f, count = 1, inside = true)
        rig.gestures.up(last / ms + 6, cancelled = false, inside = true)
        assertTrue(rig.gestures.startFling(last + 6 * ms))
        assertTrue(rig.gestures.flingStep(last + 22 * ms))
        assertTrue(rig.steps.last().wheelY > 0)
    }

    // A tap at (100, 100) then a press at 250 ms that drags 40 px (20 dp at density 2) and lifts at 600 ms.
    private fun dragAndLift(rig: Rig) {
        rig.down(100f, 100f, 0)
        rig.gestures.up(100, cancelled = false, inside = true)
        rig.down(100f, 100f, 250)
        for (i in 1..8) rig.move(100f + i * 5f, 100f)
        assertFalse(rig.gestures.up(600, cancelled = false, inside = true))
        assertTrue(rig.gestures.dragHeldAfterLift)
        assertEquals(listOf(left), rig.masks)
    }

    @Test
    fun touchingAgainWithinTheHoldContinuesTheSameDrag() {
        val rig = Rig(2f)
        dragAndLift(rig)
        rig.down(300f, 300f, 600 + TrackpadGestures.DRAG_HOLD_MS)
        val before = rig.totalDx
        for (i in 1..8) rig.move(300f + i * 5f, 300f)
        assertTrue(rig.totalDx > before)
        assertFalse(rig.gestures.up(1200, cancelled = false, inside = true))
        // No button up or down between the two parts of the drag.
        assertEquals(listOf(left), rig.masks)

        rig.gestures.holdExpired()
        rig.gestures.holdExpired()
        assertEquals(listOf(left, 0), rig.masks)
        assertFalse(rig.gestures.dragHeldAfterLift)
        assertEquals(listOf(true, false), rig.drags)
    }

    @Test
    fun aTouchAfterTheHoldRanOutLetsGoAndIsAnOrdinaryTouch() {
        val rig = Rig(2f)
        dragAndLift(rig)
        // The view's timer is late: the touch itself sees that the hold is over.
        rig.down(100f, 100f, 600 + TrackpadGestures.DRAG_HOLD_MS + 1)
        assertEquals(listOf(left, 0), rig.masks)
        rig.move(120f, 100f)
        rig.gestures.up(700 + TrackpadGestures.DRAG_HOLD_MS, cancelled = false, inside = true)
        rig.gestures.holdExpired()
        assertEquals(listOf(left, 0), rig.masks)
    }

    @Test
    fun aTapDuringTheHoldLetsGoWithoutClickingAgain() {
        val rig = Rig(2f)
        dragAndLift(rig)
        rig.down(100f, 100f, 700)
        assertFalse(rig.gestures.up(760, cancelled = false, inside = true))
        assertEquals(listOf(left, 0), rig.masks)
        assertEquals(listOf(true, false), rig.drags)
        // That tap does not start a new tap-then-press drag either.
        rig.down(100f, 100f, 800)
        rig.gestures.up(850, cancelled = false, inside = true)
        assertEquals(listOf(left, 0, left), rig.masks)
    }

    @Test
    fun twoFingersDuringTheHoldLetGoAndScroll() {
        val rig = Rig(2f)
        dragAndLift(rig)
        rig.down(100f, 100f, 700)
        rig.countChanged(150f, 100f, count = 2, inside = true)
        assertEquals(listOf(left, 0), rig.masks)
        val before = rig.steps.size
        for (i in 1..10) rig.move(150f, 100f + i * 10f, count = 2)
        val scroll = rig.steps.drop(before)
        assertTrue(scroll.isNotEmpty())
        assertTrue(scroll.all { it.dx == 0 && it.dy == 0 && it.wheelY > 0 && it.modifiers == 0 })
    }

    @Test
    fun abortingOrReleasingAllInEveryDragStateLeavesTheButtonUp() {
        val states = listOf<(Rig) -> Unit>(
            // A tap's press held after its lift.
            { rig ->
                rig.down(100f, 100f, 0)
                rig.gestures.up(100, cancelled = false, inside = true)
            },
            // Pressed, not moved yet.
            { rig ->
                rig.down(100f, 100f, 0)
                rig.gestures.up(100, cancelled = false, inside = true)
                rig.down(100f, 100f, 250)
            },
            // Dragging.
            { rig ->
                rig.down(100f, 100f, 0)
                rig.gestures.up(100, cancelled = false, inside = true)
                rig.down(100f, 100f, 250)
                for (i in 1..8) rig.move(100f + i * 5f, 100f)
            },
            // Held after the lift.
            { rig -> dragAndLift(rig) },
            // Continued from the hold.
            { rig ->
                dragAndLift(rig)
                rig.down(100f, 100f, 700)
                rig.move(140f, 100f)
            },
        )
        for (state in states) {
            for (viaReleaseAll in listOf(false, true)) {
                val rig = Rig(2f)
                // The view wires releaseAll (pause, disconnect) to abort.
                rig.buttons.onReleaseAll = Runnable { rig.gestures.abort() }
                state(rig)
                if (viaReleaseAll) rig.buttons.releaseAll() else rig.gestures.abort()
                assertEquals(0, rig.buttons.mask)
                val masks = rig.masks.size
                rig.gestures.holdExpired()
                rig.gestures.tapReleaseDue(5_000)
                rig.gestures.up(5_000, cancelled = false, inside = true)
                assertEquals(masks, rig.masks.size)
                assertFalse(rig.gestures.dragHeldAfterLift)
            }
        }
    }

    @Test
    fun aDoubleClickGivesNoDragHaptics() {
        val rig = Rig(2f)
        rig.down(100f, 100f, 0)
        rig.gestures.up(100, cancelled = false, inside = true)
        rig.down(100f, 100f, 250)
        assertTrue(rig.gestures.up(330, cancelled = false, inside = true))
        assertFalse(rig.gestures.dragHeldAfterLift)
        assertTrue(rig.drags.isEmpty())
    }

    // 100 px down and 50 px right (density 1) as two separate two-finger scrolls.
    private fun scrollBothAxes(rig: Rig): Pair<Int, Int> {
        rig.down(100f, 100f, 0)
        rig.countChanged(100f, 100f, count = 2, inside = true)
        for (i in 1..10) rig.move(100f, 100f + i * 10f, count = 2)
        rig.gestures.up(5_000, cancelled = false, inside = true)
        val vertical = rig.totalWheelY
        rig.down(100f, 100f, 10_000)
        rig.countChanged(100f, 100f, count = 2, inside = true)
        for (i in 1..10) rig.move(100f + i * 5f, 100f, count = 2)
        rig.gestures.up(15_000, cancelled = false, inside = true)
        return vertical to rig.totalWheelX
    }

    @Test
    fun scrollSpeedScalesBothAxes() {
        for (speed in ScrollSpeed.entries) {
            val rig = Rig(1f).apply { scrollSpeed = speed }
            val (vertical, horizontal) = scrollBothAxes(rig)
            val f = TrackpadGestures.scrollFactor(speed)
            assertEquals(840 * f, vertical.toDouble(), 1.0)
            assertEquals(-330 * f, horizontal.toDouble(), 1.0)
        }
        assertTrue(TrackpadGestures.scrollFactor(ScrollSpeed.SLOW) < TrackpadGestures.scrollFactor(ScrollSpeed.NORMAL))
        assertTrue(TrackpadGestures.scrollFactor(ScrollSpeed.NORMAL) < 1.0)
        assertTrue(TrackpadGestures.scrollFactor(ScrollSpeed.FAST) > 1.0)
    }

    @Test
    fun scrollSpeedScalesCoastingButNotWhenItStarts() {
        val coasted = ScrollSpeed.entries.associateWith { speed ->
            val rig = Rig(2f).apply { scrollSpeed = speed }
            val last = flick(rig, 600f)
            val before = rig.steps.size
            rig.gestures.up(last / ms + 4, cancelled = false, inside = true)
            assertTrue(rig.gestures.startFling(last + 4 * ms))
            coast(rig, last + 4 * ms)
            rig.steps.drop(before).sumOf { it.wheelY }
        }
        val ratio = coasted.getValue(ScrollSpeed.FAST).toDouble() / coasted.getValue(ScrollSpeed.SLOW)
        val expected = TrackpadGestures.scrollFactor(ScrollSpeed.FAST) / TrackpadGestures.scrollFactor(ScrollSpeed.SLOW)
        assertEquals(expected, ratio, 0.05)
    }

    @Test
    fun aScrollSpeedChangeAppliesFromTheNextGesture() {
        val rig = Rig(1f)
        rig.down(100f, 100f, 0)
        rig.countChanged(100f, 100f, count = 2, inside = true)
        for (i in 1..5) rig.move(100f, 100f + i * 10f, count = 2)
        rig.scrollSpeed = ScrollSpeed.FAST
        for (i in 6..10) rig.move(100f, 100f + i * 10f, count = 2)
        rig.gestures.up(5_000, cancelled = false, inside = true)
        assertEquals(840 * NORMAL, rig.totalWheelY.toDouble(), 1.0)

        rig.down(100f, 100f, 10_000)
        rig.countChanged(100f, 100f, count = 2, inside = true)
        for (i in 1..10) rig.move(100f, 100f + i * 10f, count = 2)
        assertEquals(840 * NORMAL + 840 * TrackpadGestures.scrollFactor(ScrollSpeed.FAST), rig.totalWheelY.toDouble(), 2.0)
    }

    // Two fingers go down at a and b, then follow the tracks (one pair of points per sample). Density 1.
    private fun twoFingerTrack(rig: Rig, tracks: List<Pair<Pair<Float, Float>, Pair<Float, Float>>>) {
        val (a, b) = tracks.first()
        rig.down(a.first, a.second, 0)
        rig.countChanged((a.first + b.first) / 2, (a.second + b.second) / 2, 2, inside = true, span = dist(a, b))
        for ((p, q) in tracks.drop(1)) {
            rig.move((p.first + q.first) / 2, (p.second + q.second) / 2, count = 2, span = dist(p, q))
        }
    }

    private fun dist(a: Pair<Float, Float>, b: Pair<Float, Float>) =
        kotlin.math.hypot(a.first - b.first, a.second - b.second)

    private fun spread(steps: Int, from: Float, to: Float) = (0..steps).map { i ->
        val half = (from + (to - from) * i / steps) / 2
        (300f - half to 300f) to (300f + half to 300f)
    }

    @Test
    fun withPinchToZoomOffTwoThumbsThatSpreadWhileTheyPullDownScrollAndNeverHoldCtrl() {
        // Two thumbs scrolling: both pull down while they spread apart, which the pinch rule reads as a pinch.
        val rig = Rig(2f).apply { pinchToZoom = false }
        rig.down(100f, 100f, 0)
        rig.countChanged(150f, 100f, 2, inside = true, span = 100f, timeNanos = 8 * ms)
        for (i in 1..10) rig.move(150f, 100f + 3 * i, count = 2, t = (8 + 8L * i) * ms, span = 100f + 5 * i)
        assertTrue(rig.steps.isNotEmpty())
        assertTrue(rig.steps.all { it.modifiers == 0 && it.dx == 0 && it.dy == 0 && it.wheelY != 0 })
    }

    @Test
    fun withPinchToZoomOnTheSameSpreadingThumbsPinch() {
        val rig = Rig(2f).apply { pinchToZoom = true }
        rig.down(100f, 100f, 0)
        rig.countChanged(150f, 100f, 2, inside = true, span = 100f, timeNanos = 8 * ms)
        for (i in 1..10) rig.move(150f, 100f + 3 * i, count = 2, t = (8 + 8L * i) * ms, span = 100f + 5 * i)
        assertTrue(rig.steps.isNotEmpty())
        assertTrue(rig.steps.all { it.modifiers == TrackpadGestures.MODIFIER_CTRL })
    }

    @Test
    fun aPureSpreadIsAPinchWithCtrlAndEndsWithOneClearPacket() {
        val rig = Rig(1f)
        twoFingerTrack(rig, spread(10, 200f, 300f))
        assertTrue(rig.steps.isNotEmpty())
        assertTrue(rig.steps.all { it.modifiers == TrackpadGestures.MODIFIER_CTRL && it.wheelY > 0 && it.wheelX == 0 && it.dx == 0 })
        // 1.5 times the span: log2(1.5) doublings.
        assertEquals(TrackpadGestures.PINCH_UNITS_PER_DOUBLING * 0.585, rig.totalWheelY.toDouble(), 2.0)

        rig.countChanged(300f, 300f, 1, inside = true)
        assertEquals(Rig.Step(0, 0, 0, 0, 0), rig.steps.last())
        val sent = rig.steps.size
        assertFalse(rig.gestures.up(150, cancelled = false, inside = true))
        assertFalse(rig.gestures.startFling(150 * ms))
        assertEquals(sent, rig.steps.size)
        assertTrue(rig.masks.isEmpty())
    }

    @Test
    fun pinchingTogetherZoomsOut() {
        val rig = Rig(1f)
        twoFingerTrack(rig, spread(10, 300f, 150f))
        assertEquals(-TrackpadGestures.PINCH_UNITS_PER_DOUBLING, rig.totalWheelY.toDouble(), 2.0)
    }

    @Test
    fun spreadingWithOneFingerStillIsAPinch() {
        // The thumb stays put and the index finger moves away: the span changes twice as fast as the centroid moves.
        val rig = Rig(1f)
        twoFingerTrack(rig, (0..10).map { i -> (100f to 300f) to (300f + i * 10f to 300f) })
        assertTrue(rig.steps.isNotEmpty())
        assertTrue(rig.steps.all { it.modifiers == TrackpadGestures.MODIFIER_CTRL })
    }

    @Test
    fun aParallelMoveScrollsWithTheBitClear() {
        val rig = Rig(1f)
        twoFingerTrack(rig, (0..10).map { i -> (200f to 100f + i * 10f) to (400f to 100f + i * 10f) })
        assertTrue(rig.totalWheelY > 0)
        assertTrue(rig.steps.all { it.modifiers == 0 })
    }

    @Test
    fun aDiagonalParallelMoveWithTenPercentSpreadNoiseScrolls() {
        val rig = Rig(1f)
        // Each sample moves both fingers 7 px right and 7 px down while their span grows by 10 % of that travel.
        twoFingerTrack(
            rig,
            (0..10).map { i ->
                val c = 300f + i * 7f
                val half = (200f + 0.1f * i * 9.9f) / 2
                (c - half to c) to (c + half to c)
            },
        )
        assertTrue(rig.steps.isNotEmpty())
        assertTrue(rig.steps.all { it.modifiers == 0 })
    }

    @Test
    fun aRotationIsAScrollNotAPinch() {
        // Thumb at (300, 300), the other finger circles it 200 px away: the span never changes.
        val rig = Rig(1f)
        twoFingerTrack(
            rig,
            (0..12).map { i ->
                val angle = i * Math.PI / 24
                (300f to 300f) to ((300 + 200 * kotlin.math.cos(angle)).toFloat() to (300 + 200 * kotlin.math.sin(angle)).toFloat())
            },
        )
        assertTrue(rig.steps.isNotEmpty())
        assertTrue(rig.steps.all { it.modifiers == 0 })
    }

    @Test
    fun theScrollOrPinchDecisionNeverFlips() {
        val scroll = Rig(1f)
        twoFingerTrack(
            scroll,
            (0..5).map { i -> (200f to 100f + i * 10f) to (400f to 100f + i * 10f) } +
                (1..10).map { i -> (200f - i * 20f to 150f) to (400f + i * 20f to 150f) },
        )
        assertTrue(scroll.steps.all { it.modifiers == 0 })

        val pinch = Rig(1f)
        twoFingerTrack(
            pinch,
            spread(5, 200f, 300f) + (1..10).map { i -> (150f to 300f + i * 20f) to (450f to 300f + i * 20f) },
        )
        assertTrue(pinch.steps.all { it.modifiers == TrackpadGestures.MODIFIER_CTRL && it.dx == 0 && it.dy == 0 })
    }

    @Test
    fun aCancelledPinchStillClearsCtrl() {
        val rig = Rig(1f)
        twoFingerTrack(rig, spread(10, 200f, 300f))
        rig.gestures.up(150, cancelled = true, inside = true)
        assertEquals(Rig.Step(0, 0, 0, 0, 0), rig.steps.last())
    }

    @Test
    fun aPinchEndedByTheLinkDroppingSendsNothingFurther() {
        val rig = Rig(1f)
        rig.buttons.onReleaseAll = Runnable { rig.gestures.abort() }
        twoFingerTrack(rig, spread(10, 200f, 300f))
        val sent = rig.attempts
        rig.buttons.releaseAll()
        rig.move(300f, 300f, count = 2, span = 400f)
        rig.countChanged(300f, 300f, 1, inside = true)
        rig.gestures.up(150, cancelled = false, inside = true)
        assertEquals(sent, rig.attempts)
    }

    @Test
    fun aQuickSmallPinchIsNotARightClick() {
        val rig = Rig(1f)
        twoFingerTrack(rig, spread(3, 200f, 230f))
        rig.countChanged(300f, 300f, 1, inside = true)
        assertFalse(rig.gestures.up(120, cancelled = false, inside = true))
        assertTrue(rig.masks.isEmpty())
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
    fun pinchModifierBitMatchesNativeConstant() {
        assertEquals(1, TrackpadGestures.MODIFIER_CTRL)
        assertEquals(SynkNative.MODIFIER_CTRL, TrackpadGestures.MODIFIER_CTRL)
    }

    @Test
    fun pinchPacketsAndClearPacketForwardExactEventNanos() {
        val rig = Rig(1f)
        val t0 = 5_000_123_456L
        rig.gestures.down(200f, 300f, 5_000L, t0, accel = null, scrollSpeed = ScrollSpeed.NORMAL, pinchToZoom = true)
        rig.countChanged(300f, 300f, 2, inside = true, span = 200f, timeNanos = t0 + 1_000_000L)
        for (i in 1..6) {
            rig.move(300f, 300f, count = 2, t = t0 + i * 8_111_222L, span = 200f + i * 15f)
        }
        assertTrue(rig.steps.isNotEmpty())
        assertTrue(rig.times.all { it > t0 })

        val clearTime = t0 + 70_654_321L
        rig.countChanged(300f, 300f, 1, inside = true, timeNanos = clearTime)
        assertEquals(Rig.Step(0, 0, 0, 0, 0), rig.steps.last())
        assertEquals(clearTime, rig.times.last())
    }

    @Test
    fun cancelledPinchClearPacketForwardsExactUpNanos() {
        val rig = Rig(1f)
        val t0 = 9_000_111_222L
        rig.gestures.down(200f, 300f, 9_000L, t0, accel = null, scrollSpeed = ScrollSpeed.NORMAL, pinchToZoom = true)
        rig.countChanged(300f, 300f, 2, inside = true, span = 200f, timeNanos = t0 + 1_000_000L)
        for (i in 1..6) {
            rig.move(300f, 300f, count = 2, t = t0 + i * 8_000_000L, span = 200f + i * 15f)
        }

        val cancelNanos = 9_080_987_654L
        rig.gestures.up(timeMs = 9_080L, cancelled = true, inside = true, timeNanos = cancelNanos)
        assertEquals(Rig.Step(0, 0, 0, 0, 0), rig.steps.last())
        assertEquals(cancelNanos, rig.times.last())
    }

    @Test
    fun borderTouchOutsideBoundsDoesNotCancelDragHoldTimeout() {
        val rig = Rig(2f)
        dragAndLift(rig)
        var holdScheduled = rig.gestures.dragHeldAfterLift
        var flingStopped = false
        assertTrue(holdScheduled)

        // Touching the 1 dp pad border stops any fling but leaves the hold timer alive to release left.
        assertFalse(TrackpadView.acceptDown(inside = false, stopFling = { flingStopped = true }, cancelTimeouts = { holdScheduled = false }))
        assertTrue(flingStopped)
        assertTrue(holdScheduled)
        if (holdScheduled) rig.gestures.holdExpired()
        assertEquals(0, rig.buttons.mask)
        assertFalse(rig.gestures.dragHeldAfterLift)

        // An inside touch accepts the down and cancels the pending hold timer.
        val rig2 = Rig(2f)
        dragAndLift(rig2)
        holdScheduled = rig2.gestures.dragHeldAfterLift
        assertTrue(TrackpadView.acceptDown(inside = true, stopFling = {}, cancelTimeouts = { holdScheduled = false }))
        assertFalse(holdScheduled)
    }

    @Test
    fun padTapDoesNotDropAnOnScreenLeftHold() {
        val rig = Rig(2f)
        rig.buttons.press(left)
        rig.down(10f, 10f, 0)
        rig.gestures.up(100, cancelled = false, inside = true)
        rig.gestures.tapReleaseDue(300)
        assertEquals(left, rig.buttons.mask)
        assertEquals(listOf(left), rig.masks)
        rig.buttons.release(left)
        assertEquals(listOf(left, 0), rig.masks)
    }

    // A tap at (100, 100) lifting at 80 ms, then a press on the same spot at 200 ms that moves 4 px (2 dp)
    // every 8 ms to x = 140, holding the tap's one press throughout.
    private fun tapThenDrag(rig: Rig) {
        rig.down(100f, 100f, 0)
        assertTrue(rig.up(80))
        rig.down(100f, 100f, 200)
        for (i in 1..10) {
            rig.move(100f + 4 * i, 100f, t = (200 + 8L * i) * ms)
            assertEquals(listOf(left), rig.masks)
            // The slop is 16 px: the drag grabs once x passes 116.
            assertEquals(if (i >= 5) listOf(true) else emptyList(), rig.drags)
        }
    }

    @Test
    fun aQuickTapPressesAtTheLiftAndReleasesWhenTheTapWindowEnds() {
        val rig = Rig(2f)
        rig.down(100f, 100f, 0)
        assertTrue(rig.up(80))
        assertEquals(listOf(left), rig.masks)
        assertTrue(rig.gestures.tapPending)
        rig.gestures.tapReleaseDue(80 + TrackpadGestures.TAP_RELEASE_MS - 1)
        assertEquals(listOf(left), rig.masks)
        rig.gestures.tapReleaseDue(80 + TrackpadGestures.TAP_RELEASE_MS)
        assertEquals(listOf(left, 0), rig.masks)
        assertFalse(rig.gestures.tapPending)
        assertTrue(rig.steps.isEmpty())
    }

    @Test
    fun aQuickDoubleTapIsOneDoubleClick() {
        val rig = Rig(2f)
        rig.down(100f, 100f, 0)
        assertTrue(rig.up(80))
        rig.down(104f, 100f, 180)
        assertEquals(listOf(left), rig.masks)
        assertTrue(rig.up(250))
        assertEquals(listOf(left, 0, left, 0), rig.masks)
        assertFalse(rig.gestures.tapPending)
        rig.gestures.tapReleaseDue(450)
        assertEquals(listOf(left, 0, left, 0), rig.masks)
        assertTrue(rig.steps.isEmpty())
    }

    @Test
    fun aTapThenPressDragsWithTheTapsOnePress() {
        val rig = Rig(2f)
        tapThenDrag(rig)
        assertEquals(160, rig.totalDx)
        assertFalse(rig.gestures.tapPending)
        assertFalse(rig.up(600))
        assertTrue(rig.gestures.dragHeldAfterLift)
        assertEquals(listOf(left), rig.masks)
        rig.gestures.holdExpired()
        assertEquals(listOf(left, 0), rig.masks)
    }

    @Test
    fun aHesitantGrabThatNeverMovesIsNotADoubleClick() {
        val rig = Rig(2f)
        rig.down(100f, 100f, 0)
        rig.up(80)
        rig.down(100f, 100f, 200)
        assertFalse(rig.up(200 + TrackpadGestures.TAP_MAX_MS + 1))
        assertEquals(listOf(left, 0), rig.masks)
        assertTrue(rig.drags.isEmpty())
        assertFalse(rig.gestures.dragHeldAfterLift)
        assertFalse(rig.gestures.tapPending)
    }

    @Test
    fun aPressThatWaitsAndThenMovesStillDragsWithTheOnePress() {
        val rig = Rig(2f)
        rig.down(100f, 100f, 0)
        rig.up(80)
        rig.down(100f, 100f, 200)
        rig.move(140f, 100f, t = 500 * ms)
        assertEquals(listOf(left), rig.masks)
        assertEquals(listOf(true), rig.drags)
        assertEquals(160, rig.totalDx)
        assertFalse(rig.up(520))
        assertEquals(listOf(left), rig.masks)
        assertTrue(rig.gestures.dragHeldAfterLift)
    }

    @Test
    fun aFarTouchAfterATapReleasesItAndOnlyPoints() {
        val rig = Rig(2f)
        rig.down(100f, 100f, 0)
        rig.up(80)
        // 70 px is 35 dp, past the 32 dp double-tap distance.
        rig.down(170f, 100f, 150)
        assertEquals(listOf(left, 0), rig.masks)
        assertFalse(rig.gestures.tapPending)
        rig.move(210f, 100f, t = 170 * ms)
        assertEquals(160, rig.totalDx)
        assertFalse(rig.up(500))
        assertEquals(listOf(left, 0), rig.masks)
        assertTrue(rig.drags.isEmpty())
    }

    @Test
    fun aTouchAtOrAfterTheTapWindowReleasesTheTapItselfWhenTheTimerIsLate() {
        val rig = Rig(2f)
        rig.down(100f, 100f, 0)
        rig.up(80)
        rig.down(100f, 100f, 281)
        assertEquals(listOf(left, 0), rig.masks)
        assertTrue(rig.up(330))
        assertEquals(listOf(left, 0, left), rig.masks)
        rig.gestures.tapReleaseDue(530)
        assertEquals(listOf(left, 0, left, 0), rig.masks)

        val atTheEdge = Rig(2f)
        atTheEdge.down(100f, 100f, 0)
        atTheEdge.up(80)
        atTheEdge.down(100f, 100f, 80 + TrackpadGestures.TAP_RELEASE_MS)
        assertEquals(listOf(left, 0), atTheEdge.masks)

        val justInside = Rig(2f)
        justInside.down(100f, 100f, 0)
        justInside.up(80)
        justInside.down(100f, 100f, 80 + TrackpadGestures.TAP_RELEASE_MS - 1)
        assertEquals(listOf(left), justInside.masks)
    }

    @Test
    fun aTapThenTwoFingersReleasesLeftAndScrolls() {
        val rig = Rig(2f)
        rig.down(100f, 100f, 0)
        rig.up(80)
        rig.down(100f, 100f, 150)
        assertEquals(listOf(left), rig.masks)
        rig.countChanged(125f, 100f, count = 2, inside = true, timeNanos = 150 * ms)
        assertEquals(listOf(left, 0), rig.masks)
        for (i in 1..10) rig.move(125f, 100f + 10 * i, count = 2, t = (150 + 8L * i) * ms)
        assertTrue(rig.steps.isNotEmpty())
        assertTrue(rig.steps.all { it.dx == 0 && it.dy == 0 && it.modifiers == 0 })
        assertTrue(rig.totalWheelY > 0)
        assertEquals(listOf(left, 0), rig.masks)
    }

    @Test
    fun aTwoFingerTapRightClicksAtOnceAndLeavesNoTapPending() {
        val rig = Rig(2f)
        rig.down(100f, 100f, 0)
        rig.countChanged(125f, 100f, count = 2, inside = true, timeNanos = 10 * ms)
        rig.countChanged(150f, 100f, count = 1, inside = true, timeNanos = 60 * ms)
        assertTrue(rig.up(120))
        assertEquals(listOf(right, 0), rig.masks)
        assertFalse(rig.gestures.tapPending)
        assertTrue(rig.steps.isEmpty())
    }

    @Test
    fun abortingWhileATapIsPendingReleasesItForGood() {
        val rig = Rig(2f)
        rig.down(100f, 100f, 0)
        rig.up(80)
        rig.gestures.abort()
        assertEquals(0, rig.buttons.mask)
        assertEquals(listOf(left, 0), rig.masks)
        assertFalse(rig.gestures.tapPending)
        rig.gestures.tapReleaseDue(280)
        rig.down(100f, 100f, 150)
        assertEquals(listOf(left, 0), rig.masks)
    }

    @Test
    fun aDragContinuedWithinTheHoldKeepsTheOnePress() {
        val rig = Rig(2f)
        tapThenDrag(rig)
        assertFalse(rig.up(600))
        val back = 600 + TrackpadGestures.DRAG_HOLD_MS
        rig.down(300f, 300f, back)
        val before = rig.totalDx
        for (i in 1..8) rig.move(300f + 5 * i, 300f, t = (back + 8L * i) * ms)
        assertTrue(rig.totalDx > before)
        assertEquals(listOf(left), rig.masks)
        assertFalse(rig.up(back + 300))
        assertTrue(rig.gestures.dragHeldAfterLift)
        rig.gestures.holdExpired()
        assertEquals(listOf(left, 0), rig.masks)
        assertEquals(listOf(true, false), rig.drags)
    }

    @Test
    fun aTapDuringTheHoldLetsGoAndStartsNoPendingTap() {
        val rig = Rig(2f)
        tapThenDrag(rig)
        assertFalse(rig.up(600))
        rig.down(100f, 100f, 700)
        assertFalse(rig.up(760))
        assertEquals(listOf(left, 0), rig.masks)
        assertFalse(rig.gestures.tapPending)
        assertEquals(listOf(true, false), rig.drags)
        rig.down(100f, 100f, 800)
        assertTrue(rig.up(850))
        assertEquals(listOf(left, 0, left), rig.masks)
        rig.gestures.tapReleaseDue(1050)
        assertEquals(listOf(left, 0, left, 0), rig.masks)
    }

    @Test
    fun releaseAllWhileATapIsPendingLeavesNothingToSendLater() {
        val rig = Rig(2f)
        rig.buttons.onReleaseAll = Runnable { rig.gestures.abort() }
        rig.down(100f, 100f, 0)
        rig.up(80)
        rig.buttons.releaseAll()
        assertEquals(0, rig.buttons.mask)
        assertEquals(listOf(left, 0), rig.masks)
        rig.gestures.tapReleaseDue(280)
        rig.down(100f, 100f, 150)
        assertEquals(listOf(left, 0), rig.masks)
    }

    @Test
    fun aStaleTapTimerNeverReleasesALaterPress() {
        // The tap chained into a drag: the drag owns the press now.
        val chained = Rig(2f)
        chained.down(100f, 100f, 0)
        chained.up(80)
        chained.down(100f, 100f, 150)
        chained.move(140f, 100f, t = 200 * ms)
        chained.gestures.tapReleaseDue(280)
        assertEquals(listOf(left), chained.masks)

        // A newer tap is pending: the older tap's time is not yet its time.
        val newer = Rig(2f)
        newer.down(100f, 100f, 0)
        newer.up(80)
        newer.down(170f, 100f, 100)
        assertTrue(newer.up(150))
        assertEquals(listOf(left, 0, left), newer.masks)
        newer.gestures.tapReleaseDue(280)
        assertEquals(listOf(left, 0, left), newer.masks)
        newer.gestures.tapReleaseDue(350)
        assertEquals(listOf(left, 0, left, 0), newer.masks)
    }

    @Test
    fun aNormalMoveStartsWithinTwoSamplesAndLosesNothing() {
        val rig = Rig(2f)
        rig.down(100f, 100f, 0)
        rig.move(104f, 100f, t = 8 * ms)
        assertTrue(rig.steps.isEmpty())
        rig.move(108f, 100f, t = 16 * ms)
        assertEquals(listOf(Rig.Step(32, 0, 0, 0)), rig.steps)
        assertEquals(16 * ms, rig.times.last())
        for (i in 3..6) {
            rig.move(100f + 4 * i, 100f, t = 8 * i * ms)
            assertEquals(Rig.Step(16, 0, 0, 0), rig.steps.last())
        }
        assertEquals(96, rig.totalDx)
    }

    @Test
    fun aVerySlowStartWaitsAtMostTheHoldPlusOneSampleAndLosesNothing() {
        val rig = Rig(2f)
        rig.down(100f, 100f, 0)
        for (i in 1..25) {
            rig.move(100f + 0.5f * i, 100f, t = 8L * i * ms)
            if (i < 8) assertTrue("nothing by ${8 * i} ms", rig.steps.isEmpty())
            if (i == 8) assertEquals(listOf(Rig.Step(16, 0, 0, 0)), rig.steps)
        }
        assertEquals(50, rig.totalDx)
    }

    @Test
    fun tapJitterNeverMovesTheCursor() {
        val rig = Rig(2f)
        rig.down(100f, 100f, 0)
        for (i in 1..6) rig.move(if (i % 2 == 1) 102f else 98f, 100f, t = 8L * i * ms)
        assertTrue(rig.up(60))
        assertEquals(listOf(left), rig.masks)
        assertTrue(rig.steps.isEmpty())
    }

    @Test
    fun heldMotionOfATouchThatEndsAsATapIsDropped() {
        val rig = Rig(2f)
        rig.down(100f, 100f, 0)
        rig.move(105f, 100f, t = 20 * ms)
        assertTrue(rig.up(40))
        assertEquals(listOf(left), rig.masks)
        assertTrue(rig.steps.isEmpty())
    }

    @Test
    fun heldMotionOfATouchThatEndsAsNoTapIsSentAtTheLift() {
        val rig = Rig(2f)
        rig.down(100f, 100f, 0)
        rig.move(104f, 100f, t = 20 * ms)
        assertTrue(rig.steps.isEmpty())
        assertFalse(rig.up(TrackpadGestures.TAP_MAX_MS + 1))
        assertEquals(listOf(Rig.Step(16, 0, 0, 0)), rig.steps)
        assertEquals((TrackpadGestures.TAP_MAX_MS + 1) * ms, rig.times.last())
        assertTrue(rig.masks.isEmpty())
    }

    @Test
    fun aThumbRollUnderTheHoldNeverMovesTheCursorBeforeTheScroll() {
        val rig = Rig(2f)
        rig.down(100f, 100f, 0)
        rig.move(102f, 101f, t = 8 * ms)
        rig.move(104f, 102f, t = 16 * ms)
        rig.move(105f, 102f, t = 24 * ms)
        rig.countChanged(150f, 100f, count = 2, inside = true, timeNanos = 30 * ms)
        for (i in 1..10) rig.move(150f, 100f + 10 * i, count = 2, t = (30 + 8L * i) * ms)
        assertTrue(rig.steps.isNotEmpty())
        assertTrue(rig.steps.all { it.dx == 0 && it.dy == 0 && it.wheelY != 0 })
    }

    @Test
    fun aThumbRollPastTheHoldIsRewoundWhenTheSecondThumbLands() {
        val rig = Rig(2f)
        rig.down(100f, 100f, 0)
        rig.move(104f, 100f, t = 8 * ms)
        rig.move(108f, 100f, t = 16 * ms)
        rig.move(112f, 100f, t = 24 * ms)
        assertEquals(listOf(Rig.Step(32, 0, 0, 0), Rig.Step(16, 0, 0, 0)), rig.steps)
        rig.countChanged(150f, 100f, count = 2, inside = true, timeNanos = 40 * ms)
        assertEquals(Rig.Step(-48, 0, 0, 0), rig.steps.last())
        assertEquals(40 * ms, rig.times.last())
        val before = rig.steps.size
        for (i in 1..10) rig.move(150f, 100f + 10 * i, count = 2, t = (40 + 8L * i) * ms)
        assertTrue(rig.steps.drop(before).all { it.dx == 0 && it.dy == 0 && it.wheelY > 0 })
        assertEquals(0, rig.totalDx)
        assertEquals(0, rig.totalDy)
    }

    @Test
    fun aLateSecondFingerIsNotRewound() {
        val rig = Rig(2f)
        rig.down(100f, 100f, 0)
        for (i in 1..10) rig.move(100f + 4 * i, 100f, t = 10L * i * ms)
        rig.countChanged(165f, 100f, count = 2, inside = true, timeNanos = 200 * ms)
        assertTrue(rig.steps.none { it.dx < 0 })
        assertEquals(160, rig.totalDx)
    }

    @Test
    fun theRewindNeedsBothAQuickSecondFingerAndAShortRoll() {
        // 24 px is 12 dp, inside REWIND_MAX_DP: rewound at 150 ms after the touch, not at 151.
        fun roll(px: Float, secondMs: Long): Rig {
            val rig = Rig(2f)
            rig.down(100f, 100f, 0)
            for (i in 1..4) rig.move(100f + px * i / 4, 100f, t = 10L * i * ms)
            rig.countChanged(150f, 100f, count = 2, inside = true, timeNanos = secondMs * ms)
            return rig
        }
        assertEquals(0, roll(24f, TrackpadGestures.TWO_FINGER_REWIND_MS).totalDx)
        assertEquals(96, roll(24f, TrackpadGestures.TWO_FINGER_REWIND_MS + 1).totalDx)
        // 32 px is the 16 dp limit and is rewound; 34 px (17 dp) was a real move.
        assertEquals(0, roll(32f, 60).totalDx)
        assertEquals(136, roll(34f, 60).totalDx)
    }

    @Test
    fun staggeredLiftStillChecksTapSlopBeforeReanchoring() {
        for ((travel, moveMs) in listOf(3f to 100L, 30f to 100L, 30f to 211L)) {
            val rig = Rig(2f)
            rig.down(100f, 100f, 0)
            rig.countChanged(150f, 100f, 2, inside = true, timeNanos = 20 * ms)
            rig.countChanged(100f, 100f, 1, inside = true, timeNanos = 60 * ms)
            rig.move(100f + travel * rig.density, 100f, t = moveMs * ms)
            val tap = travel == 3f
            assertEquals(tap, rig.up(maxOf(160L, moveMs + 1)))
            assertEquals(if (tap) listOf(right, 0) else emptyList<Int>(), rig.masks)
            assertTrue(rig.steps.isEmpty())
        }
    }

    @Test
    fun aStaggeredLiftMovesNoCursorAndStillCoasts() {
        val rig = Rig(2f)
        val lift = flick(rig, 600f) + 8 * ms
        rig.countChanged(100f, 200f, count = 1, inside = true, timeNanos = lift)
        val before = rig.steps.size
        for (k in 1..3) rig.move(100f, 200f + 6 * k, t = lift + 20 * k * ms)
        rig.gestures.up(lift / ms + 80, cancelled = false, inside = true)
        assertEquals(before, rig.steps.size)
        assertTrue(rig.gestures.startFling(lift + 80 * ms))
        coast(rig, lift + 80 * ms)
        val fling = rig.steps.drop(before)
        assertTrue(fling.isNotEmpty())
        assertTrue(fling.all { it.dx == 0 && it.dy == 0 && it.wheelY > 0 })
    }

    @Test
    fun coastingIsNotJudgedAtTheFirstLiftOnceTheDebounceIsOver() {
        val rig = Rig(2f)
        val lift = flick(rig, 600f) + 8 * ms
        rig.countChanged(100f, 200f, count = 1, inside = true, timeNanos = lift)
        rig.gestures.up(lift / ms + TrackpadGestures.SCROLL_LIFT_MS + 1, cancelled = false, inside = true)
        assertFalse(rig.gestures.startFling(lift + (TrackpadGestures.SCROLL_LIFT_MS + 1) * ms))
    }

    @Test
    fun theRemainingFingerPointsAgainAfterTheDebounceWithoutAJump() {
        val rig = Rig(2f)
        rig.down(100f, 100f, 0)
        rig.countChanged(150f, 100f, count = 2, inside = true, timeNanos = 0)
        for (i in 1..10) rig.move(150f, 100f + 10 * i, count = 2, t = 8L * i * ms)
        val drop = 100 * ms
        rig.countChanged(200f, 150f, count = 1, inside = true, timeNanos = drop)
        val before = rig.steps.size
        rig.move(210f, 150f, t = drop + 100 * ms)
        rig.move(200f, 160f, t = drop + TrackpadGestures.SCROLL_LIFT_MS * ms - 1)
        rig.move(200f, 160f, t = drop + 160 * ms)
        assertEquals(before, rig.steps.size)
        rig.move(208f, 160f, t = drop + 168 * ms)
        assertEquals(before + 1, rig.steps.size)
        assertEquals(Rig.Step(32, 0, 0, 0), rig.steps.last())
    }

    @Test
    fun aStaggeredLiftAfterAPinchSendsOnlyTheClearPacket() {
        val rig = Rig(1f)
        twoFingerTrack(rig, spread(10, 200f, 300f))
        val pinch = rig.steps.size
        val drop = 100 * ms
        rig.countChanged(300f, 300f, 1, inside = true, timeNanos = drop)
        for (k in 1..10) rig.move(300f + 3 * k, 300f, t = drop + 8L * k * ms)
        assertFalse(rig.gestures.up(drop / ms + 80, cancelled = false, inside = true))
        assertEquals(listOf(Rig.Step(0, 0, 0, 0, 0)), rig.steps.drop(pinch))
        assertFalse(rig.gestures.startFling(drop + 80 * ms))
    }

    @Test
    fun aSecondFingerOnADragReleasesItWithNoRewind() {
        val rig = Rig(2f)
        tapThenDrag(rig)
        rig.countChanged(150f, 100f, count = 2, inside = true, timeNanos = 300 * ms)
        assertEquals(listOf(left, 0), rig.masks)
        assertTrue(rig.steps.none { it.dx < 0 })
        assertEquals(160, rig.totalDx)
    }

    @Test
    fun aTwoFingerTapWithAStaggeredSlidingLiftIsOnlyARightClick() {
        val rig = Rig(2f)
        rig.down(100f, 100f, 0)
        rig.countChanged(125f, 100f, count = 2, inside = true, timeNanos = 0)
        rig.countChanged(150f, 100f, count = 1, inside = true, timeNanos = 60 * ms)
        rig.move(156f, 100f, t = 100 * ms)
        assertTrue(rig.up(140))
        assertEquals(listOf(right, 0), rig.masks)
        assertTrue(rig.steps.isEmpty())
    }

    @Test
    fun twoThumbsLandingNearATapTakeTheRollBackBeforeLettingGo() {
        val rig = Rig(2f)
        rig.down(100f, 100f, 0)
        rig.up(80)
        rig.down(110f, 100f, 150)
        rig.move(114f, 101f, t = 158 * ms)
        rig.move(118f, 102f, t = 166 * ms)
        assertEquals(listOf(Rig.Step(32, 8, 0, 0)), rig.steps)
        val sink = rig.steps.size
        rig.countChanged(140f, 100f, count = 2, inside = true, timeNanos = 180 * ms)
        // The roll goes back while left is still held, then left is let go.
        assertEquals(Rig.Step(-32, -8, 0, 0), rig.steps.getOrNull(sink))
        assertEquals(listOf(left, left), rig.stepMasks)
        assertEquals(listOf(left, 0), rig.masks)
        assertEquals(0, rig.totalDx)
        assertEquals(0, rig.totalDy)
        assertTrue(rig.drags.isEmpty())
        val before = rig.steps.size
        for (i in 1..10) rig.move(140f, 100f + 10 * i, count = 2, t = (180 + 8L * i) * ms)
        val scroll = rig.steps.drop(before)
        assertTrue(scroll.isNotEmpty())
        assertTrue(scroll.all { it.dx == 0 && it.dy == 0 && it.wheelY > 0 })
    }
}
