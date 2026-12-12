package aa.synk.ui.views

import aa.synk.ui.Part
import aa.synk.ui.Readout
import aa.synk.ui.components.SynkRows
import aa.synk.ui.components.SynkTheme
import android.content.Context
import android.view.Gravity
import android.view.View
import android.view.ViewGroup
import android.view.accessibility.AccessibilityManager
import android.view.animation.DecelerateInterpolator
import android.widget.LinearLayout

/**
 * A short notice over the bottom of the Files tab, with an optional action (Undo) at its end. It
 * rises in, and fades out by itself after a few seconds (longer when a screen reader needs it), on
 * its action, or when the next notice replaces it.
 */
class NoticeBar(context: Context) : LinearLayout(context) {

    private val message = SynkTheme.text(context, "", 14f, SynkTheme.fontMedium(context), SynkTheme.TEXT_PRIMARY, 1.4f).apply {
        layoutParams = LayoutParams(0, ViewGroup.LayoutParams.WRAP_CONTENT, 1f)
    }
    private val action = SynkTheme.text(context, "", 14f, SynkTheme.fontSemiBold(context), SynkTheme.TEXT_PRIMARY, 1.4f).apply {
        gravity = Gravity.CENTER
        minHeight = dp(SynkRows.TOUCH_TARGET_DP)
        setPadding(dp(16), 0, dp(12), 0)
        isClickable = true
        isFocusable = true
        SynkTheme.attachPressFeedback(this)
    }
    private val hide = Runnable { dismiss() }

    init {
        orientation = HORIZONTAL
        gravity = Gravity.CENTER_VERTICAL
        minimumHeight = dp(SynkRows.TOUCH_TARGET_DP + 8)
        background = SynkTheme.roundedBox(
            fillColor = SynkTheme.BG_BADGE,
            strokeColor = SynkTheme.BORDER_SUBTLE,
            radiusPx = dp(SynkTheme.RADIUS_CONTROL_DP).toFloat(),
            strokePx = dp(1),
        )
        setPadding(dp(16), 0, 0, 0)
        addView(message)
        addView(action)
        visibility = View.GONE
    }

    /** Shows [parts], with [actionLabel] running [onAction] (and closing the notice) when given. */
    fun show(parts: List<Part>, actionLabel: String? = null, onAction: () -> Unit = {}) {
        removeCallbacks(hide)
        message.text = SynkTheme.readout(context, parts)
        action.text = actionLabel.orEmpty()
        action.visibility = if (actionLabel == null) View.GONE else View.VISIBLE
        action.setOnClickListener {
            dismiss()
            onAction()
        }
        animate().cancel()
        visibility = View.VISIBLE
        alpha = 0f
        translationY = dp(RISE_DP).toFloat()
        animate().alpha(1f).translationY(0f).setDuration(IN_MS).setInterpolator(DecelerateInterpolator()).start()
        announceForAccessibility(Readout.plain(parts))
        val flags = AccessibilityManager.FLAG_CONTENT_TEXT or if (actionLabel == null) 0 else AccessibilityManager.FLAG_CONTENT_CONTROLS
        val shown = context.getSystemService(AccessibilityManager::class.java)
            ?.getRecommendedTimeoutMillis(if (actionLabel == null) SHOW_MS else SHOW_WITH_ACTION_MS, flags)
            ?: SHOW_WITH_ACTION_MS
        postDelayed(hide, shown.toLong())
    }

    fun dismiss() {
        removeCallbacks(hide)
        if (visibility != View.VISIBLE) return
        animate().cancel()
        animate().alpha(0f).translationY(dp(RISE_DP / 2).toFloat()).setDuration(OUT_MS).withEndAction { visibility = View.GONE }.start()
    }

    private fun dp(value: Int): Int = SynkTheme.dp(context, value)

    private companion object {
        const val RISE_DP = 16
        const val IN_MS = 200L
        const val OUT_MS = 150L
        const val SHOW_MS = 4_000
        const val SHOW_WITH_ACTION_MS = 6_000
    }
}
