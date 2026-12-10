package aa.synk.service

import aa.synk.R
import android.app.Notification
import android.app.NotificationChannel
import android.app.NotificationManager
import android.content.Context
import android.os.SystemClock

/**
 * Shows file-transfer progress and the final result as notifications. Progress is posted at most
 * once a second per transfer, and the result is a new notification under its own id (the progress
 * one is cancelled first), so Android's limit on notification updates can never swallow it or
 * leave a "Transferring" notification behind.
 */
class TransferNotifier(private val context: Context) {

    companion object {
        private const val CHANNEL_ID = "synk_transfers"
        private const val BASE_ID = 2000
        private const val SLOTS = 1000
        private const val RESULT_ID_OFFSET = SLOTS
        private const val RESULT_TIMEOUT_MS = 8_000L
        private const val PROGRESS_INTERVAL_MS = 1_000L
    }

    private val manager = context.getSystemService(NotificationManager::class.java)

    // Transfers whose progress notification is up; touched on the main thread only.
    private val progressUp = ProgressThrottle(PROGRESS_INTERVAL_MS, SystemClock::elapsedRealtime)

    init {
        manager?.createNotificationChannel(
            NotificationChannel(CHANNEL_ID, "Synk file transfers", NotificationManager.IMPORTANCE_LOW).apply {
                setShowBadge(false)
            },
        )
    }

    fun progress(transferId: Long, fileName: String, sentBytes: Long, totalBytes: Long) {
        val id = idFor(transferId)
        if (!progressUp.allow(id)) return
        val percent = if (totalBytes > 0) (sentBytes * 100 / totalBytes).toInt().coerceIn(0, 100) else 0
        val notification = builder()
            .setContentTitle("Transferring $fileName")
            .setContentText(if (totalBytes > 0) "$percent%" else "Starting")
            .setProgress(100, percent, totalBytes <= 0)
            .setOngoing(true)
            .setOnlyAlertOnce(true)
            .build()
        manager?.notify(id, notification)
    }

    /** Removes the progress notifications of transfers that ended with the session. */
    fun cancelInProgress() {
        progressUp.takeAll().forEach { manager?.cancel(it) }
    }

    fun finished(transferId: Long, fileName: String, ok: Boolean, reason: String) {
        val notification = builder()
            .setContentTitle(if (ok) "Transfer complete" else "Transfer failed")
            .setContentText(if (ok || reason.isBlank()) fileName else "$fileName: $reason")
            .setAutoCancel(true)
            .setTimeoutAfter(RESULT_TIMEOUT_MS)
            .build()
        val id = idFor(transferId)
        manager?.cancel(id)
        progressUp.forget(id)
        manager?.notify(id + RESULT_ID_OFFSET, notification)
    }

    private fun builder(): Notification.Builder =
        Notification.Builder(context, CHANNEL_ID).setSmallIcon(R.drawable.ic_synk_mark)

    private fun idFor(transferId: Long): Int = BASE_ID + transferId.mod(SLOTS.toLong()).toInt()
}
