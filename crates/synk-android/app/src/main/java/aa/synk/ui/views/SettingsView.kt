package aa.synk.ui.views

import aa.synk.R
import aa.synk.SynkApp
import aa.synk.nativebridge.SynkNative
import aa.synk.ui.components.SynkRows
import aa.synk.ui.components.SynkTheme
import android.content.Context
import android.content.Intent
import android.provider.Settings
import android.view.View
import android.widget.LinearLayout
import android.widget.ScrollView
import android.widget.Toast
import androidx.core.content.FileProvider
import java.io.File

/**
 * WhisperDoc-style minimal hairline settings view for Android.
 */
object SettingsView {

    fun build(ctx: Context, app: SynkApp, onLockNow: () -> Unit): View {
        val scroll = ScrollView(ctx).apply {
            isVerticalScrollBarEnabled = false
        }
        val col = LinearLayout(ctx).apply {
            orientation = LinearLayout.VERTICAL
            setPadding(0, 0, 0, SynkTheme.dp(ctx, 20))
        }

        col.addView(SynkRows.sectionLabel(ctx, "Clipboard"))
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
        col.addView(SynkRows.hairlineDivider(ctx))
        col.addView(
            SynkRows.toggleRow(
                ctx = ctx,
                iconRes = R.drawable.ic_shield,
                title = "0-tap OTP auto-sync",
                subtitle = "Push SMS & email verification codes to PC",
                checked = app.otpAutoSyncEnabled,
                onToggle = { app.otpAutoSyncEnabled = it },
            ),
        )
        col.addView(SynkRows.hairlineDivider(ctx))
        col.addView(
            SynkRows.navRow(
                ctx = ctx,
                iconRes = R.drawable.ic_bell,
                title = "Notification access",
                subtitle = "Required once for 0-tap OTP extraction",
                badge = "System",
                onClick = { ctx.startActivity(Intent(Settings.ACTION_NOTIFICATION_LISTENER_SETTINGS)) },
            ),
        )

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
        col.addView(SynkRows.hairlineDivider(ctx))
        col.addView(
            SynkRows.navRow(
                ctx = ctx,
                iconRes = R.drawable.ic_shield,
                title = "Lock Synk now",
                subtitle = "Require biometrics before next trackpad use",
                onClick = onLockNow,
            ),
        )

        col.addView(SynkRows.sectionLabel(ctx, "Diagnostics"))
        col.addView(
            SynkRows.toggleRow(
                ctx = ctx,
                iconRes = R.drawable.ic_bell,
                title = "Verbose debug logging",
                subtitle = "Live trace saved to app logs (ADB & bug report)",
                checked = app.debugLoggingEnabled,
                onToggle = { app.debugLoggingEnabled = it },
            ),
        )
        col.addView(SynkRows.hairlineDivider(ctx))
        col.addView(
            SynkRows.navRow(
                ctx = ctx,
                iconRes = R.drawable.ic_clipboard,
                title = "Share bug report",
                subtitle = "Email or save the trace log (it never contains keys or clipboard text)",
                badge = "Export",
                onClick = { shareBugReport(ctx) },
            ),
        )

        scroll.addView(col)
        return scroll
    }

    private fun shareBugReport(ctx: Context) {
        val path = SynkNative.exportBugReport()
        if (path.isEmpty()) {
            Toast.makeText(ctx, "Could not generate bug report", Toast.LENGTH_SHORT).show()
            return
        }
        val file = File(path)
        val uri = FileProvider.getUriForFile(ctx, "aa.synk.fileprovider", file)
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
