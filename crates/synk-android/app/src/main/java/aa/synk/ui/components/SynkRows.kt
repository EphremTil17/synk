package aa.synk.ui.components

import aa.synk.R
import android.annotation.SuppressLint
import android.content.Context
import android.graphics.Typeface
import android.graphics.drawable.Drawable
import android.view.Gravity
import android.view.HapticFeedbackConstants
import android.view.MotionEvent
import android.view.View
import android.view.ViewGroup
import android.widget.ImageView
import android.widget.LinearLayout
import android.widget.TextView

/**
 * Rows, buttons, badges and cards shared across all Android screens. Rows carry no dividers: a
 * group is told apart by its section label and the row height alone.
 */
object SynkRows {

    private const val BODY_LINE = 1.4f
    private const val TITLE_LINE = 1.2f
    private const val ONE_LINE_ROW_DP = 56
    private const val TWO_LINE_ROW_DP = 68
    const val TOUCH_TARGET_DP = 48

    /** The label above a group. A first label sits at the top of its screen; any other opens a 28 dp gap. */
    fun sectionLabel(ctx: Context, title: String, first: Boolean = false): TextView {
        return SynkTheme.text(ctx, title, 13f, SynkTheme.fontSemiBold(ctx), SynkTheme.TEXT_SECONDARY, BODY_LINE).apply {
            setPadding(0, if (first) 0 else SynkTheme.dp(ctx, 28), 0, SynkTheme.dp(ctx, 8))
        }
    }

    fun surfaceCard(ctx: Context): LinearLayout {
        return LinearLayout(ctx).apply {
            orientation = LinearLayout.VERTICAL
            val p = SynkTheme.dp(ctx, 16)
            setPadding(p, p, p, p)
            background = SynkTheme.roundedBox(
                fillColor = SynkTheme.BG_SURFACE,
                strokeColor = SynkTheme.BORDER_HAIRLINE,
                radiusPx = SynkTheme.dp(ctx, SynkTheme.RADIUS_CARD_DP).toFloat(),
                strokePx = SynkTheme.dp(ctx, 1),
            )
            layoutParams = LinearLayout.LayoutParams(
                ViewGroup.LayoutParams.MATCH_PARENT,
                ViewGroup.LayoutParams.WRAP_CONTENT,
            )
        }
    }

    /** A title and an optional subtitle, stacked; it takes the width the row's other views leave. */
    fun textStack(
        ctx: Context,
        title: String,
        subtitle: CharSequence,
        titleColor: Int = SynkTheme.TEXT_PRIMARY,
    ): LinearLayout {
        return LinearLayout(ctx).apply {
            orientation = LinearLayout.VERTICAL
            layoutParams = LinearLayout.LayoutParams(0, ViewGroup.LayoutParams.WRAP_CONTENT, 1f).apply {
                marginEnd = SynkTheme.dp(ctx, 12)
            }
            addView(SynkTheme.text(ctx, title, 16f, SynkTheme.fontMedium(ctx), titleColor, TITLE_LINE))
            if (subtitle.isNotEmpty()) {
                addView(
                    SynkTheme.text(ctx, subtitle, 14f, SynkTheme.fontMedium(ctx), SynkTheme.TEXT_SECONDARY, BODY_LINE).apply {
                        setPadding(0, SynkTheme.dp(ctx, 2), 0, 0)
                    },
                )
            }
        }
    }

    /** An icon, a [textStack] and an optional [trailing] control, at least 56 dp tall (68 dp with a subtitle). */
    fun row(
        ctx: Context,
        iconRes: Int,
        title: String,
        subtitle: CharSequence,
        trailing: View? = null,
        iconTint: Int? = null,
        titleColor: Int = SynkTheme.TEXT_PRIMARY,
    ): LinearLayout {
        return LinearLayout(ctx).apply {
            orientation = LinearLayout.HORIZONTAL
            gravity = Gravity.CENTER_VERTICAL
            minimumHeight = SynkTheme.dp(ctx, if (subtitle.isEmpty()) ONE_LINE_ROW_DP else TWO_LINE_ROW_DP)
            setPadding(0, SynkTheme.dp(ctx, 8), 0, SynkTheme.dp(ctx, 8))
            layoutParams = LinearLayout.LayoutParams(
                ViewGroup.LayoutParams.MATCH_PARENT,
                ViewGroup.LayoutParams.WRAP_CONTENT,
            )
            addView(
                ImageView(ctx).apply {
                    setImageResource(iconRes)
                    if (iconTint != null) setColorFilter(iconTint)
                    importantForAccessibility = View.IMPORTANT_FOR_ACCESSIBILITY_NO
                    layoutParams = LinearLayout.LayoutParams(SynkTheme.dp(ctx, 22), SynkTheme.dp(ctx, 22)).apply {
                        marginEnd = SynkTheme.dp(ctx, 16)
                    }
                },
            )
            addView(textStack(ctx, title, subtitle, titleColor))
            if (trailing != null) addView(trailing)
        }
    }

    fun toggleRow(
        ctx: Context,
        iconRes: Int,
        title: String,
        subtitle: String,
        checked: Boolean,
        onToggle: (Boolean) -> Unit,
    ): LinearLayout {
        // The whole row is the target: the switch alone is only 26dp tall.
        val toggle = SynkToggle(ctx, checked, onToggle).apply { contentDescription = title }
        return row(ctx, iconRes, title, subtitle, toggle).apply {
            isClickable = true
            isFocusable = true
            importantForAccessibility = View.IMPORTANT_FOR_ACCESSIBILITY_NO
            setOnClickListener { toggle.performClick() }
            SynkTheme.attachPressFeedback(this)
        }
    }

    fun navRow(
        ctx: Context,
        iconRes: Int,
        title: String,
        subtitle: String,
        onClick: () -> Unit,
    ): LinearLayout {
        val chevron = ImageView(ctx).apply {
            setImageResource(R.drawable.ic_chevron_right)
            importantForAccessibility = View.IMPORTANT_FOR_ACCESSIBILITY_NO
            layoutParams = LinearLayout.LayoutParams(SynkTheme.dp(ctx, 22), SynkTheme.dp(ctx, 22))
        }
        return row(ctx, iconRes, title, subtitle, chevron).apply {
            isClickable = true
            isFocusable = true
            setOnClickListener { onClick() }
            SynkTheme.attachPressFeedback(this)
        }
    }

    /** The one pill style: status text, and live figures kept steady by tabular digits. */
    fun badgePill(ctx: Context, label: String): TextView {
        return SynkTheme.text(ctx, label, 13f, SynkTheme.fontMedium(ctx), SynkTheme.TEXT_PRIMARY, BODY_LINE).apply {
            // Tabular figures keep a pill with live digits (latency) from jittering.
            fontFeatureSettings = "tnum"
            gravity = Gravity.CENTER
            minHeight = SynkTheme.dp(ctx, 28)
            setPadding(SynkTheme.dp(ctx, 12), 0, SynkTheme.dp(ctx, 12), 0)
            background = SynkTheme.roundedBox(
                fillColor = SynkTheme.BG_BADGE,
                strokeColor = SynkTheme.BORDER_SUBTLE,
                radiusPx = SynkTheme.dp(ctx, 8).toFloat(),
                strokePx = SynkTheme.dp(ctx, 1),
            )
            layoutParams = LinearLayout.LayoutParams(
                ViewGroup.LayoutParams.WRAP_CONTENT,
                ViewGroup.LayoutParams.WRAP_CONTENT,
            )
        }
    }

    fun primaryButton(ctx: Context, label: String, onClick: () -> Unit): TextView {
        val fill = SynkTheme.roundedBox(
            fillColor = SynkTheme.ACCENT_WHITE,
            radiusPx = SynkTheme.dp(ctx, SynkTheme.RADIUS_CONTROL_DP).toFloat(),
        )
        return button(ctx, label, SynkTheme.fontSemiBold(ctx), SynkTheme.ACCENT_DARK, fill, onClick)
    }

    /** A tile drawn [tileInsetDp] short at the top and bottom, which keeps its 48 dp touch height. */
    fun secondaryButton(ctx: Context, label: String, tileInsetDp: Int = 0, onClick: () -> Unit): TextView =
        button(ctx, label, SynkTheme.fontMedium(ctx), SynkTheme.TEXT_PRIMARY, secondaryTile(ctx, tileInsetDp), onClick)

    /**
     * An icon button that presses on touch-down and releases on touch-up or cancel (so it can be
     * held), with a haptic tick on press. The caller sets its size.
     */
    @SuppressLint("ClickableViewAccessibility")
    fun holdButton(
        ctx: Context,
        iconRes: Int,
        description: String,
        tileInsetDp: Int,
        onPress: () -> Unit,
        onRelease: () -> Unit,
    ): ImageView {
        return ImageView(ctx).apply {
            setImageResource(iconRes)
            contentDescription = description
            scaleType = ImageView.ScaleType.CENTER
            background = secondaryTile(ctx, tileInsetDp)
            isClickable = true
            isFocusable = true
            setOnTouchListener { v, event ->
                when (event.actionMasked) {
                    MotionEvent.ACTION_DOWN -> {
                        v.isPressed = true
                        SynkTheme.animatePress(v, true)
                        onPress()
                        v.performHapticFeedback(HapticFeedbackConstants.CLOCK_TICK)
                    }
                    MotionEvent.ACTION_UP, MotionEvent.ACTION_CANCEL -> {
                        v.isPressed = false
                        SynkTheme.animatePress(v, false)
                        onRelease()
                        if (event.actionMasked == MotionEvent.ACTION_UP) v.performClick()
                    }
                }
                true
            }
        }
    }

    private fun secondaryTile(ctx: Context, tileInsetDp: Int): Drawable =
        SynkTheme.inset(
            ctx,
            SynkTheme.roundedBox(
                fillColor = SynkTheme.BG_BADGE,
                strokeColor = SynkTheme.BORDER_SUBTLE,
                radiusPx = SynkTheme.dp(ctx, SynkTheme.RADIUS_CONTROL_DP).toFloat(),
                strokePx = SynkTheme.dp(ctx, 1),
            ),
            horizontalDp = 0,
            verticalDp = tileInsetDp,
        )

    private fun button(
        ctx: Context,
        label: String,
        typeface: Typeface,
        color: Int,
        tile: Drawable,
        onClick: () -> Unit,
    ): TextView {
        return SynkTheme.text(ctx, label, 16f, typeface, color, TITLE_LINE).apply {
            // Before the padding: a background replaces the view's padding with its own.
            background = tile
            maxLines = 1
            gravity = Gravity.CENTER
            minHeight = SynkTheme.dp(ctx, TOUCH_TARGET_DP)
            setPadding(SynkTheme.dp(ctx, 20), 0, SynkTheme.dp(ctx, 20), 0)
            isClickable = true
            isFocusable = true
            setOnClickListener { onClick() }
            SynkTheme.attachPressFeedback(this)
        }
    }
}
