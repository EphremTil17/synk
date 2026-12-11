package aa.synk.ui.components

import android.animation.ValueAnimator
import android.content.Context
import android.graphics.Canvas
import android.graphics.Color
import android.graphics.Paint
import android.graphics.RectF
import android.os.Build
import android.view.HapticFeedbackConstants
import android.view.View
import android.view.accessibility.AccessibilityNodeInfo
import android.widget.Switch

/**
 * Custom monochrome pill toggle matching WhisperDoc & Synk Windows 1:1:
 * - ON: pure white track with crisp `#0A0A0A` thumb
 * - OFF: `#272727` track with `#8A8A8A` thumb
 * - The thumb is a stadium that stretches as it glides between the two ends on springs, never
 *   leaving the track, with a micro haptic tick
 */
class SynkToggle(
    context: Context,
    initialChecked: Boolean,
    private val onToggle: (Boolean) -> Unit,
) : View(context) {

    var isChecked: Boolean = initialChecked
        private set

    private val glide = Glide().apply { select(if (initialChecked) ON else OFF, animate = false) }
    private val runner = GlideRunner(this, glide)

    private val trackPaint = Paint(Paint.ANTI_ALIAS_FLAG)
    private val thumbPaint = Paint(Paint.ANTI_ALIAS_FLAG)
    private val rect = RectF()

    private val widthPx = SynkTheme.dp(context, 46)
    private val heightPx = SynkTheme.dp(context, 26)
    private val padPx = SynkTheme.dp(context, 3).toFloat()

    init {
        isClickable = true
        isFocusable = true
        stateDescription = stateText()
        setOnClickListener {
            val checked = !isChecked
            performHapticFeedback(haptic(checked))
            isChecked = checked
            stateDescription = stateText()
            glide.select(if (checked) ON else OFF, animate = ValueAnimator.areAnimatorsEnabled())
            runner.start()
            onToggle(checked)
        }
    }

    private fun stateText() = if (isChecked) "On" else "Off"

    private fun haptic(checked: Boolean): Int = when {
        Build.VERSION.SDK_INT < Build.VERSION_CODES.UPSIDE_DOWN_CAKE -> HapticFeedbackConstants.CLOCK_TICK
        checked -> HapticFeedbackConstants.TOGGLE_ON
        else -> HapticFeedbackConstants.TOGGLE_OFF
    }

    override fun onInitializeAccessibilityNodeInfo(info: AccessibilityNodeInfo) {
        super.onInitializeAccessibilityNodeInfo(info)
        info.className = Switch::class.java.name
        info.isCheckable = true
        info.isChecked = isChecked
    }

    override fun onMeasure(widthMeasureSpec: Int, heightMeasureSpec: Int) {
        setMeasuredDimension(widthPx, heightPx)
    }

    override fun onSizeChanged(w: Int, h: Int, oldw: Int, oldh: Int) {
        val diameter = h - padPx * 2f
        glide.setSpans(
            listOf(
                Glide.Span(padPx, padPx + diameter),
                Glide.Span(w - padPx - diameter, w - padPx),
            ),
        )
    }

    override fun onAttachedToWindow() {
        super.onAttachedToWindow()
        runner.start()
    }

    override fun onDetachedFromWindow() {
        runner.stop()
        super.onDetachedFromWindow()
    }

    override fun onDraw(canvas: Canvas) {
        val w = width.toFloat()
        val h = height.toFloat()
        val radius = h / 2f

        // How far the thumb's centre has travelled from the off end (0) to the on end (1).
        val thumbRadius = (h - padPx * 2f) / 2f
        val travel = w - padPx * 2f - thumbRadius * 2f
        val progress = (((glide.left + glide.right) / 2f - padPx - thumbRadius) / travel).coerceIn(0f, 1f)

        trackPaint.color = lerpColor(TRACK_OFF, SynkTheme.ACCENT_WHITE, progress)
        rect.set(0f, 0f, w, h)
        canvas.drawRoundRect(rect, radius, radius, trackPaint)

        thumbPaint.color = lerpColor(THUMB_OFF, SynkTheme.ACCENT_DARK, progress)
        rect.set(glide.left, padPx, glide.right, h - padPx)
        canvas.drawRoundRect(rect, thumbRadius, thumbRadius, thumbPaint)
    }

    private fun lerpColor(from: Int, to: Int, t: Float): Int {
        val r = (Color.red(from) + (Color.red(to) - Color.red(from)) * t).toInt()
        val g = (Color.green(from) + (Color.green(to) - Color.green(from)) * t).toInt()
        val b = (Color.blue(from) + (Color.blue(to) - Color.blue(from)) * t).toInt()
        return Color.rgb(r, g, b)
    }

    private companion object {
        const val OFF = 0
        const val ON = 1
        val TRACK_OFF = Color.parseColor("#272727")
        val THUMB_OFF = Color.parseColor("#8A8A8A")
    }
}
