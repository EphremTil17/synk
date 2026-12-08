package aa.synk.ui.components

import android.animation.ValueAnimator
import android.content.Context
import android.graphics.Canvas
import android.graphics.Color
import android.graphics.Paint
import android.graphics.RectF
import android.view.HapticFeedbackConstants
import android.view.View
import android.view.animation.DecelerateInterpolator

/**
 * Custom monochrome pill toggle matching WhisperDoc & Synk Windows 1:1:
 * - ON: pure white track with crisp `#0A0A0A` thumb
 * - OFF: `#272727` track with `#8A8A8A` thumb
 * - Smooth spring-like slide animation + micro haptic tick
 */
class SynkToggle(
    context: Context,
    initialChecked: Boolean,
    private val onToggle: (Boolean) -> Unit,
) : View(context) {

    var isChecked: Boolean = initialChecked
        private set

    private var progress: Float = if (initialChecked) 1f else 0f
    private var animator: ValueAnimator? = null

    private val trackPaint = Paint(Paint.ANTI_ALIAS_FLAG)
    private val thumbPaint = Paint(Paint.ANTI_ALIAS_FLAG)
    private val trackRect = RectF()

    private val widthPx = SynkTheme.dp(context, 46)
    private val heightPx = SynkTheme.dp(context, 26)
    private val padPx = SynkTheme.dp(context, 3).toFloat()

    init {
        isClickable = true
        isFocusable = true
        setOnClickListener {
            performHapticFeedback(HapticFeedbackConstants.CLOCK_TICK)
            setChecked(!isChecked, animate = true)
            onToggle(isChecked)
        }
    }

    fun setChecked(checked: Boolean, animate: Boolean) {
        if (isChecked == checked) return
        isChecked = checked
        animator?.cancel()
        val target = if (checked) 1f else 0f
        if (!animate) {
            progress = target
            invalidate()
            return
        }
        animator = ValueAnimator.ofFloat(progress, target).apply {
            duration = 190L
            interpolator = DecelerateInterpolator(1.6f)
            addUpdateListener {
                progress = it.animatedValue as Float
                invalidate()
            }
            start()
        }
    }

    override fun onMeasure(widthMeasureSpec: Int, heightMeasureSpec: Int) {
        setMeasuredDimension(widthPx, heightPx)
    }

    override fun onDraw(canvas: Canvas) {
        val w = width.toFloat()
        val h = height.toFloat()
        val radius = h / 2f

        trackPaint.color = lerpColor(Color.parseColor("#272727"), SynkTheme.ACCENT_WHITE, progress)
        trackRect.set(0f, 0f, w, h)
        canvas.drawRoundRect(trackRect, radius, radius, trackPaint)

        val thumbRadius = (h - padPx * 2f) / 2f
        val startCx = padPx + thumbRadius
        val endCx = w - padPx - thumbRadius
        val cx = startCx + (endCx - startCx) * progress

        thumbPaint.color = lerpColor(Color.parseColor("#8A8A8A"), SynkTheme.ACCENT_DARK, progress)
        canvas.drawCircle(cx, h / 2f, thumbRadius, thumbPaint)
    }

    private fun lerpColor(from: Int, to: Int, t: Float): Int {
        val r = (Color.red(from) + (Color.red(to) - Color.red(from)) * t).toInt()
        val g = (Color.green(from) + (Color.green(to) - Color.green(from)) * t).toInt()
        val b = (Color.blue(from) + (Color.blue(to) - Color.blue(from)) * t).toInt()
        return Color.rgb(r, g, b)
    }
}
