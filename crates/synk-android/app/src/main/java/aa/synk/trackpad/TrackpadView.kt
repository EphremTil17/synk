package aa.synk.trackpad

import aa.synk.nativebridge.SynkNative
import aa.synk.ui.components.SynkTheme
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

    private val density = resources.displayMetrics.density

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
        color = Color.parseColor("#444444")
        typeface = SynkTheme.fontMedium(context)
        textSize = SynkTheme.dp(context, 14).toFloat()
        textAlign = Paint.Align.CENTER
    }

    private val hintSubPaint = Paint(Paint.ANTI_ALIAS_FLAG).apply {
        color = Color.parseColor("#303030")
        typeface = SynkTheme.fontRegular(context)
        textSize = SynkTheme.dp(context, 12).toFloat()
        textAlign = Paint.Align.CENTER
    }

    private val boundsRect = RectF()
    private val dotRect = RectF()
    private val clipPath = Path()
    private val cornerRadius = SynkTheme.dp(context, 18).toFloat()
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

    private var activeTouch = false
    private var outOfBounds = false
    private var touchX = 0f
    private var touchY = 0f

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

        if (activeTouch && !outOfBounds) {
            val save = canvas.save()
            canvas.clipPath(clipPath)
            canvas.translate(touchX, touchY)
            canvas.drawCircle(0f, 0f, glowRadius, glowPaint)
            canvas.restoreToCount(save)
        } else {
            val cy = height / 2f
            canvas.drawText("Precision Trackpad", width / 2f, cy - SynkTheme.dp(context, 6), hintTitlePaint)
            canvas.drawText(
                "Tap to click · Two fingers to scroll or right-click",
                width / 2f,
                cy + SynkTheme.dp(context, 14),
                hintSubPaint,
            )
        }

        canvas.drawRoundRect(boundsRect, cornerRadius, cornerRadius, borderPaint)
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
                outOfBounds = false
                touchX = event.x
                touchY = event.y
                gestures.down(event.x, event.y, event.eventTime)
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
                val wasOutside = outOfBounds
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

                // One redraw per event, and none while the finger stays outside the pad.
                if (!(wasOutside && outOfBounds)) invalidate()
                return true
            }

            MotionEvent.ACTION_UP, MotionEvent.ACTION_CANCEL -> {
                val cancelled = event.actionMasked == MotionEvent.ACTION_CANCEL
                activeTouch = false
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
        if (inside) {
            touchX = x
            touchY = y
        }
        gestures.move(x, y, count, inside, timeNanos)
    }

    private fun reanchor(event: MotionEvent, skip: Int) {
        val x = centroidX(event, skip)
        val y = centroidY(event, skip)
        val remaining = event.pointerCount - (if (skip >= 0) 1 else 0)
        val inside = isInsideBounds(x, y)
        outOfBounds = !inside
        if (inside) {
            touchX = x
            touchY = y
        }
        gestures.pointerCountChanged(x, y, remaining, inside)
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
