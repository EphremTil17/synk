package aa.synk.service

import aa.synk.R
import aa.synk.files.Category
import aa.synk.files.RowView
import aa.synk.files.TransferState
import aa.synk.ui.FilesRequest
import aa.synk.ui.MainActivity
import android.app.Notification
import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.PendingIntent
import android.content.Context
import android.content.Intent
import android.net.Uri
import android.os.SystemClock

/**
 * One notification per transfer row: progress while it is active ("Sending" or "Receiving"), and
 * the result once it ends ("Received <name>", with a button that opens the file). A tap opens Synk
 * on the Files tab, and the results go once the user looks there ([clearResults]). Progress is
 * posted at most once a second per row, and the result is a new notification under its own id
 * (the progress one is cancelled first), so Android's limit on notification updates can never
 * swallow it or leave a "Transferring" notification behind. While [appLock] is on (Synk's "Lock
 * when the screen turns off"), no text names a file or folder, because Android shows notifications
 * in full on the lock screen by default, and none opens a file past the lock. Main thread only.
 */
class TransferNotifier(
    private val context: Context,
    private val appLock: () -> Boolean,
) {

    companion object {
        private const val CHANNEL_ID = "synk_transfers"
        private const val BASE_ID = 2000
        private const val SLOTS = 1000
        private const val RESULT_ID_OFFSET = SLOTS
        private const val SENT_TIMEOUT_MS = 8_000L
        private const val PROGRESS_INTERVAL_MS = 1_000L

        /** A transfer notification's text, and whether it has the Open button. */
        data class Content(val title: String, val text: String?, val openButton: Boolean = false)

        /** Whether notification [id] is a transfer's progress (not its result, nor another of the app's). */
        fun isProgress(id: Int): Boolean = id in BASE_ID until BASE_ID + SLOTS

        /** Whether notification [id] is a transfer's result. */
        fun isResult(id: Int): Boolean = isProgress(id - RESULT_ID_OFFSET)

        /** Progress text; with [appLock] on it names no file or folder. */
        fun progressContent(row: RowView, percent: Int, appLock: Boolean): Content {
            val what = if (appLock) count(row) else row.name
            return Content(if (row.outgoing) "Sending $what" else "Receiving $what", "$percent%")
        }

        /** Result text; with [appLock] on it names no file or folder, and there is no Open button. */
        fun resultContent(row: RowView, appLock: Boolean): Content {
            val ok = row.state == TransferState.DONE
            return when {
                !ok -> Content(
                    title = "Transfer failed",
                    text = when {
                        appLock -> count(row)
                        row.reason.isNullOrBlank() -> row.name
                        else -> "${row.name}: ${row.reason}"
                    },
                )
                row.outgoing -> Content(title = "Sent ${if (appLock) count(row) else row.name}", text = null)
                appLock -> Content(title = "Received ${count(row)}", text = "Tap to open Synk")
                else -> Content(
                    title = "Received ${row.name}",
                    text = row.reason ?: "Tap to open Synk",
                    openButton = row.uri != null && row.category != Category.FOLDERS,
                )
            }
        }

        // "1 folder", "1 file", "3 files": what a row moves, without its name.
        private fun count(row: RowView): String = when {
            row.category == Category.FOLDERS -> "1 folder"
            row.files == 1 -> "1 file"
            else -> "${row.files} files"
        }
    }

    private val manager = context.getSystemService(NotificationManager::class.java)

    // Rows whose progress notification is up.
    private val progressUp = ProgressThrottle(PROGRESS_INTERVAL_MS, SystemClock::elapsedRealtime)

    // The state each row was last shown in, so a result is posted once.
    private val shown = HashMap<String, TransferState>()

    init {
        manager?.createNotificationChannel(
            NotificationChannel(CHANNEL_ID, "Synk file transfers", NotificationManager.IMPORTANCE_LOW).apply {
                setShowBadge(false)
            },
        )
        // Created once per process: any progress still up belongs to a process that died (a crash,
        // or Android reclaiming memory) and will never move again.
        manager?.activeNotifications?.filter { isProgress(it.id) }?.forEach { manager.cancel(it.id) }
    }

    fun update(row: RowView) {
        val id = idFor(row.id)
        val before = shown.put(row.id, row.state)
        when (row.state) {
            TransferState.ACTIVE -> progress(id, row)
            TransferState.QUEUED, TransferState.PAUSED -> clearProgress(id)
            TransferState.DONE, TransferState.FAILED, TransferState.CANCELLED -> {
                clearProgress(id)
                // A cancel is the user's own doing; only the other ends get a notification.
                if (before != row.state && row.state != TransferState.CANCELLED) result(id, row)
            }
        }
    }

    /** Removes the progress notifications; one still running comes back with its next progress. */
    fun cancelInProgress() {
        progressUp.takeAll().forEach { manager?.cancel(it) }
    }

    /** Removes the results. */
    fun clearResults() {
        manager?.activeNotifications?.filter { isResult(it.id) }?.forEach { manager.cancel(it.id) }
    }

    private fun progress(id: Int, row: RowView) {
        if (!progressUp.allow(id)) return
        val percent = if (row.totalBytes > 0) (row.doneBytes * 100 / row.totalBytes).toInt().coerceIn(0, 100) else 0
        val content = progressContent(row, percent, appLock())
        val notification = builder()
            .setContentTitle(content.title)
            .setContentText(content.text)
            .setProgress(100, percent, row.totalBytes <= 0)
            .setOngoing(true)
            .setOnlyAlertOnce(true)
            .build()
        manager?.notify(id, notification)
    }

    private fun clearProgress(id: Int) {
        progressUp.forget(id)
        manager?.cancel(id)
    }

    private fun result(id: Int, row: RowView) {
        val ok = row.state == TransferState.DONE
        val content = resultContent(row, appLock())
        val builder = builder()
            .setAutoCancel(true)
            .setContentTitle(content.title)
        content.text?.let { builder.setContentText(it) }
        if (content.openButton) builder.addAction(Notification.Action.Builder(null, "Open", open(id, Uri.parse(row.uri))).build())
        if (ok && row.outgoing) builder.setTimeoutAfter(SENT_TIMEOUT_MS)
        manager?.notify(id + RESULT_ID_OFFSET, builder.build())
    }

    private fun open(id: Int, uri: Uri): PendingIntent {
        val view = Intent(Intent.ACTION_VIEW)
            .setDataAndType(uri, context.contentResolver.getType(uri))
            .addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION or Intent.FLAG_ACTIVITY_NEW_TASK)
        return PendingIntent.getActivity(context, id, view, PendingIntent.FLAG_UPDATE_CURRENT or PendingIntent.FLAG_IMMUTABLE)
    }

    private fun showFiles(): PendingIntent = PendingIntent.getActivity(
        context,
        0,
        Intent(context, MainActivity::class.java).setAction(FilesRequest.ACTION),
        PendingIntent.FLAG_UPDATE_CURRENT or PendingIntent.FLAG_IMMUTABLE,
    )

    private fun builder(): Notification.Builder =
        Notification.Builder(context, CHANNEL_ID).setSmallIcon(R.drawable.ic_synk_mark).setContentIntent(showFiles())

    // Row ids are "t-<n>", counting up, so a thousand rows in a row never share a slot.
    private fun idFor(rowId: String): Int = BASE_ID + (rowId.substringAfter('-').toLongOrNull() ?: rowId.hashCode().toLong()).mod(SLOTS.toLong()).toInt()
}
