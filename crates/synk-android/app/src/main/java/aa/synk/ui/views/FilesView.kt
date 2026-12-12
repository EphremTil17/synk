package aa.synk.ui.views

import aa.synk.files.DeleteOutcome
import aa.synk.files.TransferHub
import aa.synk.files.TransferRow
import aa.synk.ui.Toasts
import aa.synk.ui.components.SynkRows
import aa.synk.ui.components.SynkTheme
import android.animation.LayoutTransition
import android.content.ActivityNotFoundException
import android.content.Context
import android.content.Intent
import android.net.Uri
import android.provider.DocumentsContract
import android.text.format.DateFormat
import android.view.Gravity
import android.view.View
import android.view.ViewGroup
import android.widget.FrameLayout
import android.widget.LinearLayout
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
 *
 * A tap opens a received file, or a received folder in the system Files app. A long press on a
 * finished row starts selecting: the [SelectionBar] takes the Send buttons' place, taps toggle
 * rows, and Back or the close button ends it. Deleting shows a [NoticeBar] ("Moved 3 items to
 * Trash", with Undo); deleting for good asks first.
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

    // The selected rows' ids, in the order they were picked; selecting while not empty.
    private val selected = LinkedHashSet<String>()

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
        layoutParams = FrameLayout.LayoutParams(ViewGroup.LayoutParams.MATCH_PARENT, ViewGroup.LayoutParams.MATCH_PARENT)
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

    // Hidden while selecting: the bar's actions are the only ones then.
    private val clearFinished: View get() = finishedLabel.getChildAt(1)
    private val finishedList = list()
    private val sendButtons = LinearLayout(context)
    private val bar = SelectionBar(
        context,
        onClose = { endSelection() },
        onSelectAll = {
            selected += hub.rows().filter { TransferFormat.selectable(it.state) }.map { it.id }
            applySelection()
        },
        onShowInFolder = { selected.singleOrNull()?.let { id -> views[id]?.row?.let { showInFolder(it) } } },
        onRemove = {
            hub.remove(selected.toList())
            endSelection()
            refresh()
        },
        onDelete = { deleteSelected() },
    ).apply { visibility = View.GONE }
    private val notice = NoticeBar(context)
    private val opener = FolderOpener(
        launch = { folder ->
            try {
                val view = Intent(Intent.ACTION_VIEW).setDataAndType(Uri.parse(folder), DocumentsContract.Document.MIME_TYPE_DIR)
                if (FolderOpener.grants(folder)) view.addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION)
                context.startActivity(view)
                true
            } catch (_: ActivityNotFoundException) {
                false
            } catch (_: SecurityException) {
                false
            }
        },
        tell = { Toasts.show(context, it) },
    )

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
        // The selection bar and the Send buttons swap with a short crossfade, and the list slides to fit.
        layoutTransition = LayoutTransition().apply {
            setDuration(SWAP_MS)
            for (type in listOf(LayoutTransition.APPEARING, LayoutTransition.DISAPPEARING, LayoutTransition.CHANGE_APPEARING, LayoutTransition.CHANGE_DISAPPEARING)) {
                setStartDelay(type, 0)
            }
        }
        val buttons = sendButtons.apply {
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
        addView(bar)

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
        val content = FrameLayout(context).apply {
            layoutParams = LayoutParams(ViewGroup.LayoutParams.MATCH_PARENT, 0, 1f)
        }
        content.addView(scroll)
        content.addView(
            notice,
            FrameLayout.LayoutParams(ViewGroup.LayoutParams.MATCH_PARENT, ViewGroup.LayoutParams.WRAP_CONTENT, Gravity.BOTTOM).apply {
                marginStart = dp(L.EDGE_DP)
                marginEnd = dp(L.EDGE_DP)
                bottomMargin = dp(NOTICE_GAP_DP)
            },
        )
        addView(content)
    }

    /** Ends selecting, if it was; returns whether it was (Back is then used up). */
    fun endSelection(): Boolean {
        if (selected.isEmpty()) return false
        selected.clear()
        applySelection()
        return true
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
        // A row that left, or went back in progress (a retry), is no longer selected.
        selected.retainAll(rows.filter { TransferFormat.selectable(it.state) }.mapTo(HashSet()) { it.id })
        val active = mutableListOf<View>()
        val finished = mutableListOf<View>()
        for (row in rows) {
            val view = views.getOrPut(row.id) { newRowView() }
            view.bind(row)
            (if (TransferFormat.inProgress(row.state)) active else finished).add(view)
        }
        applySelection()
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
        TransferRowView(context, clock) { row, action -> hub.act(row.id, action) }.apply {
            setOnClickListener { row?.let(::tapped) }
            setOnLongClickListener { row?.let(::pressed) ?: false }
        }

    /**
     * Brings the rows, the bar and the top of the tab in line with [selected]: while selecting, a
     * finished row shows its checkbox and toggles on tap; otherwise a received item opens on tap.
     * A long press selects any finished row; one in progress takes neither.
     */
    private fun applySelection() {
        val selecting = selected.isNotEmpty()
        sendButtons.visibility = if (selecting) View.GONE else View.VISIBLE
        bar.visibility = if (selecting) View.VISIBLE else View.GONE
        clearFinished.visibility = if (selecting) View.INVISIBLE else View.VISIBLE
        for (view in views.values) {
            val row = view.row ?: continue
            view.setSelection(selecting, row.id in selected, animate = isAttachedToWindow)
            val selectable = TransferFormat.selectable(row.state)
            view.isClickable = if (selecting) selectable else TransferFormat.tap(row) != TransferFormat.Tap.NONE
            view.isLongClickable = selectable
            if (view.isClickable || view.isLongClickable) SynkTheme.attachPressFeedback(view) else view.setOnTouchListener(null)
        }
        if (!selecting) return
        val rows = hub.rows()
        val only = selected.singleOrNull()?.let { id -> rows.firstOrNull { it.id == id } }
        bar.bind(
            selected = selected.size,
            plan = hub.planDelete(selected),
            folder = only != null && TransferFormat.showsFolder(only),
            all = rows.all { !TransferFormat.selectable(it.state) || it.id in selected },
        )
    }

    private fun tapped(row: TransferRow) {
        if (selected.isEmpty()) {
            activate(row)
        } else if (TransferFormat.selectable(row.state)) {
            if (!selected.remove(row.id)) selected += row.id
            applySelection()
        }
    }

    private fun pressed(row: TransferRow): Boolean {
        if (!TransferFormat.selectable(row.state)) return false
        if (!selected.remove(row.id)) selected += row.id
        applySelection()
        return true
    }

    // Moving to the Trash needs no question (Undo follows); deleting for good asks first.
    private fun deleteSelected() {
        val ids = selected.toList()
        val plan = hub.planDelete(ids)
        val run = {
            endSelection()
            hub.delete(ids, ::deleted)
        }
        if (plan.erase > 0) {
            ConfirmSheet.show(context, "Delete permanently?", SynkTheme.readout(context, TransferFormat.eraseWarning(plan)), "Delete", run)
        } else {
            run()
        }
    }

    private fun deleted(outcome: DeleteOutcome) {
        val parts = TransferFormat.deletedNotice(outcome) ?: return
        if (outcome.trashed > 0) {
            notice.show(parts, "Undo") { hub.undoTrash { all -> if (!all) notice.show(TransferFormat.undoIncomplete()) } }
        } else {
            notice.show(parts)
        }
    }

    private fun activate(row: TransferRow) {
        when (TransferFormat.tap(row)) {
            TransferFormat.Tap.OPEN -> open(row)
            TransferFormat.Tap.BROWSE -> opener.open(row.uri?.toString(), TransferFormat.savedIn(row, saveRootLabel()))
            TransferFormat.Tap.NONE -> Unit
        }
    }

    private fun showInFolder(row: TransferRow) =
        opener.open(hub.containingFolder(row.id)?.toString(), TransferFormat.savedIn(row, saveRootLabel()))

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
        const val NOTICE_GAP_DP = 12
        const val SWAP_MS = 180L
    }
}
