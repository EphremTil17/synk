package aa.synk.ui.components

import android.animation.ValueAnimator
import android.annotation.SuppressLint
import android.content.Context
import android.graphics.Canvas
import android.graphics.Paint
import android.graphics.Path
import android.graphics.PorterDuff
import android.graphics.PorterDuffColorFilter
import android.graphics.RectF
import android.os.Build
import android.view.Gravity
import android.view.HapticFeedbackConstants
import android.view.MotionEvent
import android.view.VelocityTracker
import android.view.ViewGroup
import android.widget.LinearLayout
import android.widget.TextView
import kotlin.math.abs

/**
 * A row of equal-weight text options with a [Glide] pill drawn behind them: the bottom tab bar
 * and every segmented control. The labels are drawn twice: in their own colour outside the pill,
 * and in dark ink clipped to the pill's rendered shape, so a label changes colour exactly under
 * the moving pill. A tap or a horizontal swipe selects with a haptic tick and reports it through
 * [onUserSelect]; [moveTo] is for selections made by the app.
 */
class GlideTabBar(context: Context, labels: List<String>) : LinearLayout(context) {

    /** Called for a selection the user made, after the pill has been retargeted. */
    var onUserSelect: (Int) -> Unit = {}

    private val glide = Glide()
    private val runner = GlideRunner(this, glide)
    private val pillPaint = Paint(Paint.ANTI_ALIAS_FLAG).apply { color = SynkTheme.ACCENT_WHITE }
    private val inkPaint = Paint().apply { colorFilter = PorterDuffColorFilter(SynkTheme.ACCENT_DARK, PorterDuff.Mode.SRC_IN) }
    private val pillRect = RectF()
    private val pillPath = Path()
    private val pillRadius = SynkTheme.dp(context, SynkTheme.RADIUS_CONTROL_DP).toFloat()
    private val density = resources.displayMetrics.density
    private val pillInset = SynkTheme.dp(context, 4)

    // Left and right of every child as last handed to the glide, so an unchanged layout costs nothing.
    private var childBounds = IntArray(0)

    private var downX = 0f
    private var downY = 0f
    private var swipeFailed = false
    private var swiping = false
    private var velocity: VelocityTracker? = null

    init {
        setWillNotDraw(false)
        orientation = HORIZONTAL
        // The options keep the full 48 dp touch height; the pill sits 4 dp in from the bar on every side.
        setPadding(pillInset, 0, pillInset, 0)
        background = SynkTheme.roundedBox(
            fillColor = SynkTheme.BG_SURFACE,
            strokeColor = SynkTheme.BORDER_HAIRLINE,
            radiusPx = SynkTheme.dp(context, SynkTheme.RADIUS_CARD_DP).toFloat(),
            strokePx = SynkTheme.dp(context, 1),
        )
        labels.forEachIndexed { index, label -> addView(option(label, index)) }
        styleOptions()
    }

    // The selected label's dark ink is drawn by the bar, only where the pill covers it.
    private fun option(label: String, index: Int): TextView =
        SynkTheme.text(context, label, 16f, SynkTheme.fontMedium(context), SynkTheme.TEXT_SECONDARY, 1.2f).apply {
            gravity = Gravity.CENTER
            minHeight = SynkTheme.dp(context, SynkRows.TOUCH_TARGET_DP)
            layoutParams = LayoutParams(0, ViewGroup.LayoutParams.WRAP_CONTENT, 1f)
            isClickable = true
            isFocusable = true
            setOnClickListener { userSelect(index) }
            SynkTheme.attachPressFeedback(this)
        }

    private fun styleOptions() {
        for (i in 0 until childCount) {
            val active = i == glide.selected
            val label = getChildAt(i) as TextView
            label.typeface = if (active) SynkTheme.fontSemiBold(context) else SynkTheme.fontMedium(context)
            label.isSelected = active
        }
    }

    /** Selects a tap on option [index]: a haptic tick, the pill on its way, and the callback. */
    fun userSelect(index: Int) {
        if (index == glide.selected) return
        performHapticFeedback(
            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.UPSIDE_DOWN_CAKE) {
                HapticFeedbackConstants.SEGMENT_TICK
            } else {
                HapticFeedbackConstants.CLOCK_TICK
            },
        )
        glide.select(index, animate = ValueAnimator.areAnimatorsEnabled())
        styleOptions()
        runner.start()
        onUserSelect(index)
    }

    /** Moves the pill to option [index], gliding only while the bar is laid out and on screen. */
    fun moveTo(index: Int) {
        glide.select(index, animate = isLaidOut && isShown && ValueAnimator.areAnimatorsEnabled())
        styleOptions()
        runner.start()
    }

    override fun onLayout(changed: Boolean, l: Int, t: Int, r: Int, b: Int) {
        super.onLayout(changed, l, t, r, b)
        recordOptions()
    }

    private fun recordOptions() {
        var same = childBounds.size == childCount * 2
        for (i in 0 until childCount) {
            val child = getChildAt(i)
            same = same && childBounds[i * 2] == child.left && childBounds[i * 2 + 1] == child.right
        }
        if (same) return
        childBounds = IntArray(childCount * 2) { i -> getChildAt(i / 2).let { if (i % 2 == 0) it.left else it.right } }
        glide.setSpans(List(childCount) { Glide.Span(childBounds[it * 2].toFloat(), childBounds[it * 2 + 1].toFloat()) })
        invalidate()
    }

    override fun dispatchDraw(canvas: Canvas) {
        if (!glide.measured) {
            super.dispatchDraw(canvas)
            return
        }
        pillRect.set(glide.left, pillInset.toFloat(), glide.right, (height - pillInset).toFloat())
        canvas.drawRoundRect(pillRect, pillRadius, pillRadius, pillPaint)
        pillPath.rewind()
        pillPath.addRoundRect(pillRect, pillRadius, pillRadius, Path.Direction.CW)

        canvas.save()
        canvas.clipOutPath(pillPath)
        super.dispatchDraw(canvas)
        canvas.restore()

        canvas.save()
        canvas.clipPath(pillPath)
        canvas.saveLayer(pillRect, inkPaint)
        super.dispatchDraw(canvas)
        canvas.restore()
        canvas.restore()
    }

    override fun onAttachedToWindow() {
        super.onAttachedToWindow()
        runner.start()
    }

    override fun onDetachedFromWindow() {
        runner.stop()
        super.onDetachedFromWindow()
    }

    override fun onInterceptTouchEvent(ev: MotionEvent): Boolean {
        when (ev.actionMasked) {
            MotionEvent.ACTION_DOWN, MotionEvent.ACTION_MOVE -> trackSwipe(ev)
            MotionEvent.ACTION_UP, MotionEvent.ACTION_CANCEL -> endSwipe()
        }
        return swiping
    }

    // The bar takes the whole gesture itself, so a swipe may also start in its padding. It is not
    // a button: a swipe only supplements the labels, which are themselves accessible.
    @SuppressLint("ClickableViewAccessibility")
    override fun onTouchEvent(ev: MotionEvent): Boolean {
        when (ev.actionMasked) {
            MotionEvent.ACTION_DOWN, MotionEvent.ACTION_MOVE -> trackSwipe(ev)
            MotionEvent.ACTION_UP -> {
                velocity?.addMovement(ev)
                if (swiping) commitSwipe(ev.x - downX)
                endSwipe()
            }
            MotionEvent.ACTION_CANCEL -> endSwipe()
        }
        return true
    }

    private fun trackSwipe(ev: MotionEvent) {
        if (ev.actionMasked == MotionEvent.ACTION_DOWN) {
            downX = ev.x
            downY = ev.y
            swipeFailed = false
            swiping = false
            velocity?.recycle()
            velocity = VelocityTracker.obtain()
        }
        velocity?.addMovement(ev)
        if (swipeFailed || swiping) return
        if (abs(ev.y - downY) > SWIPE_FAIL_DP * density) {
            swipeFailed = true
        } else if (abs(ev.x - downX) > SWIPE_START_DP * density) {
            swiping = true
            // A scrolling parent (Settings) must not take the swipe from here on.
            parent?.requestDisallowInterceptTouchEvent(true)
        }
    }

    /** Steps one option the way the finger moves, so the pill follows it; a flick's direction wins over the drag's. */
    private fun commitSwipe(dx: Float) {
        velocity?.computeCurrentVelocity(1000)
        val vx = velocity?.xVelocity ?: 0f
        val flicked = abs(vx) >= SWIPE_COMMIT_VELOCITY_DP * density
        if (!flicked && abs(dx) < SWIPE_COMMIT_DP * density) return
        val direction = if ((if (flicked) vx else dx) > 0f) 1 else -1
        userSelect((glide.selected + direction).coerceIn(0, childCount - 1))
    }

    private fun endSwipe() {
        swiping = false
        velocity?.recycle()
        velocity = null
    }

    private companion object {
        const val SWIPE_START_DP = 24
        const val SWIPE_FAIL_DP = 12
        const val SWIPE_COMMIT_DP = 72
        const val SWIPE_COMMIT_VELOCITY_DP = 600
    }
}
