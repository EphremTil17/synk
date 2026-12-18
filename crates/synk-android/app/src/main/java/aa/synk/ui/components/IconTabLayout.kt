package aa.synk.ui.components

import kotlin.math.roundToInt

/**
 * Option widths of the icon tab bar: an unselected option is [closed] px wide (icon only) and the
 * selected one takes the rest (icon and label). While the selection changes, the widths move from
 * the old set to the new one in step with the pill.
 */
object IconTabLayout {

    /** Widths for [count] options sharing [total] px with [selected] open; [closed] shrinks if the bar is too narrow. */
    fun widths(count: Int, selected: Int, total: Int, closed: Int): IntArray {
        if (count <= 0) return IntArray(0)
        val each = minOf(closed, total / count)
        return IntArray(count) { if (it == selected) total - each * (count - 1) else each }
    }

    /** The spans of [widths] laid side by side from [start]. */
    fun spans(widths: IntArray, start: Float): List<Glide.Span> {
        var x = start
        return widths.map { w -> Glide.Span(x, x + w).also { x += w } }
    }

    /** Widths a fraction [f] of the way from [from] to [to], summing to the same total as [to]. */
    fun between(from: IntArray, to: IntArray, f: Float): IntArray {
        val out = IntArray(to.size)
        betweenInto(from, to, f, out)
        return out
    }

    /** Writes [between] into [out] without allocating, for per-frame updates. */
    fun betweenInto(from: IntArray, to: IntArray, f: Float, out: IntArray) {
        if (from.size != to.size) {
            to.copyInto(out)
            return
        }
        val t = f.coerceIn(0f, 1f)
        var targetSum = 0
        var outSum = 0
        var widest = 0
        for (i in to.indices) {
            val v = (from[i] + (to[i] - from[i]) * t).roundToInt()
            out[i] = v
            outSum += v
            targetSum += to[i]
            if (to[i] > to[widest]) widest = i
        }
        if (to.isNotEmpty()) out[widest] += targetSum - outSum
    }

    /** How far [now] has come from [from] toward [to], clamped to 0..1 (1 when they coincide). */
    fun progress(from: Float, to: Float, now: Float): Float =
        if (from == to) 1f else ((now - from) / (to - from)).coerceIn(0f, 1f)

    /** How open an option of width [width] is: 0 at [closed], 1 at [open]. */
    fun openness(width: Int, closed: Int, open: Int): Float =
        if (open <= closed) (if (width > closed) 1f else 0f) else ((width - closed).toFloat() / (open - closed)).coerceIn(0f, 1f)
}
