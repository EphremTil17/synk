package aa.synk.ui.components

import aa.synk.R
import aa.synk.ui.Part
import aa.synk.ui.Readout
import android.annotation.SuppressLint
import android.content.Context
import android.graphics.Color
import android.graphics.Typeface
import android.graphics.drawable.Drawable
import android.graphics.drawable.GradientDrawable
import android.graphics.drawable.InsetDrawable
import android.text.SpannableStringBuilder
import android.text.Spanned
import android.text.style.ScaleXSpan
import android.text.style.TypefaceSpan
import android.util.TypedValue
import android.view.Gravity
import android.view.MotionEvent
import android.view.View
import android.widget.ImageView
import android.widget.TextView
import androidx.core.graphics.toColorInt

/**
 * Design tokens and the bundled type: `Outfit` for words, `JetBrains Mono` for live and measured numbers.
 */
object SynkTheme {
    val BG_CANVAS = Color.parseColor("#0A0A0A")
    val BG_SURFACE = Color.parseColor("#111111")
    val BG_BADGE = Color.parseColor("#181818")
    val BORDER_HAIRLINE = Color.parseColor("#1C1C1C")
    val BORDER_SUBTLE = Color.parseColor("#262626")

    val TEXT_PRIMARY = Color.parseColor("#F5F5F5")
    val TEXT_SECONDARY = Color.parseColor("#8A8A8A")

    // 5.0:1 on the canvas, 4.5:1 on the badge fill: the lowest grey that still reads as text.
    val TEXT_MUTED = Color.parseColor("#808080")

    val ACCENT_WHITE = Color.parseColor("#FFFFFF")
    val ACCENT_DARK = Color.parseColor("#0A0A0A")
    val STATUS_GREEN = Color.parseColor("#34D399")
    val STATUS_IDLE = Color.parseColor("#525252")

    /** A control that cannot be used now (no PC connected): its tile and its icon. */
    val DISABLED_TILE = "#1C1C1C".toColorInt()
    val DISABLED_INK = "#4D4D4D".toColorInt()

    // 7.2:1 on the canvas: failure reasons.
    val TEXT_DANGER = Color.parseColor("#F87171")

    val BORDER_STRONG = "#3A3A3A".toColorInt()
    val STATUS_AMBER = "#F5A524".toColorInt()

    /** Gap between the screen's edges and its content, the same on the left and the right. */
    const val SCREEN_PAD_DP = 20

    /** Corner radius of buttons, inputs, the glide pill and anything else that sits inside a container. */
    const val RADIUS_CONTROL_DP = 12

    /** Corner radius of cards, bars and dialogs; a container padded by 4 dp around a control, so the corners nest. */
    const val RADIUS_CARD_DP = 16

    private const val NEW_DOT_DP = 10

    private var medium: Typeface? = null
    private var semiBold: Typeface? = null
    private var bold: Typeface? = null
    private var mono: Typeface? = null

    fun fontMedium(ctx: Context): Typeface =
        medium ?: ctx.resources.getFont(R.font.outfit_medium)
            .also { medium = it }

    fun fontSemiBold(ctx: Context): Typeface =
        semiBold ?: ctx.resources.getFont(R.font.outfit_semibold)
            .also { semiBold = it }

    fun fontBold(ctx: Context): Typeface =
        bold ?: ctx.resources.getFont(R.font.outfit_bold)
            .also { bold = it }

    fun fontMono(ctx: Context): Typeface =
        mono ?: ctx.resources.getFont(R.font.jetbrains_mono_medium)
            .also { mono = it }

    /** [parts] as styled text: numbers in JetBrains Mono, words in the view's own Outfit, and wider spaces where they meet and around a separator. */
    fun readout(ctx: Context, parts: List<Part>): CharSequence {
        val out = SpannableStringBuilder()
        for (part in parts) {
            val start = out.length
            out.append(part.text)
            if (part.mono) out.setSpan(TypefaceSpan(fontMono(ctx)), start, out.length, Spanned.SPAN_EXCLUSIVE_EXCLUSIVE)
        }
        for (i in Readout.widenedSpaces(parts)) {
            out.setSpan(ScaleXSpan(Readout.NUMBER_SPACE_SCALE), i, i + 1, Spanned.SPAN_EXCLUSIVE_EXCLUSIVE)
        }
        return out
    }

    fun dp(ctx: Context, value: Int): Int =
        (value * ctx.resources.displayMetrics.density).toInt()

    /** [value] sp in px, so text-related sizes follow the user's font scale. */
    fun sp(ctx: Context, value: Float): Float =
        TypedValue.applyDimension(TypedValue.COMPLEX_UNIT_SP, value, ctx.resources.displayMetrics)

    /** A text view in one of the app's type styles; [lineRatio] is the line height over the font size. */
    fun text(ctx: Context, text: CharSequence, sizeSp: Float, typeface: Typeface, color: Int, lineRatio: Float): TextView =
        TextView(ctx).apply {
            this.text = text
            textSize = sizeSp
            this.typeface = typeface
            setTextColor(color)
            lineHeight = (sp(ctx, sizeSp) * lineRatio).toInt()
        }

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

    /** [drawable] drawn smaller by the given insets, so its view keeps a larger touch area than the tile shows. */
    fun inset(ctx: Context, drawable: Drawable, horizontalDp: Int, verticalDp: Int): InsetDrawable =
        InsetDrawable(drawable, dp(ctx, horizontalDp), dp(ctx, verticalDp), dp(ctx, horizontalDp), dp(ctx, verticalDp))

    /** Puts the green "new" dot on [icon]'s top corner, or takes it away. */
    fun setNewDot(icon: ImageView, shown: Boolean) {
        if (shown == (icon.foreground != null)) return
        icon.foregroundGravity = Gravity.TOP or Gravity.END
        icon.foreground = if (!shown) {
            null
        } else {
            GradientDrawable().apply {
                shape = GradientDrawable.OVAL
                setSize(dp(icon.context, NEW_DOT_DP), dp(icon.context, NEW_DOT_DP))
                setColor(STATUS_GREEN)
                // A rim in the page's colour keeps the dot apart from the icon's own lines.
                setStroke(dp(icon.context, 1) * 3 / 2, BG_CANVAS)
            }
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
