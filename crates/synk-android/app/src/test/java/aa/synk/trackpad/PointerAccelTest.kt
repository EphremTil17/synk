package aa.synk.trackpad

import org.junit.Assert.assertEquals
import org.junit.Assert.assertTrue
import org.junit.Test
import kotlin.math.abs
import kotlin.math.pow
import kotlin.math.roundToLong
import kotlin.random.Random

class PointerAccelTest {

    private val density = 3f
    private val pxPerMm = density * 160.0 / 25.4

    private class Sent {
        val packets = mutableListOf<List<Int>>()
        var refuse = false
        val sink = PointerSink { x, y, wx, wy, _, _ ->
            if (!refuse) packets += listOf(x.toInt(), y.toInt(), wx.toInt(), wy.toInt())
            !refuse
        }

        val dx get() = packets.sumOf { it[0] }
        val biggest get() = packets.maxOf { maxOf(abs(it[0]), abs(it[1])) }

        fun encoded() = packets.joinToString(";") { it.joinToString(",") }
    }

    private fun gestures(sent: Sent, buttons: ButtonState = ButtonState { }) =
        TrackpadGestures(density, sent.sink, buttons)

    private fun nanosAt(i: Int, rate: Int) = (i * 1e9 / rate).roundToLong()

    /** Wire units sent for positions [mm] (finger travel along x, sample 0 is the touch-down) at [rate] Hz. */
    private fun unitsFor(mm: List<Double>, rate: Int, accel: AccelPreset?): Int {
        val sent = Sent()
        val g = gestures(sent)
        g.down((mm[0] * pxPerMm).toFloat(), 0f, 0, 0, accel, scrollSpeed = ScrollSpeed.NORMAL)
        for (i in 1 until mm.size) {
            g.move((mm[i] * pxPerMm).toFloat(), 0f, 1, 0f, true, nanosAt(i, rate))
        }
        return sent.dx
    }

    private fun constantSpeed(distanceMm: Double, speed: Double, rate: Int): List<Double> {
        val n = (distanceMm / speed * rate).roundToLong().toInt()
        return List(n + 1) { distanceMm * it / n }
    }

    private fun minimumJerk(distanceMm: Double, durationS: Double, rate: Int): List<Double> {
        val n = (durationS * rate).roundToLong().toInt()
        return List(n + 1) {
            val tau = it.toDouble() / n
            distanceMm * (10 * tau.pow(3) - 15 * tau.pow(4) + 6 * tau.pow(5))
        }
    }

    private fun assertUnits(expected: Int, actual: Int) =
        assertEquals("wire units", expected.toDouble(), actual.toDouble(), 1.0)

    @Test
    fun eachPresetFollowsItsLineAndStopsAtTheCap() {
        // speed mm/s -> gain px/mm at 0, 50, 100, 250 and 1000 mm/s
        val table = mapOf(
            AccelPreset.GENTLE to listOf(11.0, 16.0, 21.0, 36.0, 70.0),
            AccelPreset.BALANCED to listOf(10.0, 18.0, 26.0, 50.0, 70.0),
            AccelPreset.STRONG to listOf(9.0, 21.0, 33.0, 69.0, 70.0),
        )
        val speeds = listOf(0.0, 50.0, 100.0, 250.0, 1000.0)
        for ((preset, gains) in table) {
            for ((v, s) in speeds.zip(gains)) {
                assertEquals("$preset gain at $v mm/s", s, PointerAccel.gain(v, preset), 1e-9)
                assertEquals("$preset factor at $v mm/s", s / 15.748, PointerAccel.factor(v, preset), 1e-4)
            }
        }
    }

    @Test
    fun theGainNeverFallsAndNeverJumps() {
        for (preset in AccelPreset.entries) {
            var previous = PointerAccel.gain(0.0, preset)
            var v = 0.5
            while (v <= 2000.0) {
                val gain = PointerAccel.gain(v, preset)
                assertTrue("$preset falls at $v mm/s", gain >= previous)
                assertTrue("$preset jumps at $v mm/s", gain - previous <= preset.slope * 0.5 + 1e-9)
                assertTrue(gain <= PointerAccel.CAP)
                previous = gain
                v += 0.5
            }
        }
    }

    @Test
    fun strongerPresetsAreFasterAboveTwentyFiveMmPerSecond() {
        val (gentle, balanced, strong) = AccelPreset.entries
        // Strong reaches the cap at 254 mm/s, Balanced at 375 and Gentle at 590: from there the order is only weak.
        var v = 25.5
        while (v < 250.0) {
            assertTrue("at $v mm/s", PointerAccel.gain(v, gentle) < PointerAccel.gain(v, balanced))
            assertTrue("at $v mm/s", PointerAccel.gain(v, balanced) < PointerAccel.gain(v, strong))
            v += 0.5
        }
        while (v <= 2000.0) {
            assertTrue("at $v mm/s", PointerAccel.gain(v, gentle) <= PointerAccel.gain(v, balanced))
            assertTrue("at $v mm/s", PointerAccel.gain(v, balanced) <= PointerAccel.gain(v, strong))
            v += 0.5
        }
        assertEquals(PointerAccel.CAP, PointerAccel.gain(590.0, gentle), 1e-9)
    }

    @Test
    fun theSlowestMovesStartHigherOnGentle() {
        val (gentle, balanced, strong) = AccelPreset.entries
        assertTrue(PointerAccel.gain(0.0, gentle) > PointerAccel.gain(0.0, balanced))
        assertTrue(PointerAccel.gain(0.0, balanced) > PointerAccel.gain(0.0, strong))
    }

    @Test
    fun theLargestPacketAtStrongStaysInsideTheShortRange() {
        // A whole 75 mm pad crossed in one sample at the 4 ms minimum span (18750 mm/s) reads the cap: 75 mm * 70 px/mm * 3.2.
        val sent = Sent()
        val g = gestures(sent)
        g.down(0f, 0f, 0, 0, accel = AccelPreset.STRONG, scrollSpeed = ScrollSpeed.NORMAL)
        g.move((75 * pxPerMm).toFloat(), 0f, 1, 0f, true, 1_000_000)
        assertTrue("packet ${sent.biggest}", sent.biggest in 16_000 until Short.MAX_VALUE.toInt())
    }

    @Test
    fun constantSpeedMovesSendTheirLineOfGain() {
        // After the seeded first step the estimator reads the constant speed, so units = mm * 3.2 * gain(v).
        for (preset in AccelPreset.entries) {
            for (rate in listOf(240, 120)) {
                for ((mm, v) in listOf(2.0 to 5.0, 10.0 to 20.0, 20.0 to 100.0, 40.0 to 500.0)) {
                    // The step count is rounded, so the speed actually sent is a little off the nominal one.
                    val actualSpeed = mm * rate / (mm / v * rate).roundToLong()
                    val expected = mm * 3.2 * PointerAccel.gain(actualSpeed, preset)
                    assertEquals("$preset $mm mm at $v mm/s, $rate Hz", expected, unitsFor(constantSpeed(mm, v, rate), rate, preset).toDouble(), 2.0)
                }
            }
        }
    }

    @Test
    fun aHalfPadFlickOnBalancedCrossesAboutOneMonitorAndAHalf() {
        // 32 mm in 130 ms, minimum jerk (peak 460 mm/s): wire units / 3.2 are screen px at sensitivity 1.
        for (rate in listOf(240, 120)) {
            val px = unitsFor(minimumJerk(32.0, 0.130, rate), rate, AccelPreset.BALANCED) / 3.2
            assertEquals("$rate Hz: $px px", 1870.0, px, 40.0)
        }
    }

    @Test
    fun noPacketExceedsTheShortRangeAtMaxGain() {
        // 2000 mm/s at 120 Hz: 16.7 mm per sample at the 70 px/mm cap, about 3740 units.
        val sent = Sent()
        val g = gestures(sent)
        g.down(0f, 0f, 0, 0, accel = AccelPreset.STRONG, scrollSpeed = ScrollSpeed.NORMAL)
        repeat(200) { g.move(((it + 1) * 16.7 * pxPerMm).toFloat(), 0f, 1, 0f, true, nanosAt(it + 1, 120)) }
        assertTrue(sent.biggest in 1..Short.MAX_VALUE)
        assertTrue(sent.biggest < 4000)
    }

    @Test
    fun trackerUsesTheRealTimestampsOverTheWindowWithAMinimumSpan() {
        val t = SpeedTracker(10.0)
        t.seed(0, 0f, 0f)
        // 1 mm in 1 ms would be 1000 mm/s; the 4 ms minimum span reads it as 250.
        assertEquals(250.0, t.speed(1_000_000, 10f, 0f), 1e-9)
        // Samples every 8 ms at 1 mm each, 125 mm/s steady: the window holds the last 4 steps.
        t.seed(0, 0f, 0f)
        var v = 0.0
        for (i in 1..10) v = t.speed(i * 8_000_000L, i * 10f, 0f)
        assertEquals(125.0, v, 1e-9)
    }

    @Test
    fun trackerDropsToAverageOverTheLastStepAfterAPause() {
        val t = SpeedTracker(10.0)
        t.seed(0, 0f, 0f)
        for (i in 1..5) t.speed(i * 4_000_000L, i * 10f, 0f)
        // 100 ms later the window holds only the previous sample: 1 mm over 100 ms.
        assertEquals(10.0, t.speed(120_000_000, 60f, 0f), 1e-9)
    }

    @Test
    fun aTrackerWithNoEarlierSampleReadsZero() {
        assertEquals(0.0, SpeedTracker(10.0).speed(5, 1f, 1f), 0.0)
    }

    @Test
    fun aRestingTouchDownGetsTheLowGainNotASpike() {
        // The first sample after down is a 0.1 mm step 1 ms later: 25 mm/s at worst, never the flick gain.
        // It is held back; a second 0.1 mm step goes out with it once the 60 ms motion hold is over.
        val sent = Sent()
        val g = gestures(sent)
        g.down(0f, 0f, 0, 0, accel = AccelPreset.STRONG, scrollSpeed = ScrollSpeed.NORMAL)
        g.move((0.1 * pxPerMm).toFloat(), 0f, 1, 0f, true, 1_000_000)
        assertEquals(0, sent.dx)
        g.move((0.2 * pxPerMm).toFloat(), 0f, 1, 0f, true, TrackpadGestures.MOTION_HOLD_MS * 1_000_000)
        assertTrue(sent.dx > 0)
        assertTrue(sent.dx <= (0.2 * 3.2 * PointerAccel.gain(25.0, AccelPreset.STRONG)).toInt() + 1)
    }

    @Test
    fun aPauseDropsTheGainBackToTheBase() {
        val sent = Sent()
        val g = gestures(sent)
        g.down(0f, 0f, 0, 0, accel = AccelPreset.STRONG, scrollSpeed = ScrollSpeed.NORMAL)
        var x = 0f
        for (i in 1..20) {
            x += 40f
            g.move(x, 0f, 1, 0f, true, i * 8_000_000L)
        }
        val before = sent.dx
        x += 18.9f
        g.move(x, 0f, 1, 0f, true, 500_000_000)
        // 1 mm after a long pause is 1 mm / 340 ms, about 2.9 mm/s: gain 9.7 px/mm, 31 wire units.
        assertTrue(sent.dx - before in 30..32)
    }

    private val ms = 1_000_000L

    /** One finger at about 265 mm/s along x for 80 ms from (100, 100): returns the last x. */
    private fun flingOneFinger(g: TrackpadGestures): Float {
        g.down(100f, 100f, 0, 0, accel = AccelPreset.STRONG, scrollSpeed = ScrollSpeed.NORMAL)
        var x = 100f
        for (i in 1..10) {
            x += 40f
            g.move(x, 100f, 1, 0f, true, i * 8 * ms)
        }
        return x
    }

    @Test
    fun aFingerCountChangeReseedsSoTheCentroidJumpIsNotSpeed() {
        val sent = Sent()
        val g = gestures(sent)
        val x = flingOneFinger(g)
        g.pointerCountChanged(x + 300f, 100f, count = 2, span = 0f, inside = true, timeNanos = 88 * ms)
        g.pointerCountChanged(x + 300f, 100f, count = 1, span = 0f, inside = true, timeNanos = 96 * ms)
        val before = sent.dx
        // The finger points again from where it is once the count-drop debounce is over. 1 px over the
        // 60 ms motion hold is about 0.9 mm/s: the floor gain gives 1 unit. A centroid jump counted as
        // speed would read as about 70 mm/s and give 4.
        g.move(x + 300f, 100f, 1, 0f, true, (96 + TrackpadGestures.SCROLL_LIFT_MS) * ms)
        g.move(x + 301f, 100f, 1, 0f, true, (96 + TrackpadGestures.SCROLL_LIFT_MS + TrackpadGestures.MOTION_HOLD_MS) * ms)
        assertEquals(1, sent.dx - before)
    }

    @Test
    fun reEnteringThePadReseedsSoTheJumpIsNotSpeed() {
        val sent = Sent()
        val g = gestures(sent)
        val x = flingOneFinger(g)
        g.move(x + 500f, 100f, 1, 0f, false, 88 * ms)
        g.move(x + 300f, 100f, 1, 0f, true, 96 * ms)
        val before = sent.dx
        g.move(x + 301f, 100f, 1, 0f, true, 104 * ms)
        assertTrue(sent.dx - before <= 1)
    }

    @Test
    fun scrollAndFlingAreTheSameWithAccelerationOnOrOff() {
        fun run(accel: AccelPreset?): List<List<Int>> {
            val sent = Sent()
            val g = gestures(sent)
            g.down(100f, 100f, 0, 0, accel, scrollSpeed = ScrollSpeed.NORMAL)
            g.pointerCountChanged(100f, 100f, count = 2, span = 0f, inside = true, timeNanos = 0)
            var y = 100f
            for (i in 1..25) {
                y += 20f
                g.move(100f, y, 2, 0f, true, i * 8 * ms)
            }
            g.up(200, cancelled = false, inside = true)
            check(g.startFling(208 * ms))
            for (frame in 1..30) {
                if (!g.flingStep(208 * ms + frame * 16 * ms)) break
            }
            return sent.packets
        }
        val off = run(null)
        assertTrue(off.size > 25)
        assertTrue(off.all { it[0] == 0 && it[1] == 0 && it[3] != 0 })
        assertEquals(off, run(AccelPreset.STRONG))
    }

    @Test
    fun tapsAndDoubleTapsClickTheSameWithAccelerationOn() {
        val masks = mutableListOf<Int>()
        val g = gestures(Sent(), ButtonState { masks += it })
        g.down(100f, 100f, 0, 0, accel = AccelPreset.STRONG, scrollSpeed = ScrollSpeed.NORMAL)
        assertTrue(g.up(100, cancelled = false, inside = true))
        g.down(100f, 100f, 200, 200 * ms, accel = AccelPreset.STRONG, scrollSpeed = ScrollSpeed.NORMAL)
        assertTrue(g.up(260, cancelled = false, inside = true))
        g.down(300f, 300f, 2000, 2000 * ms, accel = AccelPreset.STRONG, scrollSpeed = ScrollSpeed.NORMAL)
        g.pointerCountChanged(300f, 300f, count = 2, span = 0f, inside = true, timeNanos = 2010 * ms)
        assertTrue(g.up(2060, cancelled = false, inside = true))
        assertEquals(listOf(1, 0, 1, 0, 2, 0), masks)
    }

    @Test
    fun aDragIsAcceleratedLikeOrdinaryPointing() {
        fun drag(accel: AccelPreset?): Int {
            val sent = Sent()
            val g = gestures(sent)
            g.down(100f, 100f, 0, 0, accel, scrollSpeed = ScrollSpeed.NORMAL)
            g.up(50, cancelled = false, inside = true)
            g.down(100f, 100f, 150, 150 * ms, accel, scrollSpeed = ScrollSpeed.NORMAL)
            for (i in 1..10) g.move(100f + 40f * i, 100f, 1, 0f, true, (150 + i * 8) * ms)
            return sent.dx
        }
        // 400 px in 80 ms is about 265 mm/s, far above the speed where the curve matches the linear mapping.
        assertTrue(drag(AccelPreset.STRONG) > 2 * drag(null))
    }

    /**
     * One touch sequence over both axes with a refused send, a two-finger scroll and a trip off the
     * pad. [down] and [countChanged] bind it to the API in use.
     */
    private fun offScenario(
        sent: Sent,
        g: TrackpadGestures,
        down: (Float, Float, Long) -> Unit,
        countChanged: (Float, Float, Int, Long) -> Unit,
    ) {
        val random = Random(11)
        var x = 300f
        var y = 500f
        var t = 0L
        fun step(count: Int = 1, inside: Boolean = true) {
            x += random.nextInt(-25, 26) * 0.37f
            y += random.nextInt(-25, 26) * 0.37f
            t += random.nextLong(4, 13) * ms
            g.move(x, y, count, 0f, inside, t)
        }
        down(x, y, 0)
        for (i in 1..25) {
            sent.refuse = i in 10..12
            step()
        }
        sent.refuse = false
        countChanged(x, y, 2, t)
        repeat(10) { step(count = 2) }
        countChanged(x, y, 1, t)
        repeat(12) { step() }
        step(inside = false)
        step()
        repeat(5) { step() }
    }

    @Test
    fun offSendsExactlyTheBytesOfTheCodeBeforeAcceleration() {
        val sent = Sent()
        val g = gestures(sent)
        offScenario(
            sent,
            g,
            down = { x, y, t -> g.down(x, y, t / ms, t, accel = null, scrollSpeed = ScrollSpeed.NORMAL) },
            countChanged = { x, y, n, t -> g.pointerCountChanged(x, y, n, span = 0f, inside = true, timeNanos = t) },
        )
        // Captured by running this scenario against the commit before acceleration existed; the wheel
        // packets since follow the Normal scroll speed and the scroll-or-pinch decision. Since the motion
        // start hold the first two packets go out as one, and every one-finger sample after the count
        // drop (at 266 ms; the last is at 415 ms) falls inside the 150 ms debounce.
        assertEquals(OFF_PACKETS, sent.encoded())
    }

    private companion object {
        const val OFF_PACKETS =
            "-17,19,0,0;13,4,0,0;-18,-17,0,0;-4,24,0,0;-13,-10,0,0;9,20,0,0;-21,2,0,0;" +
                "20,-24,0,0;13,-77,0,0;-14,19,0,0;1,-18,0,0;21,0,0,0;5,13,0,0;11,11,0,0;-12,8,0,0;" +
                "22,19,0,0;-23,6,0,0;19,8,0,0;-12,0,0,0;-20,-4,0,0;-24,18,0,0;0,0,0,-44;0,0,0,-1;" +
                "0,0,0,-21;0,0,0,13;0,0,0,19;0,0,0,-19;0,0,0,-12"
    }
}
