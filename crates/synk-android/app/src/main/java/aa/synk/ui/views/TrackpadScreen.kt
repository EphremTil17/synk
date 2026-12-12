package aa.synk.ui.views

import aa.synk.R
import aa.synk.nativebridge.SynkNative
import aa.synk.trackpad.Buttons
import aa.synk.trackpad.StreamingKeyEditText
import aa.synk.trackpad.TrackpadView
import aa.synk.ui.Toasts
import aa.synk.ui.components.SynkRows
import aa.synk.ui.components.SynkTheme
import android.animation.ValueAnimator
import android.content.Context
import android.graphics.drawable.GradientDrawable
import android.text.InputType
import android.view.Gravity
import android.view.View
import android.view.ViewGroup
import android.view.accessibility.AccessibilityNodeInfo
import android.view.inputmethod.InputMethodManager
import android.widget.FrameLayout
import android.widget.ImageView
import android.widget.LinearLayout
import android.widget.Switch

/**
 * Full-height precision trackpad, press-and-hold mouse buttons, and a live-streaming keyboard bar.
 * A banner over the top of the pad offers the Devices tab while no PC is connected.
 *
 * The buttons press on touch-down and release on touch-up, so holding one while moving a
 * finger on the pad drags. The typing bar rises flush above the keyboard when focused (via IME
 * window insets in MainActivity) and streams keystrokes, swipe typing, autocorrect and voice
 * dictation automatically, with no Send button.
 */
object TrackpadScreen {

    // Buttons here keep a 48 dp touch height but are drawn shorter, to leave the pad more room: the
    // mouse buttons 4 dp, the tiles inside the 48 dp banner and key bar 8 dp.
    private const val TILE_INSET_DP = 2
    private const val CONTAINED_TILE_INSET_DP = 4
    private const val BANNER_FADE_MS = 180L

    /** The screen's [view], and [setConnected] to keep it in step with the link without rebuilding it. */
    class Built(val view: View, private val offlineBanner: View, private val statusDot: GradientDrawable) {
        private var bannerShown = offlineBanner.visibility == View.VISIBLE

        /** The banner fades in and out while the screen is on display; before that (or with animations off) it just takes its state. */
        fun setConnected(connected: Boolean) {
            statusDot.setColor(if (connected) SynkTheme.STATUS_GREEN else SynkTheme.STATUS_IDLE)
            if (bannerShown == !connected) return
            bannerShown = !connected
            offlineBanner.animate().cancel()
            if (!view.isShown || !ValueAnimator.areAnimatorsEnabled()) {
                offlineBanner.alpha = 1f
                offlineBanner.visibility = if (connected) View.GONE else View.VISIBLE
            } else if (connected) {
                offlineBanner.animate().alpha(0f).setDuration(BANNER_FADE_MS).withEndAction {
                    offlineBanner.visibility = View.GONE
                    offlineBanner.alpha = 1f
                }
            } else {
                offlineBanner.alpha = 0f
                offlineBanner.visibility = View.VISIBLE
                offlineBanner.animate().alpha(1f).setDuration(BANNER_FADE_MS)
            }
        }
    }

    fun build(
        ctx: Context,
        connected: Boolean,
        privateKeyboard: Boolean,
        onPrivateKeyboardChange: (Boolean) -> Unit,
        onOpenDevices: () -> Unit,
    ): Built {
        val col = LinearLayout(ctx).apply {
            orientation = LinearLayout.VERTICAL
            layoutParams = ViewGroup.LayoutParams(
                ViewGroup.LayoutParams.MATCH_PARENT,
                ViewGroup.LayoutParams.MATCH_PARENT,
            )
        }

        // Laid over the top of the pad, so the pad does not shift when the link comes up.
        val offlineBanner = LinearLayout(ctx).apply {
            orientation = LinearLayout.HORIZONTAL
            gravity = Gravity.CENTER_VERTICAL
            isClickable = true
            minimumHeight = SynkTheme.dp(ctx, SynkRows.TOUCH_TARGET_DP)
            background = SynkTheme.roundedBox(
                fillColor = SynkTheme.BG_BADGE,
                strokeColor = SynkTheme.BORDER_HAIRLINE,
                radiusPx = SynkTheme.dp(ctx, SynkTheme.RADIUS_CARD_DP).toFloat(),
                strokePx = SynkTheme.dp(ctx, 1),
            )
            // After the background, which replaces the padding.
            setPadding(SynkTheme.dp(ctx, 16), 0, SynkTheme.dp(ctx, 4), 0)
            layoutParams = FrameLayout.LayoutParams(
                ViewGroup.LayoutParams.MATCH_PARENT,
                ViewGroup.LayoutParams.WRAP_CONTENT,
                Gravity.TOP,
            ).apply {
                val margin = SynkTheme.dp(ctx, 12)
                setMargins(margin, margin, margin, 0)
            }
        }
        offlineBanner.addView(
            // The message takes the width the button leaves and may wrap onto a second line.
            SynkTheme.text(ctx, "Not connected to a PC", 16f, SynkTheme.fontMedium(ctx), SynkTheme.TEXT_PRIMARY, 1.2f).apply {
                maxLines = 2
                setPadding(0, SynkTheme.dp(ctx, 12), SynkTheme.dp(ctx, 12), SynkTheme.dp(ctx, 12))
                layoutParams = LinearLayout.LayoutParams(0, ViewGroup.LayoutParams.WRAP_CONTENT, 1f)
            },
        )
        offlineBanner.addView(SynkRows.secondaryButton(ctx, "Open Devices", CONTAINED_TILE_INSET_DP, onOpenDevices))

        val keyInput = StreamingKeyEditText(ctx).apply {
            hint = "Type or speak"
            setHintTextColor(SynkTheme.TEXT_MUTED)
            setTextColor(SynkTheme.TEXT_PRIMARY)
            textSize = 16f
            typeface = SynkTheme.fontMedium(ctx)
            privateMode = privateKeyboard
            // What is typed here goes to the PC, never to a password manager.
            importantForAutofill = View.IMPORTANT_FOR_AUTOFILL_NO
            inputType = InputType.TYPE_CLASS_TEXT or
                InputType.TYPE_TEXT_FLAG_CAP_SENTENCES or
                InputType.TYPE_TEXT_FLAG_AUTO_CORRECT
            setSingleLine(true)
            background = null
            setPadding(SynkTheme.dp(ctx, 12), SynkTheme.dp(ctx, 12), SynkTheme.dp(ctx, 8), SynkTheme.dp(ctx, 12))
            layoutParams = LinearLayout.LayoutParams(0, ViewGroup.LayoutParams.WRAP_CONTENT, 1f)
        }

        val pad = TrackpadView(ctx).apply {
            layoutParams = FrameLayout.LayoutParams(
                ViewGroup.LayoutParams.MATCH_PARENT,
                ViewGroup.LayoutParams.MATCH_PARENT,
            )
            // The phone is a remote control here: the screen must not sleep while the pad is shown.
            keepScreenOn = true
            // A tap on the pad dismisses the soft keyboard if it is open.
            setOnClickListener {
                if (keyInput.hasFocus()) {
                    keyInput.clearFocus()
                    val imm = ctx.getSystemService(Context.INPUT_METHOD_SERVICE) as? InputMethodManager
                    imm?.hideSoftInputFromWindow(keyInput.windowToken, 0)
                }
            }
        }
        val padArea = FrameLayout(ctx).apply {
            layoutParams = LinearLayout.LayoutParams(ViewGroup.LayoutParams.MATCH_PARENT, 0, 1f)
        }
        padArea.addView(pad)
        padArea.addView(offlineBanner)
        col.addView(padArea)

        val clickRow = LinearLayout(ctx).apply {
            orientation = LinearLayout.HORIZONTAL
            setPadding(0, SynkTheme.dp(ctx, 8), 0, SynkTheme.dp(ctx, 8))
        }
        clickRow.addView(mouseButton(ctx, R.drawable.ic_mouse_left, "Left click", SynkNative.BUTTON_LEFT, endMargin = 8))
        clickRow.addView(mouseButton(ctx, R.drawable.ic_mouse_middle, "Middle click", SynkNative.BUTTON_MIDDLE, endMargin = 8))
        clickRow.addView(mouseButton(ctx, R.drawable.ic_mouse_right, "Right click", SynkNative.BUTTON_RIGHT, endMargin = 0))
        col.addView(clickRow)

        val keyBar = LinearLayout(ctx).apply {
            orientation = LinearLayout.HORIZONTAL
            gravity = Gravity.CENTER_VERTICAL
            setPadding(SynkTheme.dp(ctx, 16), 0, SynkTheme.dp(ctx, 4), 0)
            background = SynkTheme.roundedBox(
                fillColor = SynkTheme.BG_SURFACE,
                strokeColor = SynkTheme.BORDER_HAIRLINE,
                radiusPx = SynkTheme.dp(ctx, SynkTheme.RADIUS_CARD_DP).toFloat(),
                strokePx = SynkTheme.dp(ctx, 1),
            )
        }

        val statusDot = GradientDrawable().apply { shape = GradientDrawable.OVAL }
        keyBar.addView(
            View(ctx).apply {
                val size = SynkTheme.dp(ctx, 7)
                layoutParams = LinearLayout.LayoutParams(size, size)
                background = statusDot
            },
        )
        keyBar.addView(keyInput)
        keyBar.addView(privateToggle(ctx, keyInput, onPrivateKeyboardChange))
        keyBar.addView(keyButton(ctx, R.drawable.ic_backspace, "Backspace") { keyInput.sendBackspace() })
        keyBar.addView(keyButton(ctx, R.drawable.ic_enter, "Enter") { keyInput.sendEnter() })

        col.addView(keyBar)
        return Built(col, offlineBanner, statusDot).also { it.setConnected(connected) }
    }

    // Voice typing needs the keyboard to be allowed to learn, so the keyboard's private mode is
    // opt-in for the session: on, it hides voice typing (Gboard's incognito mode).
    private fun privateToggle(
        ctx: Context,
        keyInput: StreamingKeyEditText,
        onChange: (Boolean) -> Unit,
    ): View {
        lateinit var button: ImageView
        fun style() {
            val on = keyInput.privateMode
            button.stateDescription = if (on) "On" else "Off"
            // Without a tint the icon keeps its own secondary-text colour.
            if (on) button.setColorFilter(SynkTheme.ACCENT_DARK) else button.clearColorFilter()
            val pad = SynkTheme.dp(ctx, 13)
            button.background = if (on) {
                SynkTheme.inset(
                    ctx,
                    SynkTheme.roundedBox(
                        fillColor = SynkTheme.ACCENT_WHITE,
                        radiusPx = SynkTheme.dp(ctx, SynkTheme.RADIUS_CONTROL_DP).toFloat(),
                    ),
                    CONTAINED_TILE_INSET_DP,
                    CONTAINED_TILE_INSET_DP,
                )
            } else {
                null
            }
            // A background replaces the view's padding with its own.
            button.setPadding(pad, pad, pad, pad)
        }
        button = keyButton(ctx, R.drawable.ic_eye_off, "Private keyboard") {
            keyInput.privateMode = !keyInput.privateMode
            onChange(keyInput.privateMode)
            style()
            if (keyInput.privateMode) Toasts.show(ctx, "Private keyboard on: no voice typing")
        }
        button.accessibilityDelegate = object : View.AccessibilityDelegate() {
            override fun onInitializeAccessibilityNodeInfo(host: View, info: AccessibilityNodeInfo) {
                super.onInitializeAccessibilityNodeInfo(host, info)
                info.className = Switch::class.java.name
                info.isCheckable = true
                info.isChecked = keyInput.privateMode
            }
        }
        style()
        return button
    }

    /** A borderless icon button in the key bar. */
    private fun keyButton(ctx: Context, iconRes: Int, description: String, onClick: () -> Unit): ImageView {
        return ImageView(ctx).apply {
            setImageResource(iconRes)
            contentDescription = description
            val pad = SynkTheme.dp(ctx, 13)
            setPadding(pad, pad, pad, pad)
            layoutParams = LinearLayout.LayoutParams(SynkTheme.dp(ctx, SynkRows.TOUCH_TARGET_DP), SynkTheme.dp(ctx, SynkRows.TOUCH_TARGET_DP))
            isClickable = true
            isFocusable = true
            setOnClickListener { onClick() }
            SynkTheme.attachPressFeedback(this)
        }
    }

    private fun mouseButton(ctx: Context, iconRes: Int, description: String, bit: Int, endMargin: Int): View {
        return SynkRows.holdButton(
            ctx,
            iconRes,
            description,
            TILE_INSET_DP,
            onPress = { Buttons.state.press(bit) },
            onRelease = { Buttons.state.release(bit) },
        ).apply {
            layoutParams = LinearLayout.LayoutParams(0, SynkTheme.dp(ctx, SynkRows.TOUCH_TARGET_DP), 1f).apply {
                marginEnd = SynkTheme.dp(ctx, endMargin)
            }
        }
    }
}
