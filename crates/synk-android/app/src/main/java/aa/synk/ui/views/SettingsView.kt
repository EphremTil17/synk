package aa.synk.ui.views

import aa.synk.R
import aa.synk.SynkApp
import aa.synk.clipboard.UriPolicy
import aa.synk.files.TransferHub
import aa.synk.nativebridge.SynkNative
import aa.synk.trackpad.AccelPreset
import aa.synk.ui.Toasts
import aa.synk.ui.components.GlideTabBar
import aa.synk.ui.components.SynkRows
import aa.synk.ui.components.SynkTheme
import android.content.Context
import android.content.Intent
import android.net.Uri
import android.provider.DocumentsContract
import android.view.View
import android.view.ViewGroup
import android.widget.LinearLayout
import android.widget.ScrollView
import androidx.core.content.FileProvider
import java.io.File

/** The settings screen: toggles and navigation rows in five labelled groups. */
object SettingsView {

    /** The screen, and [refreshSaveTo] for when the Save to folder changed outside it (the picker). */
    class Built(val view: View, val refreshSaveTo: () -> Unit)

    fun build(ctx: Context, app: SynkApp, hub: TransferHub, onPickSaveTo: () -> Unit, onLockNow: () -> Unit): Built {
        val scroll = ScrollView(ctx).apply {
            isVerticalScrollBarEnabled = false
        }
        val col = LinearLayout(ctx).apply {
            orientation = LinearLayout.VERTICAL
            setPadding(0, 0, 0, SynkTheme.dp(ctx, 24))
        }

        col.addView(SynkRows.sectionLabel(ctx, "Clipboard", first = true))
        col.addView(
            SynkRows.toggleRow(
                ctx = ctx,
                iconRes = R.drawable.ic_clipboard,
                title = "Receive Windows copies",
                subtitle = "Auto-sync text & images from PC",
                checked = app.receiveWinClipboardEnabled,
                onToggle = { app.receiveWinClipboardEnabled = it },
            ),
        )

        col.addView(SynkRows.sectionLabel(ctx, "Files"))
        col.addView(
            SynkRows.toggleRow(
                ctx = ctx,
                iconRes = R.drawable.ic_download,
                title = "Receive files from PC",
                subtitle = "Saved without asking; folders keep their structure",
                checked = hub.receiveFiles,
                onToggle = { hub.receiveFiles = it },
            ),
        )
        val saveTo = LinearLayout(ctx).apply { orientation = LinearLayout.VERTICAL }
        fun refreshSaveTo() {
            saveTo.removeAllViews()
            saveTo.addView(SynkRows.navRow(ctx, R.drawable.ic_folder, "Save to", saveToLabel(ctx, hub.saveTree), onPickSaveTo))
            if (hub.saveTree != null) {
                saveTo.addView(
                    SynkRows.row(ctx, R.drawable.ic_rotate_ccw, "Use ${TransferFormat.DEFAULT_SAVE_ROOT} again", "").apply {
                        isClickable = true
                        isFocusable = true
                        setOnClickListener {
                            hub.saveTree = null
                            refreshSaveTo()
                        }
                        SynkTheme.attachPressFeedback(this)
                    },
                )
            }
        }
        refreshSaveTo()
        col.addView(saveTo)

        col.addView(SynkRows.sectionLabel(ctx, "Trackpad"))
        val presets = GlideTabBar(ctx, AccelPreset.entries.map { it.label }).apply {
            moveTo(app.pointerAccelPreset.ordinal)
            onUserSelect = { app.pointerAccelPreset = AccelPreset.entries[it] }
            visibility = if (app.pointerAccel) View.VISIBLE else View.GONE
            layoutParams = LinearLayout.LayoutParams(
                ViewGroup.LayoutParams.MATCH_PARENT,
                ViewGroup.LayoutParams.WRAP_CONTENT,
            ).apply {
                // Lines up with the text of the row above, past its icon.
                marginStart = SynkTheme.dp(ctx, 38)
                topMargin = SynkTheme.dp(ctx, 4)
            }
        }
        col.addView(
            SynkRows.toggleRow(
                ctx = ctx,
                iconRes = R.drawable.ic_mouse_pointer,
                title = "Pointer acceleration",
                subtitle = "Precise when slow, far when fast",
                checked = app.pointerAccel,
                onToggle = {
                    app.pointerAccel = it
                    presets.visibility = if (it) View.VISIBLE else View.GONE
                },
            ),
        )
        col.addView(presets)

        col.addView(SynkRows.sectionLabel(ctx, "Security"))
        col.addView(
            SynkRows.toggleRow(
                ctx = ctx,
                iconRes = R.drawable.ic_lock,
                title = "Re-lock on screen off",
                subtitle = "Require fingerprint or PIN after phone locks",
                checked = app.relockOnScreenOff,
                onToggle = { app.relockOnScreenOff = it },
            ),
        )
        col.addView(
            SynkRows.navRow(
                ctx = ctx,
                iconRes = R.drawable.ic_lock,
                title = "Lock Synk now",
                subtitle = "Require biometrics before next trackpad use",
                onClick = onLockNow,
            ),
        )

        col.addView(SynkRows.sectionLabel(ctx, "Diagnostics"))
        col.addView(
            SynkRows.toggleRow(
                ctx = ctx,
                iconRes = R.drawable.ic_file_text,
                title = "Verbose debug logging",
                subtitle = "Live trace saved to app logs (ADB & bug report)",
                checked = app.debugLoggingEnabled,
                onToggle = { app.debugLoggingEnabled = it },
            ),
        )
        col.addView(
            SynkRows.navRow(
                ctx = ctx,
                iconRes = R.drawable.ic_bug,
                title = "Share bug report",
                subtitle = "Email or save the trace log (it never contains keys or clipboard text)",
                onClick = { shareBugReport(ctx) },
            ),
        )

        scroll.addView(col)
        return Built(scroll, ::refreshSaveTo)
    }

    /** "Download/Synk" for the default, else the chosen folder's name. */
    fun saveToLabel(ctx: Context, tree: Uri?): String {
        if (tree == null) return TransferFormat.DEFAULT_SAVE_ROOT
        val treeId = try {
            DocumentsContract.getTreeDocumentId(tree)
        } catch (_: IllegalArgumentException) {
            return tree.lastPathSegment ?: TransferFormat.DEFAULT_SAVE_ROOT
        }
        val name = try {
            ctx.contentResolver.query(
                DocumentsContract.buildDocumentUriUsingTree(tree, treeId),
                arrayOf(DocumentsContract.Document.COLUMN_DISPLAY_NAME),
                null,
                null,
                null,
            )?.use { if (it.moveToFirst()) it.getString(0) else null }
        } catch (_: SecurityException) {
            null
        }
        return name ?: treeId.substringAfterLast(':').substringAfterLast('/').ifEmpty { treeId }
    }

    private fun shareBugReport(ctx: Context) {
        val path = SynkNative.exportBugReport()
        if (path.isEmpty()) {
            Toasts.show(ctx, "Could not generate bug report")
            return
        }
        val file = File(path)
        val uri = FileProvider.getUriForFile(ctx, UriPolicy.OWN_AUTHORITY, file)
        val intent = Intent(Intent.ACTION_SEND).apply {
            type = "text/plain"
            putExtra(Intent.EXTRA_SUBJECT, "Synk Android Bug Report")
            putExtra(Intent.EXTRA_TEXT, "Attached Synk diagnostic log (it never contains keys or clipboard text).")
            putExtra(Intent.EXTRA_STREAM, uri)
            addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION)
        }
        ctx.startActivity(Intent.createChooser(intent, "Send Synk Bug Report"))
    }
}
