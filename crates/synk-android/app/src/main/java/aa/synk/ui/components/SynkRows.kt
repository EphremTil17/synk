package aa.synk.ui.components

import aa.synk.R
import android.annotation.SuppressLint
import android.content.Context
import android.graphics.Typeface
import android.view.Gravity
import android.view.HapticFeedbackConstants
import android.view.MotionEvent
import android.view.View
import android.view.ViewGroup
import android.widget.ImageView
import android.widget.LinearLayout
import android.widget.TextView

/**
 * Reusable WhisperDoc-style list rows, buttons, badges, and cards shared across all Android screens.
 */
object SynkRows {

    fun sectionLabel(ctx: Context, title: String): TextView {
        return TextView(ctx).apply {
            text = title
            textSize = 13f
            typeface = SynkTheme.fontMedium(ctx)
            setTextColor(SynkTheme.TEXT_SECONDARY)
            setPadding(0, SynkTheme.dp(ctx, 16), 0, SynkTheme.dp(ctx, 8))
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
                radiusPx = SynkTheme.dp(ctx, 14).toFloat(),
                strokePx = SynkTheme.dp(ctx, 1),
            )
            layoutParams = LinearLayout.LayoutParams(
                ViewGroup.LayoutParams.MATCH_PARENT,
                ViewGroup.LayoutParams.WRAP_CONTENT,
            ).apply {
                bottomMargin = SynkTheme.dp(ctx, 12)
            }
        }
    }

    fun hairlineDivider(ctx: Context): View {
        return View(ctx).apply {
            setBackgroundColor(SynkTheme.BORDER_HAIRLINE)
            layoutParams = LinearLayout.LayoutParams(
                ViewGroup.LayoutParams.MATCH_PARENT,
                SynkTheme.dp(ctx, 1),
            )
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
        val row = baseRowContainer(ctx)
        row.addView(rowIcon(ctx, iconRes))
        row.addView(rowTextStack(ctx, title, subtitle))
        row.addView(SynkToggle(ctx, checked, onToggle))
        return row
    }

    fun navRow(
        ctx: Context,
        iconRes: Int,
        title: String,
        subtitle: String,
        badge: String? = null,
        onClick: () -> Unit,
    ): LinearLayout {
        val row = baseRowContainer(ctx).apply {
            isClickable = true
            isFocusable = true
            setOnClickListener { onClick() }
        }
        SynkTheme.attachPressFeedback(row)
        row.addView(rowIcon(ctx, iconRes))
        row.addView(rowTextStack(ctx, title, subtitle))
        if (!badge.isNullOrEmpty()) {
            row.addView(monoPill(ctx, badge).apply {
                (layoutParams as? LinearLayout.LayoutParams)?.marginEnd = SynkTheme.dp(ctx, 8)
            })
        }
        row.addView(ImageView(ctx).apply {
            setImageResource(R.drawable.ic_chevron_right)
            layoutParams = LinearLayout.LayoutParams(SynkTheme.dp(ctx, 18), SynkTheme.dp(ctx, 18))
        })
        return row
    }

    fun monoPill(ctx: Context, label: String): TextView {
        return TextView(ctx).apply {
            text = label
            textSize = 11.5f
            typeface = Typeface.MONOSPACE
            setTextColor(SynkTheme.TEXT_PRIMARY)
            setPadding(
                SynkTheme.dp(ctx, 10),
                SynkTheme.dp(ctx, 5),
                SynkTheme.dp(ctx, 10),
                SynkTheme.dp(ctx, 5),
            )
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
        return TextView(ctx).apply {
            text = label
            textSize = 13.5f
            typeface = SynkTheme.fontSemiBold(ctx)
            gravity = Gravity.CENTER
            setTextColor(SynkTheme.ACCENT_DARK)
            setPadding(
                SynkTheme.dp(ctx, 16),
                SynkTheme.dp(ctx, 11),
                SynkTheme.dp(ctx, 16),
                SynkTheme.dp(ctx, 11),
            )
            background = SynkTheme.roundedBox(
                fillColor = SynkTheme.ACCENT_WHITE,
                radiusPx = SynkTheme.dp(ctx, 10).toFloat(),
            )
            isClickable = true
            isFocusable = true
            setOnClickListener { onClick() }
            SynkTheme.attachPressFeedback(this)
        }
    }

    fun secondaryButton(ctx: Context, label: String, onClick: () -> Unit): TextView {
        return TextView(ctx).apply {
            text = label
            textSize = 13.5f
            typeface = SynkTheme.fontMedium(ctx)
            gravity = Gravity.CENTER
            setTextColor(SynkTheme.TEXT_PRIMARY)
            setPadding(
                SynkTheme.dp(ctx, 16),
                SynkTheme.dp(ctx, 11),
                SynkTheme.dp(ctx, 16),
                SynkTheme.dp(ctx, 11),
            )
            background = SynkTheme.roundedBox(
                fillColor = SynkTheme.BG_BADGE,
                strokeColor = SynkTheme.BORDER_SUBTLE,
                radiusPx = SynkTheme.dp(ctx, 10).toFloat(),
                strokePx = SynkTheme.dp(ctx, 1),
            )
            isClickable = true
            isFocusable = true
            setOnClickListener { onClick() }
            SynkTheme.attachPressFeedback(this)
        }
    }

    /**
     * A button that presses on touch-down and releases on touch-up or cancel (so it can be held),
     * with a haptic tick on press.
     */
    @SuppressLint("ClickableViewAccessibility")
    fun holdButton(ctx: Context, label: String, onPress: () -> Unit, onRelease: () -> Unit): TextView {
        return secondaryButton(ctx, label) { }.apply {
            setOnClickListener(null)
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

    private fun baseRowContainer(ctx: Context): LinearLayout {
        return LinearLayout(ctx).apply {
            orientation = LinearLayout.HORIZONTAL
            gravity = Gravity.CENTER_VERTICAL
            setPadding(0, SynkTheme.dp(ctx, 14), 0, SynkTheme.dp(ctx, 14))
            layoutParams = LinearLayout.LayoutParams(
                ViewGroup.LayoutParams.MATCH_PARENT,
                ViewGroup.LayoutParams.WRAP_CONTENT,
            )
        }
    }

    private fun rowIcon(ctx: Context, iconRes: Int): ImageView {
        return ImageView(ctx).apply {
            setImageResource(iconRes)
            layoutParams = LinearLayout.LayoutParams(
                SynkTheme.dp(ctx, 20),
                SynkTheme.dp(ctx, 20),
            ).apply {
                marginEnd = SynkTheme.dp(ctx, 14)
            }
        }
    }

    private fun rowTextStack(ctx: Context, title: String, subtitle: String): LinearLayout {
        return LinearLayout(ctx).apply {
            orientation = LinearLayout.VERTICAL
            layoutParams = LinearLayout.LayoutParams(0, ViewGroup.LayoutParams.WRAP_CONTENT, 1f).apply {
                marginEnd = SynkTheme.dp(ctx, 12)
            }
            addView(TextView(ctx).apply {
                text = title
                textSize = 15.5f
                typeface = SynkTheme.fontSemiBold(ctx)
                setTextColor(SynkTheme.TEXT_PRIMARY)
            })
            if (subtitle.isNotEmpty()) {
                addView(TextView(ctx).apply {
                    text = subtitle
                    textSize = 12.5f
                    typeface = SynkTheme.fontRegular(ctx)
                    setTextColor(SynkTheme.TEXT_SECONDARY)
                    setPadding(0, SynkTheme.dp(ctx, 2), 0, 0)
                })
            }
        }
    }
}
