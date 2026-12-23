package aa.synk.ui.views

import aa.synk.BuildConfig
import aa.synk.R
import aa.synk.SynkApp
import aa.synk.clipboard.UriPolicy
import aa.synk.files.TransferHub
import aa.synk.nativebridge.SynkNative
import aa.synk.trackpad.AccelPreset
import aa.synk.trackpad.ScrollSpeed
import aa.synk.ui.Toasts
import aa.synk.ui.components.GlideTabBar
import aa.synk.ui.components.SynkRows
import aa.synk.ui.components.SynkTheme
import android.content.ActivityNotFoundException
import android.content.Context
import android.content.Intent
import android.net.Uri
import android.provider.DocumentsContract
import android.view.View
import android.view.ViewGroup
import android.widget.ImageView
import android.widget.LinearLayout
import android.widget.ScrollView
import androidx.core.content.FileProvider
import androidx.core.net.toUri
import org.json.JSONException
import org.json.JSONObject
import java.io.File

/** The settings screen: toggles, choices and navigation rows in six labelled groups. */
object SettingsView {

    /**
     * The screen, [refreshSaveTo] for when the Save to folder changed outside it (the picker), and
     * [refreshUpdate] for when the link changed (the connected PC's version decides the update row).
     */
    class Built(val view: View, val refreshSaveTo: () -> Unit, val refreshUpdate: () -> Unit)

    /** Quiet attention row shown when the connected PC runs a newer Synk than this app. */
    data class UpdateNotice(val title: String, val subtitle: String, val url: String)

    /** The update row when [pcIsNewer] is true, or null otherwise. */
    fun updateNotice(pcIsNewer: Boolean, hostAppVersion: String?): UpdateNotice? {
        if (!pcIsNewer) return null
        val version = hostAppVersion?.trim()?.takeIf { it.isNotEmpty() }
        val subtitle = if (version != null) {
            "Your PC runs Synk $version · get the latest on GitHub"
        } else {
            "Get the latest version on GitHub"
        }
        return UpdateNotice("Update available", subtitle, RELEASES_URL)
    }

    /** Version and optional build commit shown under About. */
    data class About(val version: String, val commit: String?, val label: String)

    /**
     * Builds the About info from [snapshotValue] (`app_version`, `build_commit`), falling back
     * to [fallbackVersion] when `app_version` is absent or blank and omitting a blank commit.
     */
    fun about(snapshotValue: (key: String) -> String?, fallbackVersion: String): About {
        val version = snapshotValue("app_version")?.trim()?.takeIf { it.isNotEmpty() } ?: fallbackVersion
        val commit = snapshotValue("build_commit")?.trim()?.takeIf { it.isNotEmpty() }
        val label = if (commit != null) "Version $version ($commit)" else "Version $version"
        return About(version, commit, label)
    }

    fun build(ctx: Context, app: SynkApp, hub: TransferHub, onPickSaveTo: () -> Unit, onLockNow: () -> Unit): Built {
        val scroll = ScrollView(ctx).apply {
            isVerticalScrollBarEnabled = false
        }
        val col = LinearLayout(ctx).apply {
            orientation = LinearLayout.VERTICAL
            setPadding(0, 0, 0, SynkTheme.dp(ctx, 24))
        }

        col.addView(SynkRows.sectionLabel(ctx, "Trackpad", first = true))
        val presets = segmented(ctx, AccelPreset.entries.map { it.label }, app.pointerAccelPreset.ordinal) {
            app.pointerAccelPreset = AccelPreset.entries[it]
        }.apply { visibility = if (app.pointerAccel) View.VISIBLE else View.GONE }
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
        col.addView(SynkRows.row(ctx, R.drawable.ic_scroll, "Scroll speed", "How far two fingers scroll"))
        col.addView(
            segmented(ctx, ScrollSpeed.entries.map { it.label }, app.choices.scrollSpeed.ordinal) {
                app.choices.scrollSpeed = ScrollSpeed.entries[it]
            },
        )
        col.addView(
            SynkRows.toggleRow(
                ctx = ctx,
                iconRes = R.drawable.ic_pinch,
                title = "Pinch to zoom",
                subtitle = "Spread or close two fingers to zoom on the PC",
                checked = app.choices.pinchToZoom,
                onToggle = { app.choices.pinchToZoom = it },
            ),
        )

        col.addView(SynkRows.sectionLabel(ctx, "Clipboard"))
        col.addView(
            SynkRows.toggleRow(
                ctx = ctx,
                iconRes = R.drawable.ic_clipboard,
                title = "Receive PC copies",
                subtitle = "Text and images you copy on the PC",
                checked = app.receiveWinClipboardEnabled,
                onToggle = { app.receiveWinClipboardEnabled = it },
            ),
        )

        col.addView(SynkRows.sectionLabel(ctx, "Files"))
        col.addView(
            SynkRows.toggleRow(
                ctx = ctx,
                iconRes = R.drawable.ic_download,
                title = "Receive files from the PC",
                subtitle = "Saved without asking",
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

        col.addView(SynkRows.sectionLabel(ctx, "Security"))
        col.addView(
            SynkRows.toggleRow(
                ctx = ctx,
                iconRes = R.drawable.ic_lock,
                title = "Lock when the screen turns off",
                subtitle = "Fingerprint or PIN to open Synk again",
                checked = app.relockOnScreenOff,
                onToggle = { app.relockOnScreenOff = it },
            ),
        )
        col.addView(SynkRows.navRow(ctx = ctx, iconRes = R.drawable.ic_lock, title = "Lock Synk now", subtitle = "", onClick = onLockNow))

        col.addView(SynkRows.sectionLabel(ctx, "Updates and help"))
        val update = LinearLayout(ctx).apply { orientation = LinearLayout.VERTICAL }
        fun refreshUpdate() {
            update.removeAllViews()
            updateNotice(app.pcIsNewer, app.hostAppVersion)?.let { notice ->
                update.addView(linkRow(ctx, R.drawable.ic_update, notice.title, notice.subtitle, notice.url, SynkTheme.STATUS_AMBER))
            }
        }
        refreshUpdate()
        col.addView(update)
        col.addView(linkRow(ctx, R.drawable.ic_link, "Report a problem", "Opens a short form on GitHub", REPORT_URL))
        col.addView(
            SynkRows.navRow(
                ctx = ctx,
                iconRes = R.drawable.ic_bug,
                title = "Share bug report",
                subtitle = "A log without keys or clipboard text",
                onClick = { shareBugReport(ctx) },
            ),
        )
        col.addView(
            SynkRows.toggleRow(
                ctx = ctx,
                iconRes = R.drawable.ic_file_text,
                title = "Detailed logging",
                subtitle = "Only when asked to help fix a problem",
                checked = app.debugLoggingEnabled,
                onToggle = { app.debugLoggingEnabled = it },
            ),
        )

        val about = about(snapshotStringReader(), BuildConfig.VERSION_NAME)
        col.addView(SynkRows.sectionLabel(ctx, "About"))
        col.addView(SynkRows.row(ctx, R.drawable.ic_synk_mark, "Synk", about.label, iconTint = SynkTheme.TEXT_SECONDARY))

        scroll.addView(col)
        return Built(scroll, ::refreshSaveTo, ::refreshUpdate)
    }

    private fun linkRow(
        ctx: Context,
        iconRes: Int,
        title: String,
        subtitle: String,
        url: String,
        tint: Int? = null,
    ): LinearLayout {
        val open = ImageView(ctx).apply {
            setImageResource(R.drawable.ic_open)
            if (tint != null) setColorFilter(tint)
            importantForAccessibility = View.IMPORTANT_FOR_ACCESSIBILITY_NO
            layoutParams = LinearLayout.LayoutParams(SynkTheme.dp(ctx, 20), SynkTheme.dp(ctx, 20))
        }
        return SynkRows.row(
            ctx = ctx,
            iconRes = iconRes,
            title = title,
            subtitle = subtitle,
            trailing = open,
            iconTint = tint,
            titleColor = tint ?: SynkTheme.TEXT_PRIMARY,
        ).apply {
            isClickable = true
            isFocusable = true
            setOnClickListener { openUrl(ctx, url) }
            SynkTheme.attachPressFeedback(this)
        }
    }

    // A three-step choice lined up with the text of the row above it, past its icon.
    private fun segmented(ctx: Context, labels: List<String>, selected: Int, onSelect: (Int) -> Unit): GlideTabBar =
        GlideTabBar(ctx, labels).apply {
            moveTo(selected)
            onUserSelect = onSelect
            layoutParams = LinearLayout.LayoutParams(
                ViewGroup.LayoutParams.MATCH_PARENT,
                ViewGroup.LayoutParams.WRAP_CONTENT,
            ).apply {
                marginStart = SynkTheme.dp(ctx, 38)
                topMargin = SynkTheme.dp(ctx, 4)
                bottomMargin = SynkTheme.dp(ctx, 8)
            }
        }

    private fun snapshotStringReader(): (String) -> String? {
        val json = try {
            JSONObject(SynkNative.getSnapshotJson())
        } catch (_: JSONException) {
            null
        }
        return { key -> json?.takeIf { it.has(key) && !it.isNull(key) }?.optString(key) }
    }

    /** Opens the GitHub releases page in the user's browser. */
    fun openReleases(ctx: Context) = openUrl(ctx, RELEASES_URL)

    private fun openUrl(ctx: Context, url: String) {
        try {
            ctx.startActivity(Intent(Intent.ACTION_VIEW, url.toUri()))
        } catch (_: ActivityNotFoundException) {
            Toasts.show(ctx, "No browser to open $url")
        }
    }

    private const val REPORT_URL = "https://github.com/EphremTil17/synk/issues/new/choose"
    const val RELEASES_URL = "https://github.com/EphremTil17/synk/releases/latest"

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
