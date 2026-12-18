package aa.synk.trackpad

import aa.synk.nativebridge.SynkNative
import kotlin.math.abs
import kotlin.math.ln
import kotlin.math.max
import kotlin.math.sqrt

/** Receives pointer motion and wheel steps in wire units (1/8 dp and Windows wheel units). */
fun interface PointerSink {
    /**
     * Returns whether the packet was sent; the units of one that was not are carried into the next.
     * [modifiers] bit 0 ([TrackpadGestures.MODIFIER_CTRL]) holds Ctrl with this packet's wheel.
     */
    fun send(dx8: Short, dy8: Short, wheelX: Short, wheelY: Short, eventTimeNanos: Long, modifiers: Int): Boolean
}

/** Told when a tap-then-press drag starts moving the held button ([grabbed] true) and when it lets go of it. */
fun interface DragListener {
    fun dragChanged(grabbed: Boolean)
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
 * active pointers and their span (pixels) and it produces pointer/wheel steps and button changes.
 *
 * - Pointer motion is sent in 1/8 dp units, scaled by [PointerAccel] when an acceleration preset is
 *   given (latched at [down]); scroll as wheelY = dy_dp * 8.4 and wheelX = -dx_dp * 6.6, times the
 *   [ScrollSpeed] factor latched at [down], both with carried remainders; scrolling locks to one
 *   axis per anchor. Units the sink could not send are carried into the next packet.
 * - One finger's motion is held back until it travels more than [MOTION_START_DP] from where it
 *   anchored, or [MOTION_HOLD_MS] pass with some travel, and is then sent whole; held motion is
 *   dropped when a second finger joins or the touch ends as a tap. A second finger within
 *   [TWO_FINGER_REWIND_MS] of the touch, before [REWIND_MAX_DP] of travel, sends back the pointer
 *   units the first one sent. After two or more fingers, the remaining finger's samples are dropped
 *   for [SCROLL_LIFT_MS] from the count drop; it then points again from where it is.
 * - Two or more fingers either scroll or pinch, decided once per gesture when they first travel
 *   [DECIDE_DP]: a pinch when pinch to zoom is on (latched at [down]) and their span changed more
 *   than their centroid moved, else a scroll. A pinch sends
 *   wheelY with [MODIFIER_CTRL] ([PINCH_UNITS_PER_DOUBLING] per doubling of the span, spreading is
 *   positive) and one packet with the bit clear when it ends; it never coasts.
 * - A fast two-finger scroll keeps coasting after the lift ([startFling], [flingStep]) until it
 *   slows down, a new touch starts, or [abort] is called. Its freshness is judged at the first
 *   finger's lift when the last one lifts within [SCROLL_LIFT_MS] of it.
 * - A tap is a lift within [TAP_MAX_MS] that never strayed more than [TAP_SLOP_DP] from the
 *   point where the fingers last (re)anchored. Two fingers click right at once. One finger presses
 *   left at the lift and holds it for [TAP_RELEASE_MS] ([tapPending]) until [tapReleaseDue], a
 *   later touch, or [abort] lets go.
 * - A touch within [TAP_RELEASE_MS] and [DOUBLE_TAP_DP] of a tap keeps that press: lifting as a tap
 *   makes a double click, lifting later without moving lets go, and moving drags. A drag that moved
 *   keeps the button held for [DRAG_HOLD_MS] after the lift ([dragHeldAfterLift]): a finger down in
 *   that time continues the drag anywhere on the pad, while a tap or [holdExpired] lets go. A second
 *   finger lets go of any drag.
 */
class TrackpadGestures(
    private val density: Float,
    private val sink: PointerSink,
    private val buttons: ButtonState,
    private val dragListener: DragListener = DragListener { },
) {

    companion object {
        const val TAP_MAX_MS = 220L
        const val TAP_SLOP_DP = 8f
        const val TAP_RELEASE_MS = 200L
        const val DOUBLE_TAP_DP = 32f
        const val DRAG_HOLD_MS = 150L
        const val AXIS_LOCK_DP = 3f
        const val DECIDE_DP = 4f
        const val MOTION_START_DP = 3f
        const val MOTION_HOLD_MS = 60L
        const val TWO_FINGER_REWIND_MS = 150L
        const val REWIND_MAX_DP = 16f
        const val SCROLL_LIFT_MS = 150L
        const val POINTER_UNITS_PER_DP = 8.0
        const val WHEEL_Y_PER_DP = 8.4
        const val WHEEL_X_PER_DP = -6.6
        const val PINCH_UNITS_PER_DOUBLING = 720.0
        const val MODIFIER_CTRL = SynkNative.MODIFIER_CTRL

        /** The wheel multiplier for [speed]; coasting is scaled by it too. */
        fun scrollFactor(speed: ScrollSpeed): Double = when (speed) {
            ScrollSpeed.SLOW -> 0.6
            ScrollSpeed.NORMAL -> 0.85
            ScrollSpeed.FAST -> 1.3
        }

        private const val NO_TIME = Long.MIN_VALUE
        private const val NS_PER_MS = 1_000_000L
        private const val AXIS_NONE = 0
        private const val AXIS_VERTICAL = 1
        private const val AXIS_HORIZONTAL = 2
        private const val MODE_UNDECIDED = 0
        private const val MODE_SCROLL = 1
        private const val MODE_PINCH = 2
        private val LN_2 = ln(2.0)
    }

    private val unitsPerPx = POINTER_UNITS_PER_DP / density
    private val pointerX = Quantizer(unitsPerPx)
    private val pointerY = Quantizer(unitsPerPx)
    private val tracker = SpeedTracker(PointerAccel.pxPerMm(density))
    private var accel: AccelPreset? = null
    private val wheelXScale = WHEEL_X_PER_DP / density
    private val wheelYScale = WHEEL_Y_PER_DP / density
    private val wheelX = Quantizer(1.0)
    private val wheelY = Quantizer(1.0)
    private val pinchUnits = Quantizer(1.0)
    private val inertia = ScrollInertia()
    private var scrollsVertically = true
    private var scrollFactor = 1.0
    private var pinchEnabled = false

    private val slopSq = (TAP_SLOP_DP * density).let { it * it }
    private val doubleTapSq = (DOUBLE_TAP_DP * density).let { it * it }
    private val axisLockPx = AXIS_LOCK_DP * density
    private val decidePx = DECIDE_DP * density
    private val motionStartSq = (MOTION_START_DP * density).let { it * it }
    private val rewindMaxSq = (REWIND_MAX_DP * density).let { it * it }

    private var active = false
    private var outside = false
    private var slopped = false
    private var maxPointers = 0
    private var downTimeMs = 0L
    private var downNanos = 0L

    // The left button: held by this gesture's finger, or still held after a lift that ended a drag.
    private var dragging = false
    private var continued = false
    private var dragMoved = false
    private var holding = false
    private var liftMs = 0L

    private var mode = MODE_UNDECIDED
    private var spanOrigin = 0f
    private var lastSpan = 0f
    private var ctrlSent = false

    private var anchorX = 0f
    private var anchorY = 0f
    private var originX = 0f
    private var originY = 0f

    private var axis = AXIS_NONE
    private var pendingX = 0f
    private var pendingY = 0f

    // One finger's motion (px) not sent yet since the anchor at anchorNanos, and the pointer units sent since then.
    private var live = false
    private var heldX = 0.0
    private var heldY = 0.0
    private var heldFactor = 1.0
    private var anchorNanos = 0L
    private var sentX = 0
    private var sentY = 0

    // When the count dropped to one finger, until that finger points again.
    private var countDropNanos = NO_TIME

    private var tapLiftMs = 0L
    private var lastTapX = 0f
    private var lastTapY = 0f

    /** Whether the left button is held after a drag's lift, waiting for a touch or [holdExpired]. */
    val dragHeldAfterLift: Boolean get() = holding

    /** Whether a tap's press is held after its lift, waiting for a touch or [tapReleaseDue]. */
    var tapPending = false
        private set

    fun down(
        x: Float,
        y: Float,
        timeMs: Long,
        timeNanos: Long,
        accel: AccelPreset?,
        scrollSpeed: ScrollSpeed,
        pinchToZoom: Boolean = false,
    ) {
        inertia.stop()
        this.accel = accel
        scrollFactor = scrollFactor(scrollSpeed)
        pinchEnabled = pinchToZoom
        active = true
        outside = false
        slopped = false
        maxPointers = 1
        downTimeMs = timeMs
        downNanos = timeNanos
        countDropNanos = NO_TIME
        mode = MODE_UNDECIDED
        ctrlSent = false
        anchor(x, y, 0f, timeNanos)

        val resumes = holding && timeMs - liftMs <= DRAG_HOLD_MS
        if (holding && !resumes) releaseDrag()
        holding = false
        // A touch near a pending tap takes over its press; any other touch lets go of it, also when the view's timer is late.
        val chained = tapPending &&
            timeMs - tapLiftMs < TAP_RELEASE_MS &&
            distanceSq(x, y, lastTapX, lastTapY) <= doubleTapSq
        if (tapPending && !chained) releaseTap()
        tapPending = false
        continued = resumes
        dragging = resumes || chained
        if (chained) dragMoved = false
    }

    /** A pointer joined or left: re-anchor to the centroid of the pointers that remain, [span] apart. */
    fun pointerCountChanged(x: Float, y: Float, count: Int, span: Float, inside: Boolean, timeNanos: Long) {
        if (!active) return
        outside = !inside
        // A second finger lets go of a drag; the fingers then scroll. A touch that never grabbed (even one
        // chained to a tap) was a thumb landing, so its roll goes back first, with any held press still down.
        if (count >= 2) {
            if (!dragMoved) rewind(timeNanos)
            if (dragging) releaseDrag()
        }
        if (count < 2) endPinch(timeNanos)
        countDropNanos = if (count < 2) timeNanos else NO_TIME
        anchor(x, y, span, timeNanos)
        if (count > maxPointers) maxPointers = count
    }

    fun move(x: Float, y: Float, count: Int, span: Float, inside: Boolean, eventTimeNanos: Long) {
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
            lastSpan = span
            if (accel != null) tracker.seed(eventTimeNanos, x, y)
            resetRemainders()
            return
        }
        if (count < 2 && countDropNanos != NO_TIME) {
            if (eventTimeNanos - countDropNanos < SCROLL_LIFT_MS * NS_PER_MS) return
            countDropNanos = NO_TIME
            anchor(x, y, span, eventTimeNanos)
            return
        }

        val dx = x - anchorX
        val dy = y - anchorY
        anchorX = x
        anchorY = y

        if (!slopped && distanceSq(x, y, originX, originY) > slopSq) {
            slopped = true
            if (dragging && !dragMoved) {
                dragMoved = true
                dragListener.dragChanged(true)
            }
        }

        if (count >= 2 && !dragging) {
            twoFingers(x, y, dx, dy, span, eventTimeNanos)
        } else {
            heldX += dx
            heldY += dy
            val preset = accel
            heldFactor = if (preset != null) PointerAccel.factor(tracker.speed(eventTimeNanos, x, y), preset) else 1.0
            if (!live) {
                val travel = distanceSq(x, y, originX, originY)
                if (travel <= motionStartSq && (travel == 0f || eventTimeNanos - anchorNanos < MOTION_HOLD_MS * NS_PER_MS)) return
                live = true
            }
            sendHeld(eventTimeNanos)
        }
    }

    /**
     * Final lift or cancel. Returns true when it produced a click. A drag that moved stays held
     * afterwards ([dragHeldAfterLift]) unless the gesture was cancelled. [timeNanos] is the
     * event's monotonic nanosecond timestamp, used for any trailing pinch-clear packet.
     */
    fun up(timeMs: Long, cancelled: Boolean, inside: Boolean, timeNanos: Long = timeMs * 1_000_000L): Boolean {
        if (!active) return false
        active = false
        endPinch(timeNanos)
        val tap = !slopped && timeMs - downTimeMs <= TAP_MAX_MS
        if (!tap && !live) sendHeld(timeNanos)

        var clicked = false
        if (dragging) {
            when {
                cancelled -> releaseDrag()
                continued && tap -> releaseDrag()
                // The second tap of a double tap: up, then a whole click, after the first tap's press.
                tap -> {
                    releaseDrag()
                    click(SynkNative.BUTTON_LEFT)
                    clicked = true
                }
                !continued && !slopped -> releaseDrag()
                else -> {
                    dragging = false
                    holding = true
                    liftMs = timeMs
                }
            }
        } else if (!cancelled && inside && !outside && tap && mode != MODE_PINCH) {
            clicked = true
            if (maxPointers >= 2) {
                click(SynkNative.BUTTON_RIGHT)
            } else {
                buttons.press(SynkNative.BUTTON_LEFT)
                tapPending = true
                tapLiftMs = timeMs
                lastTapX = anchorX
                lastTapY = anchorY
            }
        }
        outside = false
        return clicked
    }

    /** The hold after a drag's lift ran out with no new touch: lets go of the button. */
    fun holdExpired() {
        if (holding) releaseDrag()
    }

    /** Lets go of a pending tap's press once [TAP_RELEASE_MS] have passed since its lift at [timeMs]. */
    fun tapReleaseDue(timeMs: Long) {
        if (tapPending && timeMs - tapLiftMs >= TAP_RELEASE_MS) releaseTap()
    }

    /**
     * Call after a final lift that was not cancelled. Starts coasting when the scroll was fast
     * enough (a pinch never coasts); the view then calls [flingStep] once per frame while it returns true.
     */
    fun startFling(timeNanos: Long): Boolean {
        val lastContact = if (countDropNanos != NO_TIME && timeNanos - countDropNanos <= SCROLL_LIFT_MS * NS_PER_MS) countDropNanos else timeNanos
        return mode != MODE_PINCH && inertia.start(timeNanos, lastContact)
    }

    /** Stops coasting at once (a new touch, even one the pad ignores). */
    fun stopFling() = inertia.stop()

    /**
     * Sends the coasting scroll for the frame at [frameTimeNanos]. Returns whether to keep coasting.
     * The engine records each packet's age against its event time in the touch-to-wire latency
     * histogram, so coasting packets add samples of about one frame that no touch produced. The
     * wire format has no way to mark them, and the lift time would make them look far older.
     */
    fun flingStep(frameTimeNanos: Long): Boolean {
        val units = inertia.step(frameTimeNanos) * scrollFactor
        val whole = if (scrollsVertically) wheelY.pushUnits(units) else wheelX.pushUnits(units)
        if (whole != 0) {
            val sent = if (scrollsVertically) {
                sink.send(0, 0, 0, clamp(whole), frameTimeNanos, 0)
            } else {
                sink.send(0, 0, clamp(whole), 0, frameTimeNanos, 0)
            }
            // Coasting ends with the link: a refused packet is not retried.
            if (!sent) inertia.stop()
        }
        if (!inertia.active) resetRemainders()
        return inertia.active
    }

    /**
     * Drops any held button and stops coasting and pinching without sending anything more, for
     * when the view goes away, the app pauses or the link drops mid-gesture.
     */
    fun abort() {
        inertia.stop()
        active = false
        mode = MODE_UNDECIDED
        ctrlSent = false
        if (dragging || holding) {
            dragMoved = false
            releaseDrag()
        }
        if (tapPending) releaseTap()
    }

    private fun releaseTap() {
        tapPending = false
        buttons.release(SynkNative.BUTTON_LEFT)
    }

    // Sends the held one-finger motion at the latest sample's acceleration; units the sink refuses are carried.
    private fun sendHeld(eventTimeNanos: Long) {
        val ix = pointerX.pushUnits(heldX * unitsPerPx * heldFactor)
        val iy = pointerY.pushUnits(heldY * unitsPerPx * heldFactor)
        heldX = 0.0
        heldY = 0.0
        if (ix == 0 && iy == 0) return
        if (sink.send(clamp(ix), clamp(iy), 0, 0, eventTimeNanos, 0)) {
            sentX += ix
            sentY += iy
        } else {
            pointerX.giveBack(ix)
            pointerY.giveBack(iy)
        }
    }

    // A second finger soon after a short first touch: that touch was a thumb landing, so its pointer units go back.
    private fun rewind(timeNanos: Long) {
        if (sentX == 0 && sentY == 0) return
        if (timeNanos - downNanos > TWO_FINGER_REWIND_MS * NS_PER_MS) return
        if (distanceSq(anchorX, anchorY, originX, originY) > rewindMaxSq) return
        // A refused rewind is not carried: the fingers now scroll, so no pointer packet follows.
        sink.send(clamp(-sentX), clamp(-sentY), 0, 0, timeNanos, 0)
    }

    private fun releaseDrag() {
        dragging = false
        holding = false
        continued = false
        buttons.release(SynkNative.BUTTON_LEFT)
        if (dragMoved) {
            dragMoved = false
            dragListener.dragChanged(false)
        }
    }

    private fun click(bit: Int) {
        buttons.press(bit)
        buttons.release(bit)
    }

    private fun twoFingers(x: Float, y: Float, dx: Float, dy: Float, span: Float, eventTimeNanos: Long) {
        when (mode) {
            MODE_SCROLL -> scroll(dx, dy, eventTimeNanos)
            MODE_PINCH -> pinch(span, eventTimeNanos)
            else -> {
                val travel = sqrt(distanceSq(x, y, originX, originY))
                val spread = abs(span - spanOrigin)
                if (max(travel, spread) < decidePx) return
                if (pinchEnabled && spread > travel) {
                    mode = MODE_PINCH
                    pinch(span, eventTimeNanos)
                } else {
                    mode = MODE_SCROLL
                    scroll(x - originX, y - originY, eventTimeNanos)
                }
            }
        }
    }

    private fun pinch(span: Float, eventTimeNanos: Long) {
        val from = lastSpan
        lastSpan = span
        if (from <= 0f || span <= 0f) return
        val whole = pinchUnits.pushUnits(PINCH_UNITS_PER_DOUBLING * ln(span.toDouble() / from) / LN_2)
        if (whole == 0) return
        if (sink.send(0, 0, 0, clamp(whole), eventTimeNanos, MODIFIER_CTRL)) {
            ctrlSent = true
        } else {
            pinchUnits.giveBack(whole)
        }
    }

    // Once Ctrl went out with a pinch's wheel, one packet with the bit clear tells the PC to let go of it.
    private fun endPinch(timeNanos: Long) {
        if (!ctrlSent) return
        ctrlSent = false
        pinchUnits.reset()
        sink.send(0, 0, 0, 0, timeNanos, 0)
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
        // Coasting follows the finger's speed; its output is scaled like the scroll's in flingStep.
        inertia.track(if (scrollsVertically) sy * wheelYScale else sx * wheelXScale, eventTimeNanos)
        val wy = if (axis == AXIS_VERTICAL) wheelY.pushUnits(sy * wheelYScale * scrollFactor) else 0
        val wx = if (axis == AXIS_HORIZONTAL) wheelX.pushUnits(sx * wheelXScale * scrollFactor) else 0
        if ((wx != 0 || wy != 0) && !sink.send(0, 0, clamp(wx), clamp(wy), eventTimeNanos, 0)) {
            wheelX.giveBack(wx)
            wheelY.giveBack(wy)
        }
    }

    private fun anchor(x: Float, y: Float, span: Float, timeNanos: Long) {
        if (accel != null) tracker.seed(timeNanos, x, y)
        anchorX = x
        anchorY = y
        originX = x
        originY = y
        spanOrigin = span
        lastSpan = span
        axis = AXIS_NONE
        pendingX = 0f
        pendingY = 0f
        resetRemainders()
        anchorNanos = timeNanos
        live = false
        heldX = 0.0
        heldY = 0.0
        sentX = 0
        sentY = 0
    }

    private fun resetRemainders() {
        pointerX.reset()
        pointerY.reset()
        wheelX.reset()
        wheelY.reset()
        pinchUnits.reset()
    }

    private fun clamp(v: Int): Short = v.coerceIn(Short.MIN_VALUE.toInt(), Short.MAX_VALUE.toInt()).toShort()

    private fun distanceSq(x1: Float, y1: Float, x2: Float, y2: Float): Float {
        val dx = x1 - x2
        val dy = y1 - y2
        return dx * dx + dy * dy
    }
}
