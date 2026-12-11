package aa.synk.ui.components

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test
import kotlin.random.Random

class GlideTest {

    // Three equal options with gaps, so the middle one has room on both sides.
    private val tabs = listOf(
        Glide.Span(0f, 100f),
        Glide.Span(110f, 210f),
        Glide.Span(220f, 320f),
    )

    // Far rails around a short option at 0 and another 100 px right of it, so the rendered clamp
    // never touches the springs and one move shows each edge's raw spring.
    private val open = listOf(
        Glide.Span(-1000f, -990f),
        Glide.Span(0f, 10f),
        Glide.Span(100f, 110f),
        Glide.Span(990f, 1000f),
    )

    private fun glideOn(index: Int, spans: List<Glide.Span> = tabs): Glide = Glide().apply {
        select(index, animate = false)
        setSpans(spans)
    }

    private fun assertInside(glide: Glide, lowest: Float, highest: Float) {
        assertTrue("left ${glide.left}", glide.left >= lowest)
        assertTrue("left ${glide.left} right ${glide.right}", glide.left <= glide.right)
        assertTrue("right ${glide.right}", glide.right <= highest)
    }

    @Test
    fun g1TheLeadEdgePeaksAbout9Point7PercentOverAndTheTrailEdgeAbout0Point7() {
        val glide = glideOn(1, open)
        glide.select(2, animate = true)
        var rightPeak = 0f
        var leftPeak = 0f
        var elapsed = 0f
        while (glide.moving) {
            glide.step(0.001f)
            elapsed += 0.001f
            rightPeak = maxOf(rightPeak, glide.right)
            leftPeak = maxOf(leftPeak, glide.left)
        }
        // Moving right the right edge leads (10 -> 110) and the left edge trails (0 -> 100).
        assertEquals(109.7f + 10f, rightPeak, 0.5f)
        assertEquals(100.7f, leftPeak, 0.3f)
        assertTrue("settled after $elapsed s", elapsed < 1.2f)
        assertEquals(100f, glide.left, 0f)
        assertEquals(110f, glide.right, 0f)
    }

    @Test
    fun g1MovingLeftTheLeftEdgeLeadsAndSettlesInTime() {
        val glide = glideOn(2, open)
        glide.select(1, animate = true)
        var leftLow = 100f
        var rightLow = 110f
        var elapsed = 0f
        while (glide.moving) {
            glide.step(0.001f)
            elapsed += 0.001f
            leftLow = minOf(leftLow, glide.left)
            rightLow = minOf(rightLow, glide.right)
        }
        assertEquals(-9.7f, leftLow, 0.5f)
        assertEquals(10f - 0.7f, rightLow, 0.3f)
        assertTrue("settled after $elapsed s", elapsed < 1.2f)
    }

    private fun trajectory(frameTimes: List<Float>): List<Pair<Float, Float>> {
        val glide = glideOn(1, open)
        glide.select(2, animate = true)
        var t = 0f
        return frameTimes.map { dt ->
            glide.step(dt)
            t += dt
            t to glide.right
        }
    }

    @Test
    fun g2TheTrajectoryDoesNotDependOnTheFrameInterval() {
        val random = Random(7)
        val at60 = trajectory(List(60) { 1f / 60f })
        val at120 = trajectory(List(120) { 1f / 120f })
        val uneven = trajectory(List(120) { 0.004f + random.nextFloat() * 0.02f })
        // Compare at the uneven run's own timestamps, against a very fine reference.
        val fine = trajectory(List(6000) { 0.0002f })
        fun reference(t: Float) = fine.minBy { kotlin.math.abs(it.first - t) }.second
        for (run in listOf(at60, at120, uneven)) {
            for ((t, position) in run) assertEquals("at $t", reference(t), position, 0.5f)
        }
    }

    @Test
    fun g3TheLeadingEdgeIsTheOneInTheDirectionOfTravel() {
        val right = glideOn(1, open).apply { select(2, animate = true) }
        right.step(1f / 60f)
        // The right edge (LEAD, stiffer) has travelled further than the left edge (TRAIL).
        assertTrue(right.right - 10f > right.left - 0f)

        val left = glideOn(2, open).apply { select(1, animate = true) }
        left.step(1f / 60f)
        assertTrue(100f - left.left > 110f - left.right)
    }

    @Test
    fun g4RetargetingKeepsPositionAndVelocity() {
        val glide = glideOn(0, open.drop(1))
        glide.select(1, animate = true)
        repeat(8) { glide.step(1f / 60f) }
        val left = glide.left
        val right = glide.right
        glide.select(0, animate = true)
        assertEquals(left, glide.left, 0f)
        assertEquals(right, glide.right, 0f)
        // A zero-length frame changes nothing, so the velocity has not been reset or lost.
        glide.step(0f)
        assertEquals(left, glide.left, 0f)
        // And the next frame carries on in the direction it was already going, not from rest.
        val before = glide.right
        glide.step(1f / 60f)
        assertTrue(glide.right > before)
    }

    @Test
    fun g5TheRenderedPillStaysInsideTheOutermostOptionsForAnyTaps() {
        val random = Random(11)
        repeat(50) {
            val glide = glideOn(random.nextInt(3))
            repeat(400) {
                if (random.nextInt(6) == 0) glide.select(random.nextInt(3), animate = true)
                glide.step(random.nextFloat() * 0.04f)
                assertInside(glide, 0f, 320f)
            }
        }
    }

    @Test
    fun g6AJumpToTheLastOptionStopsFlushButTheMiddleOptionBounces() {
        val long = glideOn(0)
        long.select(2, animate = true)
        var highest = 0f
        while (long.moving) {
            long.step(1f / 120f)
            highest = maxOf(highest, long.right)
        }
        assertEquals(320f, highest, 0f)

        val short = glideOn(0)
        short.select(1, animate = true)
        var overshoot = 0f
        while (short.moving) {
            short.step(1f / 120f)
            overshoot = maxOf(overshoot, short.right)
        }
        assertTrue("overshoot $overshoot", overshoot > 210f + 5f)
    }

    @Test
    fun g7FirstLayoutAndRemeasureSnapAndReducedMotionSnapsEverySelect() {
        val glide = Glide()
        glide.select(1, animate = true)
        assertFalse(glide.measured)
        glide.setSpans(tabs)
        assertEquals(110f, glide.left, 0f)
        assertEquals(210f, glide.right, 0f)
        assertFalse(glide.moving)

        glide.setSpans(tabs.map { Glide.Span(it.left * 2f, it.right * 2f) })
        assertEquals(220f, glide.left, 0f)
        assertEquals(420f, glide.right, 0f)
        assertFalse(glide.moving)

        glide.select(2, animate = false)
        assertEquals(440f, glide.left, 0f)
        assertFalse(glide.moving)
    }

    @Test
    fun anUnchangedRemeasureDoesNotInterruptAGlide() {
        val glide = glideOn(0)
        glide.select(2, animate = true)
        glide.step(1f / 60f)
        glide.setSpans(tabs.toList())
        assertTrue(glide.moving)
    }

    @Test
    fun g9TheSwitchKnobStaysInsideTheTrackForAnyToggling() {
        // Knob 20 wide in a 46 wide track with 3 padding.
        val knob = listOf(Glide.Span(3f, 23f), Glide.Span(23f, 43f))
        val random = Random(5)
        repeat(50) {
            val glide = glideOn(0, knob)
            var on = false
            repeat(300) {
                if (random.nextInt(5) == 0) {
                    on = !on
                    glide.select(if (on) 1 else 0, animate = true)
                }
                glide.step(random.nextFloat() * 0.05f)
                assertInside(glide, 3f, 43f)
            }
        }
    }

    @Test
    fun aStalledFrameNeverProducesAJump() {
        val capped = glideOn(0, open.drop(1)).apply { select(1, animate = true) }
        val fine = glideOn(0, open.drop(1)).apply { select(1, animate = true) }
        capped.step(5f)
        fine.step(Glide.MAX_DT)
        assertEquals(fine.right, capped.right, 0f)
    }
}
