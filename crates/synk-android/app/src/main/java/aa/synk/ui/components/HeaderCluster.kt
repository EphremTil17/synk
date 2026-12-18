package aa.synk.ui.components

import aa.synk.R
import aa.synk.ui.LinkStatus
import android.content.Context
import android.graphics.Color
import android.graphics.drawable.GradientDrawable
import android.view.Gravity
import android.view.View
import android.view.accessibility.AccessibilityNodeInfo
import android.widget.ImageView
import android.widget.LinearLayout
import android.widget.Switch
import android.widget.TextView

/**
 * The header's one box: the link segment (a dot, a word and a small line; a tap opens Devices)
 * and the two switches for the trackpad page's media controls and mouse buttons. Without a PC the
 * switches are greyed and inert, whatever their saved value.
 */
class HeaderCluster(
    context: Context,
    onOpenDevices: () -> Unit,
    private val onMediaChange: (Boolean) -> Unit,
    private val onMouseChange: (Boolean) -> Unit,
) : LinearLayout(context) {

    private val dot = GradientDrawable().apply { shape = GradientDrawable.OVAL }
    private val title = SynkTheme.text(context, "", 13f, SynkTheme.fontSemiBold(context), SynkTheme.TEXT_PRIMARY, LINE_TITLE)
    private val detail = SynkTheme.text(context, "", 11f, SynkTheme.fontMedium(context), SynkTheme.TEXT_SECONDARY, LINE_DETAIL)
    private val segment = LinearLayout(context)
    private val media = switch(R.drawable.ic_toggle_media, "Media controls") { onMediaChange(it) }
    private val mouse = switch(R.drawable.ic_toggle_mouse, "Mouse buttons") { onMouseChange(it) }

    private var link: LinkStatus? = null
    private var mediaOn = true
    private var mouseOn = true

    init {
        orientation = HORIZONTAL
        gravity = Gravity.CENTER_VERTICAL
        background = SynkTheme.roundedBox(
            fillColor = SynkTheme.BG_SURFACE,
            strokeColor = SynkTheme.BORDER_HAIRLINE,
            radiusPx = SynkTheme.dp(context, RADIUS_DP).toFloat(),
            strokePx = SynkTheme.dp(context, 1),
        )
        segment.apply {
            orientation = HORIZONTAL
            gravity = Gravity.CENTER_VERTICAL
            minimumHeight = SynkTheme.dp(context, TOUCH_DP)
            setPadding(SynkTheme.dp(context, 12), 0, SynkTheme.dp(context, 10), 0)
            isClickable = true
            isFocusable = true
            setOnClickListener { onOpenDevices() }
            SynkTheme.attachPressFeedback(this)
            addView(
                View(context).apply {
                    background = dot
                    val size = SynkTheme.dp(context, DOT_DP)
                    layoutParams = LayoutParams(size, size).apply { marginEnd = SynkTheme.dp(context, 8) }
                },
            )
            addView(
                LinearLayout(context).apply {
                    orientation = VERTICAL
                    importantForAccessibility = IMPORTANT_FOR_ACCESSIBILITY_NO_HIDE_DESCENDANTS
                    minimumWidth = SynkTheme.dp(context, TEXT_MIN_DP)
                    addView(title)
                    addView(detail)
                },
            )
        }
        addView(segment)
        addView(
            View(context).apply {
                setBackgroundColor(SynkTheme.BORDER_SUBTLE)
                layoutParams = LayoutParams(SynkTheme.dp(context, 1), SynkTheme.dp(context, 24))
            },
        )
        addView(media)
        addView(mouse)
    }

    /** Shows [status] and greys the switches out while it is not connected. */
    fun setLink(status: LinkStatus) {
        if (status == link) return
        link = status
        if (status.connected) {
            dot.setColor(SynkTheme.STATUS_GREEN)
            dot.setStroke(0, Color.TRANSPARENT)
        } else {
            dot.setColor(Color.TRANSPARENT)
            dot.setStroke(SynkTheme.dp(context, 1) * 3 / 2, SynkTheme.TEXT_MUTED)
        }
        title.text = status.title
        detail.text = SynkTheme.readout(context, status.detail)
        segment.contentDescription = status.description
        styleSwitches()
    }

    /** The saved choices the switches show while a PC is connected. */
    fun setChoices(mediaShown: Boolean, mouseShown: Boolean) {
        mediaOn = mediaShown
        mouseOn = mouseShown
        styleSwitches()
    }

    private fun styleSwitches() {
        val enabled = link?.connected == true
        style(media, mediaOn, enabled)
        style(mouse, mouseOn, enabled)
    }

    private fun style(view: ImageView, on: Boolean, enabled: Boolean) {
        view.isEnabled = enabled
        view.isSelected = on
        val (fill, ink) = when (SwitchLook.of(on, enabled)) {
            SwitchLook.DISABLED -> SynkTheme.DISABLED_TILE to SynkTheme.DISABLED_INK
            SwitchLook.ON -> SynkTheme.ACCENT_WHITE to SynkTheme.ACCENT_DARK
            SwitchLook.OFF -> Color.TRANSPARENT to SynkTheme.TEXT_SECONDARY
        }
        view.setColorFilter(ink)
        view.background = SynkTheme.inset(
            context,
            SynkTheme.roundedBox(fillColor = fill, radiusPx = SynkTheme.dp(context, TILE_RADIUS_DP).toFloat()),
            TILE_INSET_DP,
            TILE_INSET_DP,
        )
        view.stateDescription = if (on) "On" else "Off"
    }

    private fun switch(icon: Int, label: String, onChange: (Boolean) -> Unit): ImageView = ImageView(context).apply {
        setImageResource(icon)
        contentDescription = label
        scaleType = ImageView.ScaleType.CENTER
        val size = SynkTheme.dp(context, TOUCH_DP)
        layoutParams = LayoutParams(size, size)
        isClickable = true
        isFocusable = true
        setOnClickListener {
            val next = !isSelected
            if (this === media) mediaOn = next else mouseOn = next
            styleSwitches()
            onChange(next)
        }
        SynkTheme.attachPressFeedback(this)
        accessibilityDelegate = object : View.AccessibilityDelegate() {
            override fun onInitializeAccessibilityNodeInfo(host: View, info: AccessibilityNodeInfo) {
                super.onInitializeAccessibilityNodeInfo(host, info)
                info.className = Switch::class.java.name
                info.isCheckable = true
                info.isChecked = host.isSelected
            }
        }
    }

    private companion object {
        const val TOUCH_DP = 44
        const val RADIUS_DP = 14
        const val TILE_RADIUS_DP = 10
        const val TILE_INSET_DP = 4
        const val DOT_DP = 8
        const val TEXT_MIN_DP = 86
        const val LINE_TITLE = 16f / 13f
        const val LINE_DETAIL = 14f / 11f
    }
}

/** How a header switch is drawn: a white tile when on, bare when off, greyed whatever its value without a PC. */
enum class SwitchLook {
    ON,
    OFF,
    DISABLED,
    ;

    companion object {
        fun of(on: Boolean, connected: Boolean): SwitchLook = when {
            !connected -> DISABLED
            on -> ON
            else -> OFF
        }
    }
}
