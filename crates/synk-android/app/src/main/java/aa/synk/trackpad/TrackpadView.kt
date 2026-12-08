package aa.synk.trackpad

import aa.synk.nativebridge.SynkNative
import aa.synk.ui.components.SynkTheme
import android.content.Context
import android.graphics.Canvas
import android.graphics.Color
import android.graphics.Paint
import android.graphics.Path
import android.graphics.RadialGradient
import android.graphics.RectF
import android.graphics.Shader
import android.view.HapticFeedbackConstants
import android.view.MotionEvent
import android.view.View
import kotlin.math.abs
import kotlin.math.roundToInt

/**
 * Precision matte-black touch surface feeding Android's full digitizer sample stream
 * (including `MotionEvent` historical points) directly into Rust ChaCha20-Poly1305 UDP.
 *
 * Boundary guarantee: pointer movement and touch aura are strictly bound inside the
 * precision trackpad rectangle; sliding past any edge cuts off input immediately.
 */
class TrackpadView(context: Context) : View(context) {

    var onTelemetryUpdate: ((packetsPerSec: Int) -> Unit)? = null

    private val fillPaint = Paint(Paint.ANTI_ALIAS_FLAG).apply {
        color = Color.parseColor("#0F0F0F")
        style = Paint.Style.FILL
    }

    private val borderPaint = Paint(Paint.ANTI_ALIAS_FLAG).apply {
        color = Color.parseColor("#222222")
        style = Paint.Style.STROKE
        strokeWidth = SynkTheme.dp(context, 1).toFloat()
    }

    private val dotPaint = Paint(Paint.ANTI_ALIAS_FLAG).apply {
        color = Color.parseColor("#1D1D1D")
        style = Paint.Style.FILL
    }

    private val glowPaint = Paint(Paint.ANTI_ALIAS_FLAG).apply {
        style = Paint.Style.FILL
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
    private val clipPath = Path()
    private val cornerRadius = SynkTheme.dp(context, 18).toFloat()
    private val dotSpacing = SynkTheme.dp(context, 24).toFloat()
    private val dotRadius = SynkTheme.dp(context, 1).toFloat() * 1.1f
    private val glowRadius = SynkTheme.dp(context, 72).toFloat()

    private var activeTouch = false
    private var outOfBounds = false
    private var touchX = 0f
    private var touchY = 0f

    private var lastX = 0f
    private var lastY = 0f
    private var downTimeMs = 0L
    private var maxPointers = 0
    private var movedDistance = 0f

    private var remX = 0f
    private var remY = 0f

    private var windowStartMs = System.currentTimeMillis()
    private var packetsInWindow = 0

    override fun onSizeChanged(w: Int, h: Int, oldw: Int, oldh: Int) {
        super.onSizeChanged(w, h, oldw, oldh)
        val inset = borderPaint.strokeWidth
        boundsRect.set(inset, inset, w - inset, h - inset)
        clipPath.reset()
        clipPath.addRoundRect(boundsRect, cornerRadius, cornerRadius, Path.Direction.CW)
    }

    override fun onDraw(canvas: Canvas) {
        super.onDraw(canvas)
        val save = canvas.save()
        canvas.clipPath(clipPath)

        canvas.drawRoundRect(boundsRect, cornerRadius, cornerRadius, fillPaint)

        // Subtle precision micro-dot matrix
        val startX = dotSpacing
        val startY = dotSpacing
        var y = startY
        while (y < height - dotSpacing * 0.6f) {
            var x = startX
            while (x < width - dotSpacing * 0.6f) {
                canvas.drawCircle(x, y, dotRadius, dotPaint)
                x += dotSpacing
            }
            y += dotSpacing
        }

        // Soft radial touch aura clipped cleanly inside the rounded pad boundary
        if (activeTouch && !outOfBounds) {
            glowPaint.shader = RadialGradient(
                touchX,
                touchY,
                glowRadius,
                Color.argb(38, 255, 255, 255),
                Color.TRANSPARENT,
                Shader.TileMode.CLAMP,
            )
            canvas.drawCircle(touchX, touchY, glowRadius, glowPaint)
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

        canvas.restoreToCount(save)
        canvas.drawRoundRect(boundsRect, cornerRadius, cornerRadius, borderPaint)
    }

    override fun onTouchEvent(event: MotionEvent): Boolean {
        when (event.actionMasked) {
            MotionEvent.ACTION_DOWN -> {
                if (!isInsideBounds(event.x, event.y)) {
                    activeTouch = false
                    outOfBounds = true
                    return false
                }
                activeTouch = true
                outOfBounds = false
                touchX = event.x
                touchY = event.y
                lastX = event.x
                lastY = event.y
                downTimeMs = event.eventTime
                maxPointers = 1
                movedDistance = 0f
                remX = 0f
                remY = 0f
                parent?.requestDisallowInterceptTouchEvent(true)
                invalidate()
                return true
            }

            MotionEvent.ACTION_POINTER_DOWN -> {
                if (!isInsideBounds(event.x, event.y)) return true
                if (event.pointerCount > maxPointers) {
                    maxPointers = event.pointerCount
                }
                lastX = event.x
                lastY = event.y
                return true
            }

            MotionEvent.ACTION_MOVE -> {
                if (event.pointerCount >= 2) {
                    if (!isInsideBounds(event.x, event.y)) {
                        outOfBounds = true
                        remX = 0f
                        remY = 0f
                        invalidate()
                        return true
                    }
                    if (outOfBounds) {
                        outOfBounds = false
                        lastX = event.x
                        lastY = event.y
                        return true
                    }
                    val dy = event.y - lastY
                    val dx = event.x - lastX
                    lastX = event.x
                    lastY = event.y
                    touchX = event.x
                    touchY = event.y
                    movedDistance += abs(dx) + abs(dy)

                    val scrollY = (dy * 3.2f).roundToInt().coerceIn(-3000, 3000).toShort()
                    val scrollX = (-dx * 2.5f).roundToInt().coerceIn(-3000, 3000).toShort()
                    if (scrollX.toInt() != 0 || scrollY.toInt() != 0) {
                        emitUdp(0, 0, scrollX, scrollY)
                    }
                    invalidate()
                    return true
                }

                // Unpack ALL batched historical samples while strictly enforcing trackpad boundaries.
                val historySize = event.historySize
                for (h in 0 until historySize) {
                    processMoveSample(event.getHistoricalX(0, h), event.getHistoricalY(0, h))
                }
                processMoveSample(event.x, event.y)
                invalidate()
                return true
            }

            MotionEvent.ACTION_UP, MotionEvent.ACTION_CANCEL -> {
                val wasInside = !outOfBounds && isInsideBounds(event.x, event.y)
                activeTouch = false
                outOfBounds = false
                val duration = event.eventTime - downTimeMs
                if (event.actionMasked == MotionEvent.ACTION_UP && wasInside && duration < 220L && movedDistance < 24f) {
                    performHapticFeedback(HapticFeedbackConstants.CLOCK_TICK)
                    if (maxPointers >= 2) {
                        SynkNative.sendMouseButton(SynkNative.BTN_RIGHT_DOWN)
                        SynkNative.sendMouseButton(SynkNative.BTN_RIGHT_UP)
                    } else {
                        SynkNative.sendMouseButton(SynkNative.BTN_LEFT_DOWN)
                        SynkNative.sendMouseButton(SynkNative.BTN_LEFT_UP)
                    }
                }
                invalidate()
                performClick()
                return true
            }
        }
        return super.onTouchEvent(event)
    }

    override fun performClick(): Boolean = super.performClick()

    private fun isInsideBounds(x: Float, y: Float): Boolean {
        return x >= boundsRect.left &&
            x <= boundsRect.right &&
            y >= boundsRect.top &&
            y <= boundsRect.bottom
    }

    private fun processMoveSample(x: Float, y: Float) {
        if (!isInsideBounds(x, y)) {
            // Immediately cut off pointer movement once touch exits the trackpad boundary.
            outOfBounds = true
            remX = 0f
            remY = 0f
            return
        }

        touchX = x
        touchY = y

        // Re-anchor cleanly if finger re-enters without sending a jump delta.
        if (outOfBounds) {
            outOfBounds = false
            lastX = x
            lastY = y
            remX = 0f
            remY = 0f
            return
        }

        val rawDx = (x - lastX) + remX
        val rawDy = (y - lastY) + remY
        lastX = x
        lastY = y

        val ix = rawDx.toInt()
        val iy = rawDy.toInt()
        remX = rawDx - ix
        remY = rawDy - iy
        movedDistance += abs(rawDx) + abs(rawDy)

        if (ix != 0 || iy != 0) {
            emitUdp(
                ix.coerceIn(-4000, 4000).toShort(),
                iy.coerceIn(-4000, 4000).toShort(),
                0,
                0,
            )
        }
    }

    private fun emitUdp(dx: Short, dy: Short, scrollX: Short, scrollY: Short) {
        if (SynkNative.sendPointerDelta(dx, dy, scrollX, scrollY)) {
            packetsInWindow += 1
        }
        val now = System.currentTimeMillis()
        val elapsed = now - windowStartMs
        if (elapsed >= 500L) {
            val hz = ((packetsInWindow * 1000L) / elapsed).toInt()
            packetsInWindow = 0
            windowStartMs = now
            onTelemetryUpdate?.invoke(hz)
        }
    }
}
