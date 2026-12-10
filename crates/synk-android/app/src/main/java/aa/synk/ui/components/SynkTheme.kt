package aa.synk.ui.components

import aa.synk.R
import android.annotation.SuppressLint
import android.content.Context
import android.graphics.Color
import android.graphics.Typeface
import android.graphics.drawable.GradientDrawable
import android.view.MotionEvent
import android.view.View

/**
 * Unified WhisperDoc-inspired design tokens and bundled `Outfit` typography for Android.
 */
object SynkTheme {
    val BG_CANVAS = Color.parseColor("#0A0A0A")
    val BG_SURFACE = Color.parseColor("#111111")
    val BG_BADGE = Color.parseColor("#181818")
    val BORDER_HAIRLINE = Color.parseColor("#1C1C1C")
    val BORDER_SUBTLE = Color.parseColor("#262626")

    val TEXT_PRIMARY = Color.parseColor("#F5F5F5")
    val TEXT_SECONDARY = Color.parseColor("#8A8A8A")
    val TEXT_MUTED = Color.parseColor("#5C5C5C")

    val ACCENT_WHITE = Color.parseColor("#FFFFFF")
    val ACCENT_DARK = Color.parseColor("#0A0A0A")
    val STATUS_GREEN = Color.parseColor("#34D399")
    val STATUS_IDLE = Color.parseColor("#525252")

    private var regular: Typeface? = null
    private var medium: Typeface? = null
    private var semiBold: Typeface? = null
    private var bold: Typeface? = null

    fun fontRegular(ctx: Context): Typeface =
        regular ?: ctx.resources.getFont(R.font.outfit_regular)
            .also { regular = it }

    fun fontMedium(ctx: Context): Typeface =
        medium ?: ctx.resources.getFont(R.font.outfit_medium)
            .also { medium = it }

    fun fontSemiBold(ctx: Context): Typeface =
        semiBold ?: ctx.resources.getFont(R.font.outfit_semibold)
            .also { semiBold = it }

    fun fontBold(ctx: Context): Typeface =
        bold ?: ctx.resources.getFont(R.font.outfit_bold)
            .also { bold = it }

    fun dp(ctx: Context, value: Int): Int =
        (value * ctx.resources.displayMetrics.density).toInt()

    fun roundedBox(
        fillColor: Int,
        strokeColor: Int = Color.TRANSPARENT,
        radiusPx: Float,
        strokePx: Int = 2,
    ): GradientDrawable {
        return GradientDrawable().apply {
            setColor(fillColor)
            if (strokeColor != Color.TRANSPARENT) {
                setStroke(strokePx, strokeColor)
            }
            cornerRadius = radiusPx
        }
    }

    /** Subtle tactile press scale micro-animation matching our Windows UI feel. */
    fun animatePress(view: View, pressed: Boolean) {
        if (pressed) {
            view.animate().scaleX(0.97f).scaleY(0.97f).setDuration(90).start()
        } else {
            view.animate().scaleX(1f).scaleY(1f).setDuration(140).start()
        }
    }

    @SuppressLint("ClickableViewAccessibility")
    fun attachPressFeedback(view: View) {
        view.setOnTouchListener { v, event ->
            when (event.actionMasked) {
                MotionEvent.ACTION_DOWN -> animatePress(v, true)
                MotionEvent.ACTION_UP, MotionEvent.ACTION_CANCEL -> animatePress(v, false)
            }
            false
        }
    }
}
