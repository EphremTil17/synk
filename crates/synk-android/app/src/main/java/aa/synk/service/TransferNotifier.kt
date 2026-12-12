package aa.synk.service

import aa.synk.R
import aa.synk.files.RowView
import aa.synk.files.TransferState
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
 * the result once it ends ("Received <name>", which opens the file when tapped). Progress is
 * posted at most once a second per row, and the result is a new notification under its own id
 * (the progress one is cancelled first), so Android's limit on notification updates can never
 * swallow it or leave a "Transferring" notification behind. Main thread only.
 */
class TransferNotifier(private val context: Context) {

    companion object {
        private const val CHANNEL_ID = "synk_transfers"
        private const val BASE_ID = 2000
        private const val SLOTS = 1000
        private const val RESULT_ID_OFFSET = SLOTS
        private const val SENT_TIMEOUT_MS = 8_000L
        private const val PROGRESS_INTERVAL_MS = 1_000L

        /** Whether notification [id] is a transfer's progress (not its result, nor another of the app's). */
        fun isProgress(id: Int): Boolean = id in BASE_ID until BASE_ID + SLOTS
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

    /** Removes the progress notifications: the engine stopped, and those transfers with it. */
    fun cancelInProgress() {
        progressUp.takeAll().forEach { manager?.cancel(it) }
    }

    private fun progress(id: Int, row: RowView) {
        if (!progressUp.allow(id)) return
        val percent = if (row.totalBytes > 0) (row.doneBytes * 100 / row.totalBytes).toInt().coerceIn(0, 100) else 0
        val notification = builder()
            .setContentTitle(if (row.outgoing) "Sending ${row.name}" else "Receiving ${row.name}")
            .setContentText("$percent%")
            .setProgress(100, percent, row.totalBytes <= 0)
            .setOngoing(true)
            .setOnlyAlertOnce(true)
            .setContentIntent(openApp(id))
            .build()
        manager?.notify(id, notification)
    }

    private fun clearProgress(id: Int) {
        progressUp.forget(id)
        manager?.cancel(id)
    }

    private fun result(id: Int, row: RowView) {
        val ok = row.state == TransferState.DONE
        val builder = builder().setAutoCancel(true)
        when {
            !ok -> builder.setContentTitle("Transfer failed")
                .setContentText(if (row.reason.isNullOrBlank()) row.name else "${row.name}: ${row.reason}")
                .setContentIntent(openApp(id))
            row.outgoing -> builder.setContentTitle("Sent ${row.name}")
                .setTimeoutAfter(SENT_TIMEOUT_MS)
                .setContentIntent(openApp(id))
            else -> builder.setContentTitle("Received ${row.name}")
                .setContentText(row.reason ?: "Tap to open")
                .setContentIntent(row.uri?.let { open(id, Uri.parse(it)) } ?: openApp(id))
        }
        manager?.notify(id + RESULT_ID_OFFSET, builder.build())
    }

    private fun open(id: Int, uri: Uri): PendingIntent {
        val view = Intent(Intent.ACTION_VIEW)
            .setDataAndType(uri, context.contentResolver.getType(uri))
            .addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION or Intent.FLAG_ACTIVITY_NEW_TASK)
        return PendingIntent.getActivity(context, id, view, PendingIntent.FLAG_UPDATE_CURRENT or PendingIntent.FLAG_IMMUTABLE)
    }

    private fun openApp(id: Int): PendingIntent = PendingIntent.getActivity(
        context,
        id,
        Intent(context, MainActivity::class.java),
        PendingIntent.FLAG_UPDATE_CURRENT or PendingIntent.FLAG_IMMUTABLE,
    )

    private fun builder(): Notification.Builder =
        Notification.Builder(context, CHANNEL_ID).setSmallIcon(R.drawable.ic_synk_mark)

    // Row ids are "t-<n>", counting up, so a thousand rows in a row never share a slot.
    private fun idFor(rowId: String): Int = BASE_ID + (rowId.substringAfter('-').toLongOrNull() ?: rowId.hashCode().toLong()).mod(SLOTS.toLong()).toInt()
}
