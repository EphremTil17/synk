package aa.synk.trackpad

import kotlin.math.hypot
import kotlin.math.max
import kotlin.math.min

/** The line of a preset: host screen px per finger mm is [base] + [slope] * speed in mm/s, up to [PointerAccel.CAP]. */
enum class AccelPreset(val label: String, val base: Double, val slope: Double) {
    GENTLE("Gentle", 11.0, 0.10),
    BALANCED("Balanced", 10.0, 0.16),
    STRONG("Strong", 9.0, 0.24),
}

/**
 * Pointer gain as a function of finger speed: a straight line from the preset's base at rest,
 * rising with its slope, and held at [CAP] from there on. The presets and these constants are the
 * tuning knobs.
 */
object PointerAccel {
    /** The most host screen px per finger mm at pointer sensitivity 1, for every preset. */
    const val CAP = 70.0

    /** Host pixels per dp of phone motion (CONTRACT section 3). */
    const val HOST_PX_PER_DP = 2.5

    private const val MM_PER_INCH = 25.4
    private const val DP_PER_INCH = 160.0

    /** Host px per finger mm of the linear mapping, which is what a factor of 1 gives. */
    const val BASE = HOST_PX_PER_DP * DP_PER_INCH / MM_PER_INCH

    /** Screen pixels per mm at [density] (the Android dp definition: 160 dp per inch). */
    fun pxPerMm(density: Float): Double = density * DP_PER_INCH / MM_PER_INCH

    /** Host px per finger mm at [speedMmPerS] for [preset]. */
    fun gain(speedMmPerS: Double, preset: AccelPreset): Double =
        min(preset.base + preset.slope * speedMmPerS, CAP)

    /** The factor on the linear mapping at [speedMmPerS] for [preset]. */
    fun factor(speedMmPerS: Double, preset: AccelPreset): Double = gain(speedMmPerS, preset) / BASE
}

/**
 * Finger speed in mm/s as the displacement over the last [WINDOW_NS] of the real touch
 * timestamps (or over the last step, when that is longer), with the span never below [MIN_SPAN_NS].
 */
class SpeedTracker(private val pxPerMm: Double) {

    companion object {
        const val WINDOW_NS = 32_000_000L
        const val MIN_SPAN_NS = 4_000_000L
        private const val CAPACITY = 32
    }

    private val times = LongArray(CAPACITY)
    private val xs = FloatArray(CAPACITY)
    private val ys = FloatArray(CAPACITY)
    private var oldest = 0
    private var size = 0

    /** Forgets everything, then records this sample as the only one. */
    fun seed(timeNanos: Long, x: Float, y: Float) {
        size = 0
        push(timeNanos, x, y)
    }

    /** Records a sample and returns the speed it ends at, or 0 when no earlier sample is held. */
    fun speed(timeNanos: Long, x: Float, y: Float): Double {
        push(timeNanos, x, y)
        while (size > 2 && timeNanos - times[oldest] > WINDOW_NS) drop()
        if (size == 1) return 0.0
        val span = max(timeNanos - times[oldest], MIN_SPAN_NS)
        return hypot((x - xs[oldest]).toDouble(), (y - ys[oldest]).toDouble()) / pxPerMm / (span / 1e9)
    }

    private fun push(timeNanos: Long, x: Float, y: Float) {
        if (size == CAPACITY) drop()
        val slot = (oldest + size) % CAPACITY
        times[slot] = timeNanos
        xs[slot] = x
        ys[slot] = y
        size++
    }

    private fun drop() {
        oldest = (oldest + 1) % CAPACITY
        size--
    }
}
