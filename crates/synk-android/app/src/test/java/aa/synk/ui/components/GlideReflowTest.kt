package aa.synk.ui.components

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test

class GlideReflowTest {

    private val first = IconTabLayout.spans(intArrayOf(148, 64, 64, 64), 4f)
    private val last = IconTabLayout.spans(intArrayOf(64, 64, 64, 148), 4f)

    @Test
    fun reflowGlidesFromWhereThePillIsToTheNewSpan() {
        val glide = Glide()
        glide.setSpans(first)
        glide.reflow(last, 3, animate = true)
        assertEquals(3, glide.selected)
        assertEquals(4f, glide.left, 0f)
        assertTrue(glide.moving)
        var frames = 0
        while (glide.step(1f / 60f) && frames < 600) frames++
        assertFalse(glide.moving)
        assertEquals(last[3].left, glide.left, 0f)
        assertEquals(last[3].right, glide.right, 0f)
    }

    @Test
    fun reflowWithoutAnimationSnaps() {
        val glide = Glide()
        glide.setSpans(first)
        glide.reflow(last, 3, animate = false)
        assertFalse(glide.moving)
        assertEquals(last[3].left, glide.left, 0f)
    }
}
