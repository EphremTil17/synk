package aa.synk.ui.components

import kotlin.math.abs
import kotlin.math.cos
import kotlin.math.exp
import kotlin.math.sin
import kotlin.math.sqrt

/**
 * A selection indicator that glides between option spans on two independent springs, one per
 * edge: the edge moving ahead gets the stiff spring and the one trailing behind the soft one, so
 * the pill stretches and bounces. Positions are in px, time in seconds. The springs are never
 * clamped; the rendered edges are, against the outermost option, so a long jump stops flush
 * against the rail while a move to an interior option keeps its overshoot.
 */
class Glide {

    /** The horizontal extent of one option, in the container's coordinates. */
    data class Span(val left: Float, val right: Float)

    /** The option the pill is on or heading for. */
    var selected = 0
        private set

    private var spans: List<Span>? = null
    private var lowest = 0f
    private var highest = 0f
    private val leftEdge = Edge()
    private val rightEdge = Edge()

    /** True once the options are measured; there is nothing to draw before. */
    val measured: Boolean get() = spans != null

    /** True while either edge is still travelling. */
    val moving: Boolean get() = !leftEdge.atRest || !rightEdge.atRest

    /** The rendered left edge, kept inside the outermost options. */
    val left: Float get() = leftEdge.position.coerceIn(lowest, highest)

    /** The rendered right edge: never left of [left] and never past the outermost option. */
    val right: Float get() = rightEdge.position.coerceIn(left, highest)

    /**
     * Records the measured option spans. Changed spans (first layout, or a re-measure after a
     * resize or font load) snap the pill onto the selected option instead of animating.
     */
    fun setSpans(measured: List<Span>) {
        if (measured == spans || measured.isEmpty()) return
        spans = measured
        lowest = measured.minOf { it.left }
        highest = measured.maxOf { it.right }
        snap()
    }

    /** Moves the pill to option [index], gliding unless [animate] is false. */
    fun select(index: Int, animate: Boolean) {
        val previous = selected
        selected = index
        val all = spans ?: return
        if (!animate) {
            snap()
        } else if (index != previous) {
            val next = all[index]
            val movingRight = next.left > all[previous].left
            leftEdge.retarget(next.left, if (movingRight) TRAIL_STIFFNESS else LEAD_STIFFNESS)
            rightEdge.retarget(next.right, if (movingRight) LEAD_STIFFNESS else TRAIL_STIFFNESS)
        }
    }

    /**
     * Replaces the spans with [next] and moves the pill to option [index] of them, gliding from
     * where it is drawn now unless [animate] is false: for a bar whose options change width with
     * the selection, where the new spans are known before the options reach them.
     */
    fun reflow(next: List<Span>, index: Int, animate: Boolean) {
        if (next.isEmpty()) return
        val from = left
        spans = next
        lowest = next.minOf { it.left }
        highest = next.maxOf { it.right }
        selected = index
        if (!animate) {
            snap()
            return
        }
        val target = next[index]
        val movingRight = target.left > from
        leftEdge.retarget(target.left, if (movingRight) TRAIL_STIFFNESS else LEAD_STIFFNESS)
        rightEdge.retarget(target.right, if (movingRight) LEAD_STIFFNESS else TRAIL_STIFFNESS)
    }

    /** Advances the springs by [dt] seconds (capped at [MAX_DT]) and tells whether they still move. */
    fun step(dt: Float): Boolean {
        val capped = dt.coerceIn(0f, MAX_DT)
        leftEdge.step(capped)
        rightEdge.step(capped)
        return moving
    }

    private fun snap() {
        val span = spans?.get(selected) ?: return
        leftEdge.snap(span.left)
        rightEdge.snap(span.right)
    }

    /** One edge: a damped harmonic oscillator toward [target], stepped analytically so the path does not depend on the frame rate. */
    private class Edge {
        var position = 0f
        var velocity = 0f
        private var target = 0f
        private var stiffness = LEAD_STIFFNESS

        val atRest: Boolean get() = position == target && velocity == 0f

        fun snap(to: Float) {
            position = to
            target = to
            velocity = 0f
        }

        /** Aims at [to] with a new spring, keeping the current position and velocity. */
        fun retarget(to: Float, stiffness: Float) {
            target = to
            this.stiffness = stiffness
        }

        fun step(dt: Float) {
            if (atRest) return
            val decay = DAMPING / 2f
            val wd = sqrt(stiffness - decay * decay)
            val offset = position - target
            val b = (velocity + decay * offset) / wd
            val fade = exp(-decay * dt)
            val c = cos(wd * dt)
            val s = sin(wd * dt)
            position = target + fade * (offset * c + b * s)
            velocity = fade * ((wd * b - decay * offset) * c - (decay * b + wd * offset) * s)
            if (abs(position - target) < REST_DISTANCE && abs(velocity) < REST_SPEED) snap(target)
        }
    }

    companion object {
        const val LEAD_STIFFNESS = 340f
        const val TRAIL_STIFFNESS = 170f
        const val DAMPING = 22f

        /** A stalled frame advances the springs by at most this, so it never produces a jump. */
        const val MAX_DT = 1f / 30f
        private const val REST_DISTANCE = 0.25f
        private const val REST_SPEED = 2f
    }
}
