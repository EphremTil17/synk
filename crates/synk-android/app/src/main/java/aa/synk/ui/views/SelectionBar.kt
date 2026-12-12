package aa.synk.ui.views

import aa.synk.R
import aa.synk.files.DeletePlan
import aa.synk.ui.components.SynkRows
import aa.synk.ui.components.SynkTheme
import android.content.Context
import android.content.res.ColorStateList
import android.text.TextUtils
import android.view.Gravity
import android.view.View
import android.view.ViewGroup
import android.widget.ImageView
import android.widget.LinearLayout
import android.widget.TextView
import aa.synk.ui.views.FilesLayout as L

/**
 * The Files tab's top bar while rows are selected, in place of the Send buttons: close, the
 * count and Select all, then the actions as icons (Show in folder for one received item, Remove
 * from list, and Move to Trash or Delete permanently when something received is selected), with a
 * line under them stating what deleting does to each kind of row. The close button's and the last
 * action's icons line up with the rows' icon and action edges.
 */
class SelectionBar(
    context: Context,
    onClose: () -> Unit,
    onSelectAll: () -> Unit,
    onShowInFolder: () -> Unit,
    onRemove: () -> Unit,
    onDelete: () -> Unit,
) : LinearLayout(context) {

    private val count = SynkTheme.text(context, "", 16f, SynkTheme.fontSemiBold(context), SynkTheme.TEXT_PRIMARY, 1.2f).apply {
        isSingleLine = true
        ellipsize = TextUtils.TruncateAt.END
        // Starts where the rows' names do.
        layoutParams = LayoutParams(0, ViewGroup.LayoutParams.WRAP_CONTENT, 1f).apply { marginStart = dp(L.ICON_DP + L.ICON_GAP_DP + OVERHANG_DP - L.ACTION_DP) }
    }
    private val selectAll = SynkTheme.text(context, "Select all", 14f, SynkTheme.fontMedium(context), SynkTheme.TEXT_PRIMARY, 1.4f).apply {
        gravity = Gravity.CENTER
        minHeight = dp(SynkRows.TOUCH_TARGET_DP)
        setPadding(dp(12), 0, dp(12), 0)
        isClickable = true
        isFocusable = true
        setOnClickListener { onSelectAll() }
        SynkTheme.attachPressFeedback(this)
    }
    private val showInFolder = action(R.drawable.ic_folder_open, "Show in folder", onShowInFolder)
    private val remove = action(R.drawable.ic_list_x, "Remove from list", onRemove)
    private val delete = action(R.drawable.ic_trash, "Move to Trash", onDelete)
    private val line = SynkTheme.text(context, "", 13f, SynkTheme.fontMedium(context), SynkTheme.TEXT_SECONDARY, 1.4f).apply {
        maxLines = 2
        minLines = 2
        ellipsize = TextUtils.TruncateAt.END
    }

    init {
        orientation = VERTICAL
        // Same edges as the Send buttons it replaces; the bottom pad completes the gap to the first section.
        setPadding(dp(L.EDGE_DP), 0, dp(L.EDGE_DP), dp(L.ROW_PAD_DP))
        val head = LinearLayout(context).apply {
            orientation = HORIZONTAL
            gravity = Gravity.CENTER_VERTICAL
            // The 48 dp targets reach past the edges so their 22 dp icons sit on them.
            layoutParams = LayoutParams(ViewGroup.LayoutParams.MATCH_PARENT, dp(L.ACTION_DP)).apply {
                marginStart = -dp(OVERHANG_DP)
                marginEnd = -dp(OVERHANG_DP)
            }
        }
        head.addView(action(R.drawable.ic_x, "Close selection") { onClose() })
        head.addView(count)
        head.addView(selectAll)
        head.addView(showInFolder)
        head.addView(remove)
        head.addView(delete)
        addView(head)
        addView(line)
    }

    /**
     * Shows [selected] rows, what deleting them does ([plan]), whether Show in folder applies,
     * and whether every selectable row already is selected.
     */
    fun bind(selected: Int, plan: DeletePlan, folder: Boolean, all: Boolean) {
        count.text = SynkTheme.readout(context, TransferFormat.selectedCount(selected))
        line.text = SynkTheme.readout(context, TransferFormat.planLine(plan))
        showInFolder.visibility = if (folder) View.VISIBLE else View.GONE
        val label = TransferFormat.deleteLabel(plan)
        delete.visibility = if (label == null) View.GONE else View.VISIBLE
        label?.let {
            delete.contentDescription = it
            delete.tooltipText = it
        }
        selectAll.isEnabled = !all
        selectAll.setTextColor(if (all) SynkTheme.TEXT_MUTED else SynkTheme.TEXT_PRIMARY)
    }

    private fun action(icon: Int, label: String, onClick: () -> Unit): ImageView = ImageView(context).apply {
        setImageResource(icon)
        imageTintList = ColorStateList.valueOf(SynkTheme.TEXT_PRIMARY)
        scaleType = ImageView.ScaleType.CENTER
        contentDescription = label
        tooltipText = label
        isClickable = true
        isFocusable = true
        layoutParams = LayoutParams(dp(L.ACTION_DP), dp(L.ACTION_DP))
        setOnClickListener { onClick() }
        SynkTheme.attachPressFeedback(this)
    }

    private fun dp(value: Int): Int = SynkTheme.dp(context, value)

    private companion object {
        /** How far a 48 dp target reaches past its 22 dp icon on each side. */
        const val OVERHANG_DP = (L.ACTION_DP - L.ICON_DP) / 2
    }
}
