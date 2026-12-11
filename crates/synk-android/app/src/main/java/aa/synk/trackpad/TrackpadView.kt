package aa.synk.trackpad

import aa.synk.R
import aa.synk.SynkApp
import aa.synk.nativebridge.SynkNative
import aa.synk.ui.components.SynkTheme
import android.animation.ValueAnimator
import android.content.Context
import android.graphics.Bitmap
import android.graphics.BitmapShader
import android.graphics.Canvas
import android.graphics.Color
import android.graphics.Matrix
import android.graphics.Paint
import android.graphics.Path
import android.graphics.RadialGradient
import android.graphics.RectF
import android.graphics.Shader
import android.os.Build
import android.view.Choreographer
import android.view.HapticFeedbackConstants
import android.view.MotionEvent
import android.view.View
import kotlin.math.ceil

/**
 * Matte-black touch surface. Every digitizer sample, including the historical ones batched
 * into a MotionEvent, goes to [TrackpadGestures] with its own timestamp and straight on to
 * the Rust UDP sender. Gestures request unbuffered dispatch so samples arrive as the
 * digitizer produces them instead of once per frame.
 *
 * Motion is strictly bound to the pad rectangle: sliding past an edge cuts input off, and
 * re-entering re-anchors without a jump. A fast two-finger scroll keeps coasting, one step per
 * frame, until it slows down, a touch starts, the link refuses a packet or the view goes away.
 */
class TrackpadView(context: Context) : View(context) {

    private companion object {
        const val HINT_FADE_MS = 160L
        const val HINT_ICON_ALPHA = 128
        const val MAX_FINGERS = 5

        // The offline banner covers the top 12 + 48 dp of the pad; the hint stays below it.
        const val HINT_TOP_RESERVE_DP = 68
        const val HINT_ICON_GAP_DP = 20
        const val HINT_TEXT_BELOW_TITLE_DP = 50
    }

    private val density = resources.displayMetrics.density
    private val pointerAccel: AccelPreset?
        get() = (context.applicationContext as SynkApp).let { if (it.pointerAccel) it.pointerAccelPreset else null }

    private val gestures = TrackpadGestures(
        density,
        PointerSink { dx8, dy8, wheelX, wheelY, timeNanos ->
            SynkNative.sendPointer(dx8, dy8, wheelX, wheelY, timeNanos)
        },
        Buttons.state,
    )

    private val flingFrame = object : Choreographer.FrameCallback {
        override fun doFrame(frameTimeNanos: Long) {
            if (gestures.flingStep(frameTimeNanos)) Choreographer.getInstance().postFrameCallback(this)
        }
    }

    private val fillPaint = Paint(Paint.ANTI_ALIAS_FLAG).apply {
        color = Color.parseColor("#0F0F0F")
        style = Paint.Style.FILL
    }

    private val borderPaint = Paint(Paint.ANTI_ALIAS_FLAG).apply {
        color = Color.parseColor("#222222")
        style = Paint.Style.STROKE
        strokeWidth = SynkTheme.dp(context, 1).toFloat()
    }

    private val hintTitlePaint = Paint(Paint.ANTI_ALIAS_FLAG).apply {
        color = SynkTheme.TEXT_SECONDARY
        typeface = SynkTheme.fontMedium(context)
        textSize = SynkTheme.sp(context, 16f)
        textAlign = Paint.Align.CENTER
    }

    private val hintSubPaint = Paint(Paint.ANTI_ALIAS_FLAG).apply {
        color = SynkTheme.TEXT_MUTED
        typeface = SynkTheme.fontMedium(context)
        textSize = SynkTheme.sp(context, 14f)
        textAlign = Paint.Align.CENTER
    }

    private val boundsRect = RectF()
    private val dotRect = RectF()
    private val clipPath = Path()
    private val cornerRadius = SynkTheme.dp(context, SynkTheme.RADIUS_CARD_DP).toFloat()
    private val dotSpacing = SynkTheme.dp(context, 24).toFloat()
    private val glowRadius = SynkTheme.dp(context, 72).toFloat()

    // One dot per tile, repeated by a shader: the whole grid is a single draw call.
    private val dotPaint = Paint().apply {
        val tile = Bitmap.createBitmap(dotSpacing.toInt(), dotSpacing.toInt(), Bitmap.Config.ARGB_8888)
        val dotPaintInTile = Paint(Paint.ANTI_ALIAS_FLAG).apply { color = Color.parseColor("#1D1D1D") }
        Canvas(tile).drawCircle(tile.width / 2f, tile.height / 2f, SynkTheme.dp(context, 1) * 1.1f, dotPaintInTile)
        shader = BitmapShader(tile, Shader.TileMode.REPEAT, Shader.TileMode.REPEAT).apply {
            setLocalMatrix(Matrix().apply { setTranslate(dotSpacing / 2f, dotSpacing / 2f) })
        }
    }

    // Centred on the origin and moved with canvas.translate, so nothing is allocated per frame.
    private val glowPaint = Paint(Paint.ANTI_ALIAS_FLAG).apply {
        style = Paint.Style.FILL
        shader = RadialGradient(
            0f,
            0f,
            glowRadius,
            Color.argb(38, 255, 255, 255),
            Color.TRANSPARENT,
            Shader.TileMode.CLAMP,
        )
    }

    // A decorative hint of a hand on a touchpad, in the muted grey.
    private val hintIcon = resources.getDrawable(R.drawable.ic_hand, context.theme).mutate().apply { setTint(SynkTheme.TEXT_MUTED) }
    private var hintAlpha = 1f
    private var hintFade: ValueAnimator? = null

    private var activeTouch = false
    private var outOfBounds = false

    // Where every finger on the pad is, for one glow each; the gestures themselves use the centroid.
    private val fingerX = FloatArray(MAX_FINGERS)
    private val fingerY = FloatArray(MAX_FINGERS)
    private var fingerCount = 0

    init {
        isSoundEffectsEnabled = false
    }

    override fun onSizeChanged(w: Int, h: Int, oldw: Int, oldh: Int) {
        super.onSizeChanged(w, h, oldw, oldh)
        val inset = borderPaint.strokeWidth
        boundsRect.set(inset, inset, w - inset, h - inset)
        clipPath.reset()
        clipPath.addRoundRect(boundsRect, cornerRadius, cornerRadius, Path.Direction.CW)

        // Dots sit at multiples of the spacing, from one spacing in until 0.6 spacing short of the edge.
        val lastCol = ceil(w / dotSpacing - 0.6f).toInt() - 1
        val lastRow = ceil(h / dotSpacing - 0.6f).toInt() - 1
        if (lastCol >= 1 && lastRow >= 1) {
            dotRect.set(dotSpacing / 2f, dotSpacing / 2f, dotSpacing * lastCol + dotSpacing / 2f, dotSpacing * lastRow + dotSpacing / 2f)
        } else {
            dotRect.setEmpty()
        }
    }

    override fun onDraw(canvas: Canvas) {
        canvas.drawRoundRect(boundsRect, cornerRadius, cornerRadius, fillPaint)
        if (!dotRect.isEmpty) canvas.drawRect(dotRect, dotPaint)

        if (activeTouch) {
            val save = canvas.save()
            canvas.clipPath(clipPath)
            for (i in 0 until fingerCount) {
                if (!isInsideBounds(fingerX[i], fingerY[i])) continue
                canvas.translate(fingerX[i], fingerY[i])
                canvas.drawCircle(0f, 0f, glowRadius, glowPaint)
                canvas.translate(-fingerX[i], -fingerY[i])
            }
            canvas.restoreToCount(save)
        }
        if (hintAlpha > 0f) drawHint(canvas)

        canvas.drawRoundRect(boundsRect, cornerRadius, cornerRadius, borderPaint)
    }

    // The icon (when there is room for it) and three lines of text, centred in the pad below the strip
    // the offline banner covers, so nothing overlaps the banner or is cut off on a short pad.
    private fun drawHint(canvas: Canvas) {
        val bannerStrip = SynkTheme.dp(context, HINT_TOP_RESERVE_DP)
        val room = height - bannerStrip
        val iconHeight = hintIcon.intrinsicHeight
        val titleAscent = SynkTheme.dp(context, 18)
        val textBlock = titleAscent + SynkTheme.dp(context, HINT_TEXT_BELOW_TITLE_DP)
        val withIcon = room >= iconHeight + SynkTheme.dp(context, HINT_ICON_GAP_DP) + textBlock
        if (!withIcon && room < textBlock) return
        val block = if (withIcon) iconHeight + SynkTheme.dp(context, HINT_ICON_GAP_DP) + textBlock else textBlock
        val cx = width / 2f
        var top = bannerStrip + (room - block) / 2f
        hintTitlePaint.alpha = (255 * hintAlpha).toInt()
        hintSubPaint.alpha = hintTitlePaint.alpha
        if (withIcon) {
            val iconWidth = hintIcon.intrinsicWidth
            hintIcon.setBounds((cx - iconWidth / 2f).toInt(), top.toInt(), (cx + iconWidth / 2f).toInt(), top.toInt() + iconHeight)
            hintIcon.alpha = (HINT_ICON_ALPHA * hintAlpha).toInt()
            hintIcon.draw(canvas)
            top += iconHeight + SynkTheme.dp(context, HINT_ICON_GAP_DP)
        }
        val title = top + titleAscent
        canvas.drawText("Precision Trackpad", cx, title, hintTitlePaint)
        canvas.drawText("Tap to click", cx, title + SynkTheme.dp(context, 24), hintSubPaint)
        canvas.drawText("Two fingers to scroll or right-click", cx, title + SynkTheme.dp(context, 44), hintSubPaint)
    }

    // The hint fades out while a finger is on the pad and back in when it lifts.
    private fun fadeHint(visible: Boolean) {
        hintFade?.cancel()
        val target = if (visible) 1f else 0f
        if (!ValueAnimator.areAnimatorsEnabled()) {
            hintAlpha = target
            return
        }
        hintFade = ValueAnimator.ofFloat(hintAlpha, target).apply {
            duration = HINT_FADE_MS
            addUpdateListener {
                hintAlpha = it.animatedValue as Float
                invalidate()
            }
            start()
        }
    }

    override fun onTouchEvent(event: MotionEvent): Boolean {
        when (event.actionMasked) {
            MotionEvent.ACTION_DOWN -> {
                stopFling()
                if (!isInsideBounds(event.x, event.y)) {
                    activeTouch = false
                    outOfBounds = true
                    return false
                }
                requestUnbufferedDispatch(event)
                activeTouch = true
                fadeHint(visible = false)
                outOfBounds = false
                trackFingers(event, skip = -1)
                gestures.down(event.x, event.y, event.eventTime, currentNanos(event), pointerAccel)
                parent?.requestDisallowInterceptTouchEvent(true)
                invalidate()
                return true
            }

            MotionEvent.ACTION_POINTER_DOWN -> {
                reanchor(event, skip = -1)
                return true
            }

            MotionEvent.ACTION_POINTER_UP -> {
                reanchor(event, skip = event.actionIndex)
                return true
            }

            MotionEvent.ACTION_MOVE -> {
                val count = event.pointerCount
                for (h in 0 until event.historySize) {
                    var sumX = 0f
                    var sumY = 0f
                    for (p in 0 until count) {
                        sumX += event.getHistoricalX(p, h)
                        sumY += event.getHistoricalY(p, h)
                    }
                    sample(sumX / count, sumY / count, count, historicalNanos(event, h))
                }
                sample(centroidX(event, -1), centroidY(event, -1), count, currentNanos(event))
                trackFingers(event, skip = -1)

                invalidate()
                return true
            }

            MotionEvent.ACTION_UP, MotionEvent.ACTION_CANCEL -> {
                val cancelled = event.actionMasked == MotionEvent.ACTION_CANCEL
                activeTouch = false
                fadeHint(visible = true)
                val clicked = gestures.up(event.eventTime, cancelled, isInsideBounds(event.x, event.y))
                outOfBounds = false
                if (!cancelled && gestures.startFling(currentNanos(event))) {
                    Choreographer.getInstance().postFrameCallback(flingFrame)
                }
                if (clicked) {
                    performHapticFeedback(HapticFeedbackConstants.CLOCK_TICK)
                    performClick()
                }
                invalidate()
                return true
            }
        }
        return super.onTouchEvent(event)
    }

    override fun performClick(): Boolean = super.performClick()

    override fun onDetachedFromWindow() {
        hintFade?.cancel()
        Choreographer.getInstance().removeFrameCallback(flingFrame)
        gestures.abort()
        super.onDetachedFromWindow()
    }

    private fun stopFling() {
        Choreographer.getInstance().removeFrameCallback(flingFrame)
        gestures.stopFling()
    }

    private fun sample(x: Float, y: Float, count: Int, timeNanos: Long) {
        val inside = isInsideBounds(x, y)
        outOfBounds = !inside
        gestures.move(x, y, count, inside, timeNanos)
    }

    private fun reanchor(event: MotionEvent, skip: Int) {
        val x = centroidX(event, skip)
        val y = centroidY(event, skip)
        val remaining = event.pointerCount - (if (skip >= 0) 1 else 0)
        val inside = isInsideBounds(x, y)
        outOfBounds = !inside
        trackFingers(event, skip)
        gestures.pointerCountChanged(x, y, remaining, inside, currentNanos(event))
    }

    // Records the positions of the pointers still down, leaving out [skip], the one lifting.
    private fun trackFingers(event: MotionEvent, skip: Int) {
        fingerCount = 0
        for (i in 0 until event.pointerCount) {
            if (i == skip || fingerCount == MAX_FINGERS) continue
            fingerX[fingerCount] = event.getX(i)
            fingerY[fingerCount] = event.getY(i)
            fingerCount++
        }
    }

    private fun centroidX(event: MotionEvent, skip: Int): Float {
        var sum = 0f
        var n = 0
        for (i in 0 until event.pointerCount) {
            if (i == skip) continue
            sum += event.getX(i)
            n++
        }
        return sum / n
    }

    private fun centroidY(event: MotionEvent, skip: Int): Float {
        var sum = 0f
        var n = 0
        for (i in 0 until event.pointerCount) {
            if (i == skip) continue
            sum += event.getY(i)
            n++
        }
        return sum / n
    }

    private fun currentNanos(event: MotionEvent): Long =
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.UPSIDE_DOWN_CAKE) {
            event.eventTimeNanos
        } else {
            event.eventTime * 1_000_000L
        }

    private fun historicalNanos(event: MotionEvent, index: Int): Long =
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.UPSIDE_DOWN_CAKE) {
            event.getHistoricalEventTimeNanos(index)
        } else {
            event.getHistoricalEventTime(index) * 1_000_000L
        }

    private fun isInsideBounds(x: Float, y: Float): Boolean {
        return x >= boundsRect.left &&
            x <= boundsRect.right &&
            y >= boundsRect.top &&
            y <= boundsRect.bottom
    }
}
