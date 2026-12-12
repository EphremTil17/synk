package aa.synk.ui.components

import android.content.Context
import android.view.View
import android.view.ViewGroup
import android.widget.TextView

/**
 * Two one-line texts sharing a line, on a common baseline. With [hug] the second follows the
 * first (a name and its file count) and the first gives way, ellipsized, so the second stays
 * whole. Otherwise the second sits at the end (a status and its speed), and when the two do not
 * fit it moves under the first, end-aligned, so a readout is never cut.
 */
class RowLine(
    context: Context,
    private val lead: TextView,
    private val trail: TextView,
    private val hug: Boolean,
    private val gapPx: Int,
) : ViewGroup(context) {

    private var stacked = false

    init {
        addView(lead)
        addView(trail)
    }

    override fun onMeasure(widthMeasureSpec: Int, heightMeasureSpec: Int) {
        val width = if (MeasureSpec.getMode(widthMeasureSpec) == MeasureSpec.UNSPECIFIED) {
            Int.MAX_VALUE / 2
        } else {
            MeasureSpec.getSize(widthMeasureSpec)
        }
        val wrapHeight = MeasureSpec.makeMeasureSpec(0, MeasureSpec.UNSPECIFIED)
        val trailShown = trail.visibility != View.GONE && trail.text.isNotEmpty()
        trail.measure(MeasureSpec.makeMeasureSpec(width, MeasureSpec.AT_MOST), wrapHeight)
        val trailWidth = if (trailShown) trail.measuredWidth + gapPx else 0

        lead.measure(MeasureSpec.makeMeasureSpec(width, MeasureSpec.AT_MOST), wrapHeight)
        stacked = !hug && trailShown && lead.measuredWidth + trailWidth > width
        if (!stacked && lead.measuredWidth + trailWidth > width) {
            lead.measure(MeasureSpec.makeMeasureSpec((width - trailWidth).coerceAtLeast(0), MeasureSpec.AT_MOST), wrapHeight)
        }

        val height = when {
            stacked -> lead.measuredHeight + trail.measuredHeight
            trailShown -> maxOf(baseline + lead.measuredHeight - lead.baseline, baseline + trail.measuredHeight - trail.baseline)
            else -> lead.measuredHeight
        }
        val usedWidth = if (hug || MeasureSpec.getMode(widthMeasureSpec) == MeasureSpec.UNSPECIFIED) {
            lead.measuredWidth + trailWidth
        } else {
            width
        }
        setMeasuredDimension(resolveSize(usedWidth, widthMeasureSpec), resolveSize(height, heightMeasureSpec))
    }

    override fun getBaseline(): Int = maxOf(lead.baseline, if (trail.text.isEmpty()) 0 else trail.baseline)

    override fun onLayout(changed: Boolean, l: Int, t: Int, r: Int, b: Int) {
        val width = r - l
        if (stacked) {
            lead.layout(0, 0, lead.measuredWidth, lead.measuredHeight)
            trail.layout(width - trail.measuredWidth, lead.measuredHeight, width, lead.measuredHeight + trail.measuredHeight)
            return
        }
        val base = baseline
        val leadTop = base - lead.baseline
        lead.layout(0, leadTop, lead.measuredWidth, leadTop + lead.measuredHeight)
        val trailLeft = if (hug) lead.measuredWidth + gapPx else width - trail.measuredWidth
        val trailTop = base - trail.baseline
        trail.layout(trailLeft, trailTop, trailLeft + trail.measuredWidth, trailTop + trail.measuredHeight)
    }
}
