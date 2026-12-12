package aa.synk.files

import kotlin.math.exp
import kotlin.math.roundToLong

/**
 * Transfer speed with about a one-second horizon, the same estimate as synk-core's `RateMeter`:
 * used for folder rows, whose bytes come from many files in turn. Samples closer than 100 ms are
 * folded into the next one; a total that goes backwards starts a new measurement.
 */
class RateMeter {
    private var bytesPerSec = 0.0
    private var lastAt = -1L
    private var lastBytes = 0L
    private var primed = false

    /** [done] bytes (a running total) were reached at [nowMs]. */
    fun update(done: Long, nowMs: Long) {
        if (lastAt < 0 || done < lastBytes) {
            reset()
            lastAt = nowMs
            lastBytes = done
            return
        }
        val dt = nowMs - lastAt
        if (dt < MIN_STEP_MS) return
        val instant = (done - lastBytes) * 1000.0 / dt
        bytesPerSec = if (primed) {
            val alpha = 1.0 - exp(-dt / HORIZON_MS)
            bytesPerSec + alpha * (instant - bytesPerSec)
        } else {
            instant
        }
        primed = true
        lastAt = nowMs
        lastBytes = done
    }

    fun bytesPerSec(): Long = bytesPerSec.roundToLong()

    fun reset() {
        bytesPerSec = 0.0
        lastAt = -1L
        lastBytes = 0L
        primed = false
    }

    private companion object {
        const val HORIZON_MS = 1000.0
        const val MIN_STEP_MS = 100L
    }
}
