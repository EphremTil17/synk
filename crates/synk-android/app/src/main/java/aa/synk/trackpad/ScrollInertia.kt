package aa.synk.trackpad

import kotlin.math.abs
import kotlin.math.exp

/**
 * The maths of scrolling that coasts on after the fingers lift. No Android dependency and no
 * clock of its own: every call passes a monotonic time in nanoseconds.
 *
 * While the fingers scroll, [track] follows the speed (wheel units per second, signed) as a
 * moving average. [start] keeps coasting if the fingers left fast enough and had not paused
 * before their last contact.
 * [step] then returns the wheel units to send for the time since the last step; the speed decays
 * exponentially (time constant [DECAY_S]) and coasting ends below [STOP_SPEED], after
 * [MAX_DURATION_NS], or at [stop] (a new touch, a disconnect, the view going away).
 */
class ScrollInertia {

    companion object {
        const val START_SPEED = 2_000.0
        const val STOP_SPEED = 400.0
        const val DECAY_S = 0.325
        const val MAX_DURATION_NS = 1_500_000_000L

        // A pause this long between the last scroll sample and the lift means the user stopped.
        const val STALE_NS = 80_000_000L
        private const val SMOOTHING = 0.3
        private const val NO_TIME = Long.MIN_VALUE
        private const val NS = 1e9
    }

    var active: Boolean = false
        private set

    private var speed = 0.0
    private var lastTrackNs = NO_TIME
    private var startNs = 0L
    private var lastStepNs = 0L

    /** Forgets the tracked speed and stops coasting. */
    fun stop() {
        active = false
        speed = 0.0
        lastTrackNs = NO_TIME
    }

    /** A scroll step of [units] wheel units (fractional, signed) happened at [timeNs]. */
    fun track(units: Double, timeNs: Long) {
        val previous = lastTrackNs
        lastTrackNs = timeNs
        if (previous == NO_TIME) return
        val dt = (timeNs - previous) / NS
        if (dt <= 0.0) return
        speed = if (dt > STALE_NS / NS) units / dt else speed * (1 - SMOOTHING) + units / dt * SMOOTHING
    }

    /** The fingers lifted at [timeNs], the scrolling ones last touching at [lastContactNs]. Returns whether coasting started. */
    fun start(timeNs: Long, lastContactNs: Long): Boolean {
        val fresh = lastTrackNs != NO_TIME && lastContactNs - lastTrackNs <= STALE_NS
        active = fresh && abs(speed) >= START_SPEED
        startNs = timeNs
        lastStepNs = timeNs
        lastTrackNs = NO_TIME
        return active
    }

    /**
     * The wheel units (fractional, signed) to send for the frame at [timeNs]. Check [active]
     * afterwards: it is false once coasting has ended, and the last step may still carry units.
     */
    fun step(timeNs: Long): Double {
        if (!active) return 0.0
        val dt = (timeNs - lastStepNs).coerceAtLeast(0L) / NS
        lastStepNs = timeNs
        val decay = exp(-dt / DECAY_S)
        val units = speed * DECAY_S * (1 - decay)
        speed *= decay
        if (abs(speed) < STOP_SPEED || timeNs - startNs >= MAX_DURATION_NS) stop()
        return units
    }
}
