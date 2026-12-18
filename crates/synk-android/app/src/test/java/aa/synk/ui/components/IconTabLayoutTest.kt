package aa.synk.ui.components

import org.junit.Assert.assertArrayEquals
import org.junit.Assert.assertEquals
import org.junit.Assert.assertTrue
import org.junit.Test

class IconTabLayoutTest {

    @Test
    fun theSelectedOptionTakesWhatTheClosedOnesLeave() {
        // 390 dp screen: 350 dp bar, 4 dp padding each side and a 1 dp border leave 340 for four options.
        assertArrayEquals(intArrayOf(148, 64, 64, 64), IconTabLayout.widths(4, 0, 340, 64))
        assertArrayEquals(intArrayOf(64, 64, 148, 64), IconTabLayout.widths(4, 2, 340, 64))
    }

    @Test
    fun aNarrowBarShrinksTheClosedOptionsSoTheTotalStillFits() {
        val w = IconTabLayout.widths(4, 1, 200, 64)
        assertEquals(200, w.sum())
        assertArrayEquals(intArrayOf(50, 50, 50, 50), w)
    }

    @Test
    fun spansSitSideBySideFromTheStart() {
        val spans = IconTabLayout.spans(intArrayOf(148, 64, 64, 64), 4f)
        assertEquals(Glide.Span(4f, 152f), spans[0])
        assertEquals(Glide.Span(152f, 216f), spans[1])
        assertEquals(344f, spans[3].right)
    }

    @Test
    fun widthsInBetweenKeepTheTotalAndReachTheTargetAtTheEnd() {
        val from = intArrayOf(148, 64, 64, 64)
        val to = intArrayOf(64, 64, 64, 148)
        for (f in listOf(0f, 0.1f, 0.33f, 0.5f, 0.77f, 1f)) assertEquals(340, IconTabLayout.between(from, to, f).sum())
        assertArrayEquals(from, IconTabLayout.between(from, to, 0f))
        assertArrayEquals(to, IconTabLayout.between(from, to, 1f))
        assertArrayEquals(to, IconTabLayout.between(from, to, 1.4f))
        assertArrayEquals(intArrayOf(106, 64, 64, 106), IconTabLayout.between(from, to, 0.5f))
    }

    @Test
    fun progressFollowsThePillAndIsClampedAgainstOvershoot() {
        assertEquals(0f, IconTabLayout.progress(100f, 300f, 100f), 0f)
        assertEquals(0.5f, IconTabLayout.progress(100f, 300f, 200f), 0f)
        assertEquals(1f, IconTabLayout.progress(100f, 300f, 320f), 0f)
        assertEquals(1f, IconTabLayout.progress(300f, 100f, 90f), 0f)
        assertEquals(1f, IconTabLayout.progress(50f, 50f, 0f), 0f)
    }

    @Test
    fun opennessRunsFromClosedToOpen() {
        assertEquals(0f, IconTabLayout.openness(64, 64, 148), 0f)
        assertEquals(0.5f, IconTabLayout.openness(106, 64, 148), 0f)
        assertEquals(1f, IconTabLayout.openness(148, 64, 148), 0f)
    }

    @Test
    fun ac9TabSwitchAnimationMovesPillAndWidensSelectedTabIntoReusableBuffer() {
        val total = 340
        val closed = 64
        val start = 4f
        val fromWidths = IconTabLayout.widths(4, 0, total, closed)
        val toWidths = IconTabLayout.widths(4, 2, total, closed)
        val glide = Glide()
        glide.reflow(IconTabLayout.spans(fromWidths, start), index = 0, animate = false)

        val toSpans = IconTabLayout.spans(toWidths, start)
        val fromCentre = (glide.left + glide.right) / 2f
        val toCentre = (toSpans[2].left + toSpans[2].right) / 2f
        glide.reflow(toSpans, index = 2, animate = true)

        val buffer = IntArray(4)
        val seenTab2Widths = mutableListOf<Int>()
        val seenPillLefts = mutableListOf<Float>()
        var frames = 0
        while (glide.moving && frames < 240) {
            glide.step(1f / 60f)
            val f = if (glide.moving) IconTabLayout.progress(fromCentre, toCentre, (glide.left + glide.right) / 2f) else 1f
            IconTabLayout.betweenInto(fromWidths, toWidths, f, buffer)
            assertEquals("frame $frames width total drifted", total, buffer.sum())
            seenTab2Widths += buffer[2]
            seenPillLefts += glide.left
            frames++
        }

        assertTrue("animation should run multiple frames", frames > 5)
        assertTrue("pill should move rightward toward tab 2", seenPillLefts.last() > seenPillLefts.first())
        assertTrue(
            "selected tab should pass through intermediate widths while widening",
            seenTab2Widths.any { it in (closed + 1) until toWidths[2] },
        )
        assertArrayEquals(toWidths, buffer)
        assertEquals(1f, IconTabLayout.openness(buffer[2], closed, toWidths[2]), 0f)
        assertEquals(0f, IconTabLayout.openness(buffer[0], closed, toWidths[2]), 0f)
    }
}
