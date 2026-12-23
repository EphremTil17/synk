package aa.synk.ui.views

import aa.synk.R
import aa.synk.files.Category
import aa.synk.files.TransferAction
import aa.synk.files.TransferRow
import aa.synk.files.TransferState
import aa.synk.ui.Part
import aa.synk.ui.components.RowLine
import aa.synk.ui.components.SynkTheme
import android.content.Context
import android.graphics.Canvas
import android.graphics.Color
import android.graphics.ColorFilter
import android.graphics.Paint
import android.graphics.Path
import android.graphics.PixelFormat
import android.graphics.drawable.Drawable
import android.text.TextUtils
import android.view.Gravity
import android.view.View
import android.view.ViewGroup
import android.view.accessibility.AccessibilityNodeInfo
import android.view.animation.OvershootInterpolator
import android.widget.ImageView
import android.widget.LinearLayout
import android.widget.TextView
import aa.synk.ui.views.FilesLayout as L

/**
 * One transfer as one unit: category icon, name (and file count), the actions its state allows,
 * a thin square bar while it runs, and the metadata line. It is built once per transfer and
 * [bind] patches only what changed, so progress never rebuilds the list. While the list selects
 * ([setSelection]), a finished row shows a checkbox in its icon's place, and no actions.
 */
class TransferRowView(
    context: Context,
    private val clock: (Long) -> String,
    private val onAction: (TransferRow, TransferAction) -> Unit,
) : LinearLayout(context) {

    var row: TransferRow? = null
        private set

    private val icon = ImageView(context).apply {
        layoutParams = LayoutParams(dp(L.ICON_DP), dp(L.ICON_DP)).apply { marginEnd = dp(L.ICON_GAP_DP) }
    }
    private val name = oneLine(L.NAME_SP, L.NAME_LINE_RATIO, SynkTheme.TEXT_PRIMARY, TextUtils.TruncateAt.MIDDLE)
    private val count = oneLine(L.COUNT_SP, L.NAME_LINE_RATIO, SynkTheme.TEXT_SECONDARY, null)
    private val actions = LinearLayout(context).apply { orientation = HORIZONTAL }
    private val bar = ProgressLine(context)
    private val status = oneLine(L.META_SP, L.META_LINE_RATIO, SynkTheme.TEXT_SECONDARY, TextUtils.TruncateAt.END)
    private val trailing = oneLine(L.META_SP, L.META_LINE_RATIO, SynkTheme.TEXT_SECONDARY, null)
    private val meta = RowLine(context, status, trailing, hug = false, gapPx = dp(12))

    /** Where a menu for this row opens: under the readout's end, on the content's right edge. */
    val menuAnchor: View get() = trailing

    private val mark = CheckMark(resources.displayMetrics.density)
    private var checkShown = false
    private var isNew = false

    private var shownActions: List<TransferAction>? = null
    private var shownCategory: Category? = null
    private var shownCount: List<Part>? = null
    private var shownStatus: List<Part>? = null
    private var shownTrailing: List<Part>? = null

    init {
        orientation = VERTICAL
        setPadding(dp(L.EDGE_DP), dp(L.ROW_PAD_DP), dp(L.EDGE_DP), dp(L.ROW_PAD_DP))
        layoutParams = LayoutParams(ViewGroup.LayoutParams.MATCH_PARENT, ViewGroup.LayoutParams.WRAP_CONTENT)

        // The name line keeps its 24 dp height in the layout while the 48 dp action targets
        // overhang it above and below, and to the right by the half-target beside the icon, so
        // the action icons end on the same edge as the bar.
        val band = maxOf(dp(L.NAME_LINE_DP), name.lineHeight)
        val overhang = (dp(L.ACTION_DP) - band).coerceAtLeast(0) / 2
        val nameLine = LinearLayout(context).apply {
            orientation = HORIZONTAL
            gravity = Gravity.CENTER_VERTICAL
            layoutParams = LayoutParams(ViewGroup.LayoutParams.MATCH_PARENT, maxOf(dp(L.ACTION_DP), band)).apply {
                topMargin = -overhang
                bottomMargin = -overhang
                marginEnd = -(dp(L.ACTION_DP) - dp(L.ICON_DP)) / 2
            }
        }
        nameLine.addView(icon)
        nameLine.addView(
            RowLine(context, name, count, hug = true, gapPx = dp(6)).apply {
                layoutParams = LayoutParams(0, ViewGroup.LayoutParams.WRAP_CONTENT, 1f)
            },
        )
        nameLine.addView(actions)
        addView(nameLine)

        bar.layoutParams = LayoutParams(ViewGroup.LayoutParams.MATCH_PARENT, dp(L.BAR_DP)).apply { topMargin = dp(L.NAME_TO_BAR_DP) }
        addView(bar)
        meta.layoutParams = LayoutParams(ViewGroup.LayoutParams.MATCH_PARENT, ViewGroup.LayoutParams.WRAP_CONTENT)
        addView(meta)
    }

    /** Shows [next], with a dot on its icon while it [isNew]. */
    fun bind(next: TransferRow, isNew: Boolean) {
        row = next
        this.isNew = isNew
        bindDot()
        if (shownCategory != next.category) {
            shownCategory = next.category
            if (!checkShown) icon.setImageResource(categoryIcon(next.category))
        }
        if (name.text.toString() != next.name) name.text = next.name
        setParts(count, TransferFormat.count(next.files), shownCount).also { shownCount = it }
        bindActions(next)

        val showBar = TransferFormat.showsBar(next.state)
        bar.visibility = if (showBar) View.VISIBLE else View.GONE
        if (showBar) {
            bar.fraction = TransferFormat.fraction(next)
            bar.fillColor = if (next.state == TransferState.ACTIVE) SynkTheme.ACCENT_WHITE else SynkTheme.TEXT_MUTED
        }
        (meta.layoutParams as LayoutParams).let {
            val top = dp(if (showBar) L.BAR_TO_META_DP else L.NAME_TO_META_DP)
            if (it.topMargin != top) {
                it.topMargin = top
                meta.layoutParams = it
            }
        }

        status.setTextColor(if (next.state == TransferState.FAILED) SynkTheme.TEXT_DANGER else SynkTheme.TEXT_SECONDARY)
        setParts(status, TransferFormat.status(next), shownStatus).also { shownStatus = it }
        setParts(trailing, TransferFormat.trailing(next, clock), shownTrailing).also { shownTrailing = it }
    }

    /**
     * Shows the checkbox, ticked when [checked], while [selecting] and the row can be selected;
     * otherwise the category icon. With [animate], a change springs in.
     */
    fun setSelection(selecting: Boolean, checked: Boolean, animate: Boolean) {
        val shown = row ?: return
        val check = selecting && TransferFormat.selectable(shown.state)
        val ticked = check && checked
        if (check == checkShown && ticked == mark.checked) return
        checkShown = check
        mark.checked = ticked
        if (check) icon.setImageDrawable(mark) else icon.setImageResource(categoryIcon(shown.category))
        bindDot()
        setBackgroundColor(if (ticked) SynkTheme.BG_BADGE else Color.TRANSPARENT)
        stateDescription = if (!check) null else if (ticked) "Selected" else "Not selected"
        bindActions(shown)
        if (animate) {
            icon.scaleX = PULSE_FROM
            icon.scaleY = PULSE_FROM
            icon.animate().scaleX(1f).scaleY(1f).setInterpolator(OvershootInterpolator(PULSE_OVERSHOOT)).setDuration(PULSE_MS).start()
        }
    }

    // The checkbox takes the icon's place, and its dot's.
    private fun bindDot() {
        val shown = isNew && !checkShown
        SynkTheme.setNewDot(icon, shown)
        icon.contentDescription = if (shown) "New" else null
    }

    // While selecting, a finished row reads as a checkbox and its tap as Select or Deselect;
    // otherwise its long press says that it selects.
    override fun onInitializeAccessibilityNodeInfo(info: AccessibilityNodeInfo) {
        super.onInitializeAccessibilityNodeInfo(info)
        if (checkShown) {
            info.isCheckable = true
            info.isChecked = mark.checked
            info.addAction(AccessibilityNodeInfo.AccessibilityAction(AccessibilityNodeInfo.ACTION_CLICK, if (mark.checked) "Deselect" else "Select"))
        } else if (isLongClickable) {
            info.addAction(AccessibilityNodeInfo.AccessibilityAction(AccessibilityNodeInfo.ACTION_LONG_CLICK, "Select"))
        }
    }

    private fun bindActions(next: TransferRow) {
        val wanted = if (checkShown) emptyList() else TransferFormat.actions(next.state)
        if (wanted != shownActions) {
            shownActions = wanted
            actions.removeAllViews()
            wanted.forEach { actions.addView(actionButton(it)) }
        }
        // Descriptions name the file, so they follow a rename too.
        for (i in 0 until actions.childCount) {
            actions.getChildAt(i).contentDescription = "${actionLabel(wanted[i])} ${next.name}"
        }
    }

    // Sets the text only when it changed: a progress tick with the same figures costs nothing.
    private fun setParts(view: TextView, parts: List<Part>, shown: List<Part>?): List<Part> {
        if (parts != shown) view.text = SynkTheme.readout(context, parts)
        return parts
    }

    private fun actionButton(action: TransferAction): ImageView = ImageView(context).apply {
        setImageResource(
            when (action) {
                TransferAction.PAUSE -> R.drawable.ic_pause
                TransferAction.RESUME -> R.drawable.ic_play
                TransferAction.CANCEL -> R.drawable.ic_x
                TransferAction.RETRY -> R.drawable.ic_refresh_cw
                TransferAction.REMOVE -> R.drawable.ic_list_x
            },
        )
        scaleType = ImageView.ScaleType.CENTER
        isClickable = true
        isFocusable = true
        layoutParams = LayoutParams(dp(L.ACTION_DP), dp(L.ACTION_DP))
        setOnClickListener { row?.let { onAction(it, action) } }
        SynkTheme.attachPressFeedback(this)
    }

    private fun oneLine(sizeSp: Float, lineRatio: Float, color: Int, ellipsize: TextUtils.TruncateAt?): TextView =
        SynkTheme.text(context, "", sizeSp, SynkTheme.fontMedium(context), color, lineRatio).apply {
            isSingleLine = true
            this.ellipsize = ellipsize
            includeFontPadding = false
        }

    private fun dp(value: Int): Int = SynkTheme.dp(context, value)

    /** The bar: a square-ended track with the done part filled, [FilesLayout.BAR_DP] tall. */
    private class ProgressLine(context: Context) : View(context) {
        private val track = Paint().apply { color = SynkTheme.BORDER_SUBTLE }
        private val fill = Paint()

        var fraction = 0f
            set(value) {
                if (field != value) {
                    field = value
                    invalidate()
                }
            }

        var fillColor = SynkTheme.ACCENT_WHITE
            set(value) {
                if (field != value) {
                    field = value
                    invalidate()
                }
            }

        init {
            importantForAccessibility = View.IMPORTANT_FOR_ACCESSIBILITY_NO
        }

        override fun onDraw(canvas: Canvas) {
            val w = width.toFloat()
            val h = height.toFloat()
            canvas.drawRect(0f, 0f, w, h, track)
            fill.color = fillColor
            canvas.drawRect(0f, 0f, (w * fraction).toInt().toFloat(), h, fill)
        }
    }

    /** The selection checkbox, in the icon's 22 dp slot: an outlined square, or a white one with a dark tick. */
    private class CheckMark(private val density: Float) : Drawable() {
        var checked = false
            set(value) {
                if (field != value) {
                    field = value
                    invalidateSelf()
                }
            }

        private val box = Paint(Paint.ANTI_ALIAS_FLAG)
        private val tick = Paint(Paint.ANTI_ALIAS_FLAG).apply {
            style = Paint.Style.STROKE
            strokeCap = Paint.Cap.ROUND
            strokeJoin = Paint.Join.ROUND
            strokeWidth = 2f * density
            color = SynkTheme.ACCENT_DARK
        }
        private val path = Path()

        override fun draw(canvas: Canvas) {
            val size = BOX_DP * density
            val left = bounds.exactCenterX() - size / 2
            val top = bounds.exactCenterY() - size / 2
            val radius = RADIUS_DP * density
            if (checked) {
                box.style = Paint.Style.FILL
                box.color = SynkTheme.ACCENT_WHITE
                canvas.drawRoundRect(left, top, left + size, top + size, radius, radius, box)
                path.reset()
                path.moveTo(left + size * 0.27f, top + size * 0.52f)
                path.lineTo(left + size * 0.44f, top + size * 0.69f)
                path.lineTo(left + size * 0.75f, top + size * 0.35f)
                canvas.drawPath(path, tick)
            } else {
                val half = STROKE_DP * density / 2
                box.style = Paint.Style.STROKE
                box.strokeWidth = STROKE_DP * density
                box.color = SynkTheme.TEXT_SECONDARY
                canvas.drawRoundRect(left + half, top + half, left + size - half, top + size - half, radius, radius, box)
            }
        }

        override fun getIntrinsicWidth(): Int = (L.ICON_DP * density).toInt()

        override fun getIntrinsicHeight(): Int = (L.ICON_DP * density).toInt()

        override fun setAlpha(alpha: Int) = Unit

        override fun setColorFilter(colorFilter: ColorFilter?) = Unit

        @Deprecated("Deprecated in Java")
        override fun getOpacity(): Int = PixelFormat.TRANSLUCENT

        private companion object {
            const val BOX_DP = 18f
            const val RADIUS_DP = 5f
            const val STROKE_DP = 1.5f
        }
    }

    companion object {
        private const val PULSE_FROM = 0.7f
        private const val PULSE_OVERSHOOT = 2.5f
        private const val PULSE_MS = 220L

        fun categoryIcon(category: Category): Int = when (category) {
            Category.VIDEOS -> R.drawable.ic_film
            Category.PICTURES -> R.drawable.ic_image
            Category.DOCUMENTS -> R.drawable.ic_book_open
            Category.PROGRAMS -> R.drawable.ic_app_window
            Category.COMPRESSED -> R.drawable.ic_file_archive
            Category.MUSIC -> R.drawable.ic_music
            Category.FOLDERS -> R.drawable.ic_folder
            Category.OTHER -> R.drawable.ic_file
        }

        fun actionLabel(action: TransferAction): String = when (action) {
            TransferAction.PAUSE -> "Pause"
            TransferAction.RESUME -> "Resume"
            TransferAction.CANCEL -> "Cancel"
            TransferAction.RETRY -> "Retry"
            TransferAction.REMOVE -> "Remove from list"
        }
    }
}
