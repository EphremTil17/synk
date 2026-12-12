package aa.synk.ui.views

import aa.synk.files.TransferAction
import aa.synk.files.TransferHub
import aa.synk.files.TransferRow
import aa.synk.files.TransferState
import aa.synk.ui.Toasts
import aa.synk.ui.components.SynkRows
import aa.synk.ui.components.SynkTheme
import android.content.ActivityNotFoundException
import android.content.Context
import android.content.Intent
import android.text.format.DateFormat
import android.view.Gravity
import android.view.View
import android.view.ViewGroup
import android.widget.LinearLayout
import android.widget.PopupMenu
import android.widget.ScrollView
import android.widget.TextView
import java.time.ZoneId
import java.util.Locale
import aa.synk.ui.views.FilesLayout as L

/**
 * The Files tab: "Send files" and "Send folder" above one timeline of both directions, split into
 * In progress and Finished. It fills the screen's width itself (rows are tappable edge to edge)
 * and keeps the [FilesLayout.EDGE_DP] gap on both sides. Rows follow [TransferHub.listener]: a
 * changed row is patched in place, and a row that appears, moves section or goes away keeps the
 * rows on screen where they were.
 */
class FilesView(
    context: Context,
    private val hub: TransferHub,
    /** Where received files go, as the user reads it ("Download/Synk" or the chosen folder's name). */
    private val saveRootLabel: () -> String,
    onSendFiles: () -> Unit,
    onSendFolder: () -> Unit,
) : LinearLayout(context) {

    private val views = HashMap<String, TransferRowView>()

    // A row on screen and its offset from the top of the viewport, put back in the same layout
    // pass that moves it, so the frame after a row appears, moves or goes never shows a jump.
    private var anchor: View? = null
    private var anchorOffset = 0
    private val scroll = object : ScrollView(context) {
        override fun onLayout(changed: Boolean, l: Int, t: Int, r: Int, b: Int) {
            super.onLayout(changed, l, t, r, b)
            val kept = anchor ?: return
            anchor = null
            if (kept.isAttachedToWindow) scrollTo(0, topInScroll(kept) - anchorOffset)
        }
    }.apply {
        isVerticalScrollBarEnabled = false
        layoutParams = LayoutParams(ViewGroup.LayoutParams.MATCH_PARENT, 0, 1f)
    }
    private val empty = SynkTheme.text(
        context,
        "Send files or a folder to your PC, or share them to Synk from any app; what the PC sends lands here too.",
        14f,
        SynkTheme.fontMedium(context),
        SynkTheme.TEXT_SECONDARY,
        1.4f,
    ).apply { setPadding(dp(L.EDGE_DP), dp(SECTION_GAP_DP - L.ROW_PAD_DP), dp(L.EDGE_DP), 0) }
    private val activeLabel = sectionHeader("In progress", null)
    private val activeList = list()
    private val finishedLabel = sectionHeader("Finished", "Clear finished") {
        hub.clearFinished()
        refresh()
    }
    private val finishedList = list()

    private val clock: (Long) -> String = { secs ->
        TransferFormat.clock(
            secs,
            System.currentTimeMillis() / 1000,
            ZoneId.systemDefault(),
            DateFormat.is24HourFormat(context),
            Locale.getDefault(),
        )
    }

    init {
        orientation = VERTICAL
        val buttons = LinearLayout(context).apply {
            orientation = HORIZONTAL
            // The bottom pad lines up with a row's, so the first section label sits one section gap below.
            setPadding(dp(L.EDGE_DP), 0, dp(L.EDGE_DP), dp(L.ROW_PAD_DP))
        }
        buttons.addView(
            SynkRows.secondaryButton(context, "Send folder") { onSendFolder() }.apply {
                layoutParams = LayoutParams(0, ViewGroup.LayoutParams.WRAP_CONTENT, 1f).apply { marginEnd = dp(12) }
            },
        )
        buttons.addView(
            SynkRows.primaryButton(context, "Send files") { onSendFiles() }.apply {
                layoutParams = LayoutParams(0, ViewGroup.LayoutParams.WRAP_CONTENT, 1f)
            },
        )
        addView(buttons)

        val col = LinearLayout(context).apply {
            orientation = VERTICAL
            setPadding(0, 0, 0, dp(24))
        }
        col.addView(empty)
        col.addView(activeLabel)
        col.addView(activeList)
        col.addView(finishedLabel)
        col.addView(finishedList)
        scroll.addView(col)
        addView(scroll)
    }

    private val listener: (TransferRow?) -> Unit = { changed -> onChanged(changed) }

    override fun onAttachedToWindow() {
        super.onAttachedToWindow()
        hub.listener = listener
        refresh()
    }

    override fun onDetachedFromWindow() {
        // Another Files view may have taken over the hub meanwhile.
        if (hub.listener === listener) hub.listener = null
        super.onDetachedFromWindow()
    }

    private fun onChanged(changed: TransferRow?) {
        val view = changed?.let { views[it.id] }
        val sameSection = view != null && view.parent === listFor(changed)
        if (view != null && sameSection) {
            view.bind(changed)
        } else {
            refresh(moving = changed?.id)
        }
    }

    private fun listFor(row: TransferRow): LinearLayout =
        if (TransferFormat.inProgress(row.state)) activeList else finishedList

    /**
     * Brings the lists in line with [TransferHub.rows], reusing every row's view. When the user
     * has scrolled, the first row on screen that stays and is not [moving] keeps its place on screen.
     */
    private fun refresh(moving: String? = null) {
        val rows = hub.rows()
        val alive = rows.mapTo(HashSet()) { it.id }
        anchor = if (scroll.scrollY > 0) anchorRow { it != moving && it in alive } else null
        anchorOffset = anchor?.let { topInScroll(it) - scroll.scrollY } ?: 0

        views.keys.retainAll(alive)
        val active = mutableListOf<View>()
        val finished = mutableListOf<View>()
        for (row in rows) {
            val view = views.getOrPut(row.id) { newRowView() }
            view.bind(row)
            configureTap(view, row)
            (if (TransferFormat.inProgress(row.state)) active else finished).add(view)
        }
        arrange(activeList, active)
        arrange(finishedList, finished)

        empty.visibility = if (rows.isEmpty()) View.VISIBLE else View.GONE
        activeLabel.visibility = if (active.isEmpty()) View.GONE else View.VISIBLE
        finishedLabel.visibility = if (finished.isEmpty()) View.GONE else View.VISIBLE
        if (anchor != null) scroll.requestLayout()
    }

    // Moves only the views that are out of place, so an unchanged list costs no layout.
    private fun arrange(list: LinearLayout, wanted: List<View>) {
        wanted.forEachIndexed { i, view ->
            if (list.getChildAt(i) !== view) {
                (view.parent as? ViewGroup)?.removeView(view)
                list.addView(view, i)
            }
        }
        while (list.childCount > wanted.size) list.removeViewAt(list.childCount - 1)
    }

    private fun anchorRow(eligible: (String?) -> Boolean): View? {
        val top = scroll.scrollY
        for (list in listOf(activeList, finishedList)) {
            for (i in 0 until list.childCount) {
                val child = list.getChildAt(i) as TransferRowView
                if (eligible(child.row?.id) && topInScroll(child) + child.height > top) return child
            }
        }
        return null
    }

    private fun topInScroll(view: View): Int {
        var y = 0
        var v: View? = view
        while (v != null && v.parent !== scroll) {
            y += v.top
            v = v.parent as? View
        }
        return y
    }

    private fun newRowView(): TransferRowView =
        TransferRowView(context, clock) { row, action -> hub.act(row.id, action) }

    // A received file opens on tap and a received folder says where it went; any finished row
    // offers removal from the list on a long press, where a history of sixty rows keeps its buttons.
    private fun configureTap(view: TransferRowView, row: TransferRow) {
        val tap = TransferFormat.tap(row)
        val removable = row.state == TransferState.DONE
        view.setOnClickListener(if (tap == TransferFormat.Tap.NONE) null else View.OnClickListener { view.row?.let(::activate) })
        view.isClickable = tap != TransferFormat.Tap.NONE
        view.setOnLongClickListener(if (removable) View.OnLongClickListener { showMenu(view) } else null)
        view.isLongClickable = removable
        if (tap == TransferFormat.Tap.NONE && !removable) view.setOnTouchListener(null) else SynkTheme.attachPressFeedback(view)
    }

    private fun showMenu(view: TransferRowView): Boolean {
        val row = view.row ?: return false
        PopupMenu(context, view.menuAnchor, Gravity.END).apply {
            if (TransferFormat.tap(row) == TransferFormat.Tap.OPEN) {
                menu.add("Open").setOnMenuItemClickListener {
                    open(row)
                    true
                }
            }
            if (TransferFormat.locatable(row)) {
                menu.add("Where it was saved").setOnMenuItemClickListener {
                    showLocation(row)
                    true
                }
            }
            menu.add("Remove from list").setOnMenuItemClickListener {
                hub.act(row.id, TransferAction.REMOVE)
                refresh()
                true
            }
        }.show()
        return true
    }

    private fun activate(row: TransferRow) {
        when (TransferFormat.tap(row)) {
            TransferFormat.Tap.OPEN -> open(row)
            TransferFormat.Tap.LOCATE -> showLocation(row)
            TransferFormat.Tap.NONE -> Unit
        }
    }

    private fun open(row: TransferRow) {
        val uri = row.uri
        if (uri == null) {
            Toasts.show(context, "Synk no longer knows where ${row.name} is")
            return
        }
        val type = context.contentResolver.getType(uri) ?: "*/*"
        val view = Intent(Intent.ACTION_VIEW).setDataAndType(uri, type).addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION)
        try {
            context.startActivity(view)
        } catch (_: ActivityNotFoundException) {
            Toasts.show(context, "No app on this phone opens ${row.name}")
        } catch (_: SecurityException) {
            Toasts.show(context, "${row.name} was moved or deleted")
        }
    }

    private fun showLocation(row: TransferRow) =
        Toasts.show(context, "Saved in ${TransferFormat.savedIn(row, saveRootLabel())}")

    private fun list(): LinearLayout = LinearLayout(context).apply { orientation = VERTICAL }

    // A section label with an optional text action on its right, at the label's height; the action keeps a 48 dp target.
    private fun sectionHeader(title: String, action: String?, onAction: () -> Unit = {}): LinearLayout {
        val label = SynkRows.sectionLabel(context, title, first = true).apply {
            setPadding(0, 0, 0, 0)
            layoutParams = LayoutParams(0, ViewGroup.LayoutParams.WRAP_CONTENT, 1f)
        }
        return LinearLayout(context).apply {
            orientation = HORIZONTAL
            gravity = Gravity.CENTER_VERTICAL
            // The rows' own top pad completes the label-to-content gap.
            setPadding(dp(L.EDGE_DP), dp(SECTION_GAP_DP - L.ROW_PAD_DP), dp(L.EDGE_DP), 0)
            addView(label)
            if (action != null) addView(textButton(action, label, onAction))
        }
    }

    private fun textButton(text: String, label: TextView, onClick: () -> Unit): TextView =
        SynkTheme.text(context, text, 14f, SynkTheme.fontMedium(context), SynkTheme.TEXT_PRIMARY, 1.4f).apply {
            gravity = Gravity.CENTER_VERTICAL or Gravity.END
            minHeight = dp(SynkRows.TOUCH_TARGET_DP)
            val overhang = (dp(SynkRows.TOUCH_TARGET_DP) - maxOf(label.lineHeight, lineHeight)) / 2
            layoutParams = LayoutParams(ViewGroup.LayoutParams.WRAP_CONTENT, ViewGroup.LayoutParams.WRAP_CONTENT).apply {
                topMargin = -overhang
                bottomMargin = -overhang
            }
            setPadding(dp(12), 0, 0, 0)
            isClickable = true
            isFocusable = true
            setOnClickListener { onClick() }
            SynkTheme.attachPressFeedback(this)
        }

    private fun dp(value: Int): Int = SynkTheme.dp(context, value)

    private companion object {
        const val SECTION_GAP_DP = 28
    }
}
