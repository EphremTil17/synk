package aa.synk.ui.views

import aa.synk.HostNotice
import aa.synk.R
import aa.synk.nativebridge.SynkNative
import aa.synk.trackpad.Buttons
import aa.synk.trackpad.MediaKey
import aa.synk.trackpad.MediaKeys
import aa.synk.trackpad.StreamingKeyEditText
import aa.synk.trackpad.TrackpadView
import aa.synk.ui.Toasts
import aa.synk.ui.components.SynkRows
import aa.synk.ui.components.SynkTheme
import android.animation.ValueAnimator
import android.content.Context
import android.graphics.drawable.Drawable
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
import android.widget.TextView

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
    private const val NOTEPAD_TIP = "Text garbled in Notepad? Open Synk on the PC to fix it."
    private const val BANNER_FADE_MS = 180L
    private const val BLOCKED_HINT_TOP_RESERVE_DP = 156f

    /** Top hint reserve in dp: shifts below the taller blocked-input overlay while it is shown. */
    fun hintTopReserveDp(blockedVisible: Boolean): Float =
        if (blockedVisible) BLOCKED_HINT_TOP_RESERVE_DP else TrackpadView.HINT_TOP_RESERVE_DP

    /** What the blocked-input overlay card displays. */
    data class BlockedNotice(val primary: String)

    /** Copy for [notice], or null when nothing is blocking input. */
    fun blockedNotice(notice: HostNotice?): BlockedNotice? {
        if (notice == null || notice.inputBlock == 0) return null
        val block = if (notice.inputBlock in 0..4) notice.inputBlock else HostNotice.UAC_PROMPT
        val primary = when (block) {
            1 -> "Windows is blocking Synk: an administrator window is in front."
            3 -> "Windows is blocking Synk: the PC is locked."
            4 -> "Remote input is turned off in Synk on the PC."
            else -> "Windows is blocking Synk: a UAC prompt is up."
        }
        return BlockedNotice(primary)
    }

    /** What the card says: what blocks input comes before the Notepad tip. Null hides it. */
    fun headerNotice(notice: HostNotice?, notepadTip: Boolean): BlockedNotice? =
        blockedNotice(notice) ?: if (notepadTip) BlockedNotice(NOTEPAD_TIP) else null

    /**
     * The screen's [view], [setConnected] to keep it in step with the link without rebuilding it,
     * [setHostNotice] for the overlay with what the PC says, and [setRows] for the header's media
     * controls and mouse buttons switches.
     */
    class Built(
        val view: View,
        private val pad: TrackpadView,
        private val offlineBanner: View,
        private val blockedBanner: View,
        private val blockedPrimary: TextView,
        private val statusDot: GradientDrawable,
        private val mediaRow: LinearLayout,
        private val clickRow: LinearLayout,
    ) {
        private var bannerShown = offlineBanner.visibility == View.VISIBLE
        private var shownNotice: BlockedNotice? = null
        private var noticeInitialized = false

        fun setRows(media: Boolean, mouse: Boolean) {
            mediaRow.visibility = if (media) View.VISIBLE else View.GONE
            clickRow.visibility = if (mouse) View.VISIBLE else View.GONE
        }

        /** Shows or clears the [headerNotice] at the top of the pad. */
        fun setHostNotice(notice: HostNotice?, notepadTip: Boolean) {
            val card = headerNotice(notice, notepadTip)
            if (noticeInitialized && card == shownNotice) return
            noticeInitialized = true
            shownNotice = card
            pad.setHintTopReserveDp(hintTopReserveDp(card != null))
            if (card == null) {
                blockedBanner.visibility = View.GONE
                return
            }
            blockedPrimary.text = card.primary
            blockedBanner.visibility = View.VISIBLE
        }

        /** The banner fades in and out while the screen is on display; before that (or with animations off) it just takes its state. */
        fun setConnected(connected: Boolean) {
            statusDot.setColor(if (connected) SynkTheme.STATUS_GREEN else SynkTheme.STATUS_IDLE)
            enableRows(connected)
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

        // Without a PC the rows stay where the user put them, greyed and inert.
        private fun enableRows(connected: Boolean) {
            for (i in 0 until mediaRow.childCount) {
                val button = mediaRow.getChildAt(i) as? ImageView ?: continue
                button.isEnabled = connected
                button.setColorFilter(if (connected) button.tag as Int else SynkTheme.DISABLED_INK)
            }
            for (i in 0 until clickRow.childCount) {
                val button = clickRow.getChildAt(i) as ImageView
                if (!connected) button.isPressed = false
                button.isEnabled = connected
                if (connected) button.clearColorFilter() else button.setColorFilter(SynkTheme.DISABLED_INK)
                button.background = (button.tag as Pair<*, *>).let { (on, off) -> (if (connected) on else off) as Drawable }
            }
        }
    }

    fun build(
        ctx: Context,
        connected: Boolean,
        privateKeyboard: Boolean,
        showMedia: Boolean,
        showMouse: Boolean,
        hostNotice: HostNotice?,
        notepadTip: Boolean,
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
        val blockedPrimary = SynkTheme.text(ctx, "", 15f, SynkTheme.fontMedium(ctx), SynkTheme.TEXT_PRIMARY, 1.4f)
        val blockedBanner = LinearLayout(ctx).apply {
            orientation = LinearLayout.HORIZONTAL
            visibility = View.GONE
            accessibilityLiveRegion = View.ACCESSIBILITY_LIVE_REGION_POLITE
            background = SynkTheme.roundedBox(
                fillColor = SynkTheme.BG_BADGE,
                strokeColor = SynkTheme.BORDER_STRONG,
                radiusPx = SynkTheme.dp(ctx, SynkTheme.RADIUS_CARD_DP).toFloat(),
                strokePx = SynkTheme.dp(ctx, 1),
            )
            val vPad = SynkTheme.dp(ctx, 10)
            val hPad = SynkTheme.dp(ctx, 16)
            setPadding(hPad, vPad, hPad, vPad)
            layoutParams = FrameLayout.LayoutParams(
                ViewGroup.LayoutParams.MATCH_PARENT,
                ViewGroup.LayoutParams.WRAP_CONTENT,
                Gravity.TOP,
            ).apply {
                val margin = SynkTheme.dp(ctx, 12)
                setMargins(margin, margin, margin, 0)
            }
            addView(
                ImageView(ctx).apply {
                    setImageResource(R.drawable.ic_shieldalert)
                    setColorFilter(SynkTheme.STATUS_AMBER)
                    importantForAccessibility = View.IMPORTANT_FOR_ACCESSIBILITY_NO
                    val size = SynkTheme.dp(ctx, 20)
                    layoutParams = LinearLayout.LayoutParams(size, size).apply {
                        marginEnd = SynkTheme.dp(ctx, 12)
                    }
                },
            )
            addView(
                LinearLayout(ctx).apply {
                    orientation = LinearLayout.VERTICAL
                    layoutParams = LinearLayout.LayoutParams(0, ViewGroup.LayoutParams.WRAP_CONTENT, 1f)
                    addView(blockedPrimary)
                },
            )
        }

        val padArea = FrameLayout(ctx).apply {
            layoutParams = LinearLayout.LayoutParams(ViewGroup.LayoutParams.MATCH_PARENT, 0, 1f)
        }
        padArea.addView(pad)
        padArea.addView(offlineBanner)
        padArea.addView(blockedBanner)
        col.addView(padArea)

        val mediaRow = mediaRow(ctx)
        col.addView(mediaRow)

        val clickRow = LinearLayout(ctx).apply {
            orientation = LinearLayout.HORIZONTAL
            layoutParams = rowParams(ctx)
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
        keyBar.addView(keyButton(ctx, R.drawable.ic_x, "Clear text") { keyInput.clear() })
        keyBar.addView(keyButton(ctx, R.drawable.ic_enter, "Enter") { keyInput.sendEnter() })

        keyBar.layoutParams = rowParams(ctx)
        col.addView(keyBar)
        return Built(col, pad, offlineBanner, blockedBanner, blockedPrimary, statusDot, mediaRow, clickRow).also {
            it.setRows(showMedia, showMouse)
            it.setConnected(connected)
            it.setHostNotice(if (connected) hostNotice else null, connected && notepadTip)
        }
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

    private fun rowParams(ctx: Context) = LinearLayout.LayoutParams(ViewGroup.LayoutParams.MATCH_PARENT, ViewGroup.LayoutParams.WRAP_CONTENT).apply {
        topMargin = SynkTheme.dp(ctx, 8)
    }

    // Previous, play/pause and next, a divider, then the three volume keys; each button's tag is its tint when enabled.
    private fun mediaRow(ctx: Context): LinearLayout {
        val row = LinearLayout(ctx).apply {
            orientation = LinearLayout.HORIZONTAL
            gravity = Gravity.CENTER_VERTICAL
            val side = SynkTheme.dp(ctx, 4)
            setPadding(side, 0, side, 0)
            background = SynkTheme.roundedBox(
                fillColor = SynkTheme.BG_SURFACE,
                strokeColor = SynkTheme.BORDER_HAIRLINE,
                radiusPx = SynkTheme.dp(ctx, SynkTheme.RADIUS_CARD_DP).toFloat(),
                strokePx = SynkTheme.dp(ctx, 1),
            )
            layoutParams = rowParams(ctx)
        }
        val keys = listOf(
            MediaKey.PREVIOUS to R.drawable.ic_media_prev,
            MediaKey.PLAY_PAUSE to R.drawable.ic_media_playpause,
            MediaKey.NEXT to R.drawable.ic_media_next,
            MediaKey.VOLUME_DOWN to R.drawable.ic_media_voldown,
            MediaKey.MUTE to R.drawable.ic_media_mute,
            MediaKey.VOLUME_UP to R.drawable.ic_media_volup,
        )
        keys.forEachIndexed { i, (key, icon) ->
            if (i == 3) {
                row.addView(
                    View(ctx).apply {
                        setBackgroundColor(SynkTheme.BORDER_SUBTLE)
                        layoutParams = LinearLayout.LayoutParams(SynkTheme.dp(ctx, 1), SynkTheme.dp(ctx, 20))
                    },
                )
            }
            row.addView(
                ImageView(ctx).apply {
                    setImageResource(icon)
                    contentDescription = key.label
                    scaleType = ImageView.ScaleType.CENTER
                    tag = if (key == MediaKey.PLAY_PAUSE) SynkTheme.TEXT_PRIMARY else SynkTheme.TEXT_SECONDARY
                    layoutParams = LinearLayout.LayoutParams(0, SynkTheme.dp(ctx, SynkRows.TOUCH_TARGET_DP), 1f)
                    isClickable = true
                    isFocusable = true
                    setOnClickListener { if (!MediaKeys.send(key).complete) Toasts.show(ctx, "Not sent") }
                    SynkTheme.attachPressFeedback(this)
                },
            )
        }
        return row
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
            // Its tile when enabled, and the greyed one shown without a PC.
            tag = background to SynkTheme.inset(
                ctx,
                SynkTheme.roundedBox(
                    fillColor = SynkTheme.BG_SURFACE,
                    strokeColor = SynkTheme.BORDER_HAIRLINE,
                    radiusPx = SynkTheme.dp(ctx, SynkTheme.RADIUS_CONTROL_DP).toFloat(),
                    strokePx = SynkTheme.dp(ctx, 1),
                ),
                0,
                TILE_INSET_DP,
            )
        }
    }
}
