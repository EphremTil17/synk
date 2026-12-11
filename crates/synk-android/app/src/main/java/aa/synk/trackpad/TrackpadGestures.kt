package aa.synk.trackpad

import aa.synk.nativebridge.SynkNative
import kotlin.math.abs

/** Receives pointer motion and wheel steps in wire units (1/8 dp and Windows wheel units). */
fun interface PointerSink {
    /** Returns whether the packet was sent; the units of one that was not are carried into the next. */
    fun send(dx8: Short, dy8: Short, wheelX: Short, wheelY: Short, eventTimeNanos: Long): Boolean
}

/**
 * Converts a stream of fractional values into whole wire units, carrying the fraction so no
 * motion is lost to rounding. Whole units are truncated toward zero.
 */
class Quantizer(private val scale: Double) {

    private var carry = 0.0

    fun push(delta: Float): Int = pushUnits(delta * scale)

    /** Same as [push] for a value already in wire units. */
    fun pushUnits(units: Double): Int {
        val total = carry + units
        val whole = total.toInt()
        carry = total - whole
        return whole
    }

    /** Takes back whole [units] that could not be sent, to go out with the next push (kept within the `Short` range). */
    fun giveBack(units: Int) {
        carry = (carry + units).coerceIn(Short.MIN_VALUE.toDouble(), Short.MAX_VALUE.toDouble())
    }

    fun reset() {
        carry = 0.0
    }
}

/**
 * Touch-pad gesture logic with no Android dependency. The view feeds it the centroid of the
 * active pointers (pixels) and it produces pointer/wheel steps and button changes.
 *
 * - Pointer motion is sent in 1/8 dp units, scaled by [PointerAccel] when an acceleration preset is
 *   given (latched at [down]); scroll as wheelY = dy_dp * 8.4 and wheelX = -dx_dp * 6.6,
 *   both with carried remainders; scrolling locks to one axis per gesture. Units the sink could
 *   not send are carried into the next packet.
 * - A fast two-finger scroll keeps coasting after the lift ([startFling], [flingStep]) until it
 *   slows down, a new touch starts, or [abort] is called.
 * - A tap is a lift within [TAP_MAX_MS] that never strayed more than [TAP_SLOP_DP] from the
 *   point where the fingers last (re)anchored. One finger clicks left, two fingers click right.
 * - A press within [DOUBLE_TAP_MS] and [DOUBLE_TAP_DP] of a tap holds the left button until
 *   that finger lifts; lifting without moving makes it a double click.
 */
class TrackpadGestures(
    private val density: Float,
    private val sink: PointerSink,
    private val buttons: ButtonState,
) {

    companion object {
        const val TAP_MAX_MS = 220L
        const val TAP_SLOP_DP = 8f
        const val DOUBLE_TAP_MS = 250L
        const val DOUBLE_TAP_DP = 24f
        const val AXIS_LOCK_DP = 3f
        const val POINTER_UNITS_PER_DP = 8.0
        const val WHEEL_Y_PER_DP = 8.4
        const val WHEEL_X_PER_DP = -6.6

        private const val NO_TAP = Long.MIN_VALUE
        private const val AXIS_NONE = 0
        private const val AXIS_VERTICAL = 1
        private const val AXIS_HORIZONTAL = 2
    }

    private val unitsPerPx = POINTER_UNITS_PER_DP / density
    private val pointerX = Quantizer(unitsPerPx)
    private val pointerY = Quantizer(unitsPerPx)
    private val tracker = SpeedTracker(PointerAccel.pxPerMm(density))
    private var accel: AccelPreset? = null
    private val wheelXScale = WHEEL_X_PER_DP / density
    private val wheelYScale = WHEEL_Y_PER_DP / density
    private val wheelX = Quantizer(wheelXScale)
    private val wheelY = Quantizer(wheelYScale)
    private val inertia = ScrollInertia()
    private var scrollsVertically = true

    private val slopSq = (TAP_SLOP_DP * density).let { it * it }
    private val doubleTapSq = (DOUBLE_TAP_DP * density).let { it * it }
    private val axisLockPx = AXIS_LOCK_DP * density

    private var active = false
    private var outside = false
    private var dragging = false
    private var slopped = false
    private var maxPointers = 0
    private var downTimeMs = 0L

    private var anchorX = 0f
    private var anchorY = 0f
    private var originX = 0f
    private var originY = 0f

    private var axis = AXIS_NONE
    private var pendingX = 0f
    private var pendingY = 0f

    private var lastTapUpMs = NO_TAP
    private var lastTapX = 0f
    private var lastTapY = 0f

    fun down(x: Float, y: Float, timeMs: Long, timeNanos: Long, accel: AccelPreset?) {
        inertia.stop()
        this.accel = accel
        active = true
        outside = false
        slopped = false
        maxPointers = 1
        downTimeMs = timeMs
        anchor(x, y, timeNanos)

        val chained = lastTapUpMs != NO_TAP &&
            timeMs - lastTapUpMs <= DOUBLE_TAP_MS &&
            distanceSq(x, y, lastTapX, lastTapY) <= doubleTapSq
        lastTapUpMs = NO_TAP
        dragging = chained
        if (chained) buttons.press(SynkNative.BUTTON_LEFT)
    }

    /** A pointer joined or left: re-anchor to the centroid of the pointers that remain. */
    fun pointerCountChanged(x: Float, y: Float, count: Int, inside: Boolean, timeNanos: Long) {
        if (!active) return
        outside = !inside
        anchor(x, y, timeNanos)
        if (count > maxPointers) maxPointers = count
    }

    fun move(x: Float, y: Float, count: Int, inside: Boolean, eventTimeNanos: Long) {
        if (!active) return
        if (!inside) {
            outside = true
            resetRemainders()
            return
        }
        if (outside) {
            outside = false
            anchorX = x
            anchorY = y
            if (accel != null) tracker.seed(eventTimeNanos, x, y)
            resetRemainders()
            return
        }

        val dx = x - anchorX
        val dy = y - anchorY
        anchorX = x
        anchorY = y

        if (!slopped && distanceSq(x, y, originX, originY) > slopSq) slopped = true

        if (count >= 2 && !dragging) {
            scroll(dx, dy, eventTimeNanos)
        } else {
            val ix: Int
            val iy: Int
            val preset = accel
            if (preset != null) {
                val f = PointerAccel.factor(tracker.speed(eventTimeNanos, x, y), preset)
                ix = pointerX.pushUnits(dx * unitsPerPx * f)
                iy = pointerY.pushUnits(dy * unitsPerPx * f)
            } else {
                ix = pointerX.push(dx)
                iy = pointerY.push(dy)
            }
            if ((ix != 0 || iy != 0) && !sink.send(clamp(ix), clamp(iy), 0, 0, eventTimeNanos)) {
                pointerX.giveBack(ix)
                pointerY.giveBack(iy)
            }
        }
    }

    /** Final lift or cancel. Returns true when it produced a click. */
    fun up(timeMs: Long, cancelled: Boolean, inside: Boolean): Boolean {
        if (!active) return false
        active = false

        var clicked = false
        if (dragging) {
            dragging = false
            buttons.release(SynkNative.BUTTON_LEFT)
            clicked = !cancelled && !slopped
        } else if (!cancelled && inside && !outside && !slopped && timeMs - downTimeMs <= TAP_MAX_MS) {
            clicked = true
            if (maxPointers >= 2) {
                click(SynkNative.BUTTON_RIGHT)
            } else {
                click(SynkNative.BUTTON_LEFT)
                lastTapUpMs = timeMs
                lastTapX = anchorX
                lastTapY = anchorY
            }
        }
        outside = false
        return clicked
    }

    /**
     * Call after a final lift that was not cancelled. Starts coasting when the scroll was fast
     * enough; the view then calls [flingStep] once per frame while it returns true.
     */
    fun startFling(timeNanos: Long): Boolean = inertia.start(timeNanos)

    /** Stops coasting at once (a new touch, even one the pad ignores). */
    fun stopFling() = inertia.stop()

    /**
     * Sends the coasting scroll for the frame at [frameTimeNanos]. Returns whether to keep coasting.
     * The engine records each packet's age against its event time in the touch-to-wire latency
     * histogram, so coasting packets add samples of about one frame that no touch produced. The
     * wire format has no way to mark them, and the lift time would make them look far older.
     */
    fun flingStep(frameTimeNanos: Long): Boolean {
        val units = inertia.step(frameTimeNanos)
        val whole = if (scrollsVertically) wheelY.pushUnits(units) else wheelX.pushUnits(units)
        if (whole != 0) {
            val sent = if (scrollsVertically) {
                sink.send(0, 0, 0, clamp(whole), frameTimeNanos)
            } else {
                sink.send(0, 0, clamp(whole), 0, frameTimeNanos)
            }
            // Coasting ends with the link: a refused packet is not retried.
            if (!sent) inertia.stop()
        }
        if (!inertia.active) resetRemainders()
        return inertia.active
    }

    /** Drops any held button and stops coasting, for when the view goes away mid-gesture. */
    fun abort() {
        inertia.stop()
        active = false
        if (dragging) {
            dragging = false
            buttons.release(SynkNative.BUTTON_LEFT)
        }
    }

    private fun click(bit: Int) {
        buttons.press(bit)
        buttons.release(bit)
    }

    private fun scroll(dx: Float, dy: Float, eventTimeNanos: Long) {
        var sx = dx
        var sy = dy
        if (axis == AXIS_NONE) {
            pendingX += dx
            pendingY += dy
            if (abs(pendingX) + abs(pendingY) < axisLockPx) return
            axis = if (abs(pendingY) >= abs(pendingX)) AXIS_VERTICAL else AXIS_HORIZONTAL
            sx = pendingX
            sy = pendingY
        }
        scrollsVertically = axis == AXIS_VERTICAL
        inertia.track(if (scrollsVertically) sy * wheelYScale else sx * wheelXScale, eventTimeNanos)
        val wy = if (axis == AXIS_VERTICAL) wheelY.push(sy) else 0
        val wx = if (axis == AXIS_HORIZONTAL) wheelX.push(sx) else 0
        if ((wx != 0 || wy != 0) && !sink.send(0, 0, clamp(wx), clamp(wy), eventTimeNanos)) {
            wheelX.giveBack(wx)
            wheelY.giveBack(wy)
        }
    }

    private fun anchor(x: Float, y: Float, timeNanos: Long) {
        if (accel != null) tracker.seed(timeNanos, x, y)
        anchorX = x
        anchorY = y
        originX = x
        originY = y
        axis = AXIS_NONE
        pendingX = 0f
        pendingY = 0f
        resetRemainders()
    }

    private fun resetRemainders() {
        pointerX.reset()
        pointerY.reset()
        wheelX.reset()
        wheelY.reset()
    }

    private fun clamp(v: Int): Short = v.coerceIn(Short.MIN_VALUE.toInt(), Short.MAX_VALUE.toInt()).toShort()

    private fun distanceSq(x1: Float, y1: Float, x2: Float, y2: Float): Float {
        val dx = x1 - x2
        val dy = y1 - y2
        return dx * dx + dy * dy
    }
}
