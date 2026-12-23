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
import android.widget.ImageView
import android.widget.LinearLayout
import android.widget.TextView
import kotlin.math.abs
import kotlin.math.ceil

/**
 * A row of options with a [Glide] pill drawn behind them: every segmented control (equal-weight
 * text options) and, given [icons], the bottom tab bar, whose unselected options show their icon
 * alone and whose selected option opens to icon and label, the widths moving with the pill (see
 * [IconTabLayout]). The options are drawn twice: in their own colour outside the pill, and in
 * dark ink clipped to the pill's rendered shape, so an option changes colour exactly under the
 * moving pill. A tap or a horizontal swipe selects with a haptic tick and reports it through
 * [onUserSelect]; [moveTo] is for selections made by the app.
 */
class GlideTabBar(context: Context, labels: List<String>, private val icons: List<Int>? = null) : LinearLayout(context) {

    /** Called for a selection the user made, after the pill has been retargeted. */
    var onUserSelect: (Int) -> Unit = {}

    private val glide = Glide()
    private val runner = GlideRunner(this, glide) { if (icons != null) followPill() }
    private val pillPaint = Paint(Paint.ANTI_ALIAS_FLAG).apply { color = SynkTheme.ACCENT_WHITE }
    private val inkPaint = Paint().apply { colorFilter = PorterDuffColorFilter(SynkTheme.ACCENT_DARK, PorterDuff.Mode.SRC_IN) }
    private val pillRect = RectF()
    private val pillPath = Path()
    private val pillRadius = SynkTheme.dp(context, SynkTheme.RADIUS_CONTROL_DP).toFloat()
    private val density = resources.displayMetrics.density
    private val pillInset = SynkTheme.dp(context, 4)

    // Left and right of every child as last handed to the glide, so an unchanged layout costs nothing.
    private var childBounds = IntArray(0)

    // Icon bar: the option widths drawn now, the ones the current move started from and ends at,
    // a reusable frame buffer, and the pill centres at both ends of the move, which pace the widths.
    private val closedPx = SynkTheme.dp(context, CLOSED_OPTION_DP)
    private val iconPx = SynkTheme.dp(context, ICON_DP)
    private val labelGapPx = SynkTheme.dp(context, LABEL_GAP_DP)
    private val touchHeightPx = SynkTheme.dp(context, SynkRows.TOUCH_TARGET_DP)
    private var widths = IntArray(0)
    private var nextWidths = IntArray(labels.size)
    private var fromWidths = IntArray(0)
    private var toWidths = IntArray(0)
    private var fromCentre = 0f
    private var toCentre = 0f
    private var lastIconTotal = -1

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
        labels.forEachIndexed { index, label ->
            addView(if (icons == null) option(label, index) else iconOption(label, icons[index], index))
        }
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

    // The option is the touch target and carries the tab's name; its label is drawn but not read out twice.
    private fun iconOption(label: String, icon: Int, index: Int): IconOptionView =
        IconOptionView(context, label, icon, iconPx, labelGapPx).apply {
            layoutParams = LayoutParams(closedPx, touchHeightPx)
            setOnClickListener { userSelect(index) }
            SynkTheme.attachPressFeedback(this)
        }

    private fun styleOptions() {
        for (i in 0 until childCount) {
            val active = i == glide.selected
            val option = getChildAt(i)
            if (option is TextView) option.typeface = if (active) SynkTheme.fontSemiBold(context) else SynkTheme.fontMedium(context)
            option.isSelected = active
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
        select(index, animate = ValueAnimator.areAnimatorsEnabled())
        onUserSelect(index)
    }

    /** Moves the pill to option [index], gliding only while the bar is laid out and on screen. */
    fun moveTo(index: Int) {
        select(index, animate = isLaidOut && isShown && ValueAnimator.areAnimatorsEnabled())
    }

    /** Shows or hides the "new" dot on icon option [index]. */
    fun setNew(index: Int, shown: Boolean) {
        (getChildAt(index) as IconOptionView).setNew(shown)
    }

    private fun select(index: Int, animate: Boolean) {
        if (icons == null || width == 0) glide.select(index, animate) else layoutIcons(index, animate)
        styleOptions()
        runner.start()
    }

    override fun onMeasure(widthMeasureSpec: Int, heightMeasureSpec: Int) {
        if (icons == null) {
            super.onMeasure(widthMeasureSpec, heightMeasureSpec)
            return
        }
        val h = resolveSize(touchHeightPx + paddingTop + paddingBottom, heightMeasureSpec)
        val w = MeasureSpec.getSize(widthMeasureSpec)
        val innerH = (h - paddingTop - paddingBottom).coerceAtLeast(0)
        val hSpec = MeasureSpec.makeMeasureSpec(innerH, MeasureSpec.EXACTLY)
        for (i in 0 until childCount) {
            val childW = if (i < widths.size) widths[i] else closedPx
            getChildAt(i).measure(MeasureSpec.makeMeasureSpec(childW, MeasureSpec.EXACTLY), hSpec)
        }
        setMeasuredDimension(w, h)
    }

    override fun onLayout(changed: Boolean, l: Int, t: Int, r: Int, b: Int) {
        if (icons == null) {
            super.onLayout(changed, l, t, r, b)
            recordOptions()
            return
        }
        val total = r - l - paddingLeft - paddingRight
        if (total <= 0) return
        if (widths.size != childCount || total != lastIconTotal) {
            lastIconTotal = total
            layoutIcons(glide.selected, animate = false)
        } else {
            positionIcons()
        }
    }

    // The new widths and spans are known at once: the pill heads for the selected option's final
    // span, and the widths follow it frame by frame (followPill), so both arrive together.
    private fun layoutIcons(index: Int, animate: Boolean) {
        val total = width - paddingLeft - paddingRight
        if (total <= 0) return
        lastIconTotal = total
        toWidths = IconTabLayout.widths(childCount, index, total, closedPx)
        val spans = IconTabLayout.spans(toWidths, paddingLeft.toFloat())
        val moving = animate && glide.measured && widths.size == childCount
        fromWidths = if (moving) widths.copyOf() else toWidths
        fromCentre = (glide.left + glide.right) / 2f
        toCentre = (spans[index].left + spans[index].right) / 2f
        glide.reflow(spans, index, moving)
        applyWidths(if (moving) fromWidths else toWidths)
    }

    private fun followPill() {
        val f = if (glide.moving) IconTabLayout.progress(fromCentre, toCentre, (glide.left + glide.right) / 2f) else 1f
        IconTabLayout.betweenInto(fromWidths, toWidths, f, nextWidths)
        applyWidths(nextWidths)
    }

    // Positions children directly inside this bar's fixed bounds without calling requestLayout()
    // or mutating LayoutParams, so animating the tabs never triggers a window-wide measure/layout.
    private fun applyWidths(next: IntArray) {
        if (next.contentEquals(widths)) return
        if (widths.size != next.size) widths = next.copyOf() else next.copyInto(widths)
        positionIcons()
        invalidate()
    }

    private fun positionIcons() {
        val open = toWidths.maxOrNull() ?: return
        val top = paddingTop
        val bottom = height - paddingBottom
        var x = paddingLeft
        for (i in 0 until childCount) {
            val w = widths[i]
            val option = getChildAt(i) as IconOptionView
            option.setFrame(x, top, x + w, bottom, IconTabLayout.openness(w, closedPx, open))
            x += w
        }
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

    /**
     * One icon+label tab option whose label width is measured once at construction and whose
     * animated bounds are laid out locally in [setFrame] without calling [requestLayout].
     */
    private class IconOptionView(
        context: Context,
        private val labelText: String,
        iconRes: Int,
        private val iconPx: Int,
        private val labelGapPx: Int,
    ) : ViewGroup(context) {

        private val icon = ImageView(context).apply {
            setImageResource(iconRes)
            importantForAccessibility = IMPORTANT_FOR_ACCESSIBILITY_NO
        }
        private val label = SynkTheme.text(context, labelText, 14f, SynkTheme.fontSemiBold(context), SynkTheme.TEXT_SECONDARY, 1.2f).apply {
            importantForAccessibility = IMPORTANT_FOR_ACCESSIBILITY_NO
            maxLines = 1
            setHorizontallyScrolling(true)
            letterSpacing = LABEL_TRACKING
            alpha = 0f
        }
        private val labelWidthPx = ceil(label.paint.measureText(labelText)).toInt()
        private var openness = 0f

        init {
            contentDescription = labelText
            isClickable = true
            isFocusable = true
            addView(icon)
            addView(label)
        }

        fun setNew(shown: Boolean) {
            SynkTheme.setNewDot(icon, shown)
            contentDescription = if (shown) "$labelText, new" else labelText
        }

        override fun onMeasure(widthMeasureSpec: Int, heightMeasureSpec: Int) {
            val w = MeasureSpec.getSize(widthMeasureSpec)
            val h = MeasureSpec.getSize(heightMeasureSpec)
            val iconSpec = MeasureSpec.makeMeasureSpec(iconPx, MeasureSpec.EXACTLY)
            icon.measure(iconSpec, iconSpec)
            label.measure(
                MeasureSpec.makeMeasureSpec(labelWidthPx, MeasureSpec.EXACTLY),
                MeasureSpec.makeMeasureSpec(h, MeasureSpec.AT_MOST),
            )
            setMeasuredDimension(w, h)
        }

        override fun onLayout(changed: Boolean, l: Int, t: Int, r: Int, b: Int) {
            val w = r - l
            val h = b - t
            val shownLabelW = (labelWidthPx * openness).toInt()
            val gap = (labelGapPx * openness).toInt()
            val contentW = iconPx + gap + shownLabelW
            val iconLeft = ((w - contentW) / 2).coerceAtLeast(0)
            val iconTop = (h - iconPx) / 2
            icon.layout(iconLeft, iconTop, iconLeft + iconPx, iconTop + iconPx)
            val labelH = label.measuredHeight
            val labelTop = (h - labelH) / 2
            val labelLeft = iconLeft + iconPx + gap
            val labelRight = (labelLeft + shownLabelW).coerceAtMost(w)
            label.layout(labelLeft, labelTop, labelRight, labelTop + labelH)
        }

        fun setFrame(left: Int, top: Int, right: Int, bottom: Int, nextOpenness: Float) {
            openness = nextOpenness
            label.alpha = nextOpenness
            if (icon.measuredWidth == 0 || label.measuredHeight == 0) {
                measure(
                    MeasureSpec.makeMeasureSpec((right - left).coerceAtLeast(0), MeasureSpec.EXACTLY),
                    MeasureSpec.makeMeasureSpec((bottom - top).coerceAtLeast(0), MeasureSpec.EXACTLY),
                )
            }
            layout(left, top, right, bottom)
        }
    }

    private companion object {
        const val CLOSED_OPTION_DP = 64
        const val ICON_DP = 22
        const val LABEL_GAP_DP = 6
        const val LABEL_TRACKING = 0.007f
        const val SWIPE_START_DP = 24
        const val SWIPE_FAIL_DP = 12
        const val SWIPE_COMMIT_DP = 72
        const val SWIPE_COMMIT_VELOCITY_DP = 600
    }
}
