package aa.synk.clipboard

import aa.synk.R
import aa.synk.SynkApp
import android.app.Notification
import android.app.NotificationChannel
import android.app.NotificationManager
import android.os.Build

/**
 * Android 15 hides the text of verification messages from notification listeners that have not
 * been granted access to sensitive content, so the one-time code can no longer be read. This
 * posts one dismissible notification, once per install, that says what the user can do instead.
 */
object RedactionHint {

    private const val CHANNEL_ID = "synk_tips"
    private const val NOTIF_ID = 1003

    private const val ADB_COMMAND = "adb shell appops set aa.synk RECEIVE_SENSITIVE_NOTIFICATIONS allow"

    /** Posts the hint unless it was shown before. Does nothing below Android 15 or while notifications are off. */
    fun showOnce(app: SynkApp) {
        if (Build.VERSION.SDK_INT < Build.VERSION_CODES.VANILLA_ICE_CREAM || app.redactionHintShown) return
        val manager = app.getSystemService(NotificationManager::class.java) ?: return
        if (!manager.areNotificationsEnabled()) return
        manager.createNotificationChannel(
            NotificationChannel(CHANNEL_ID, "Synk tips", NotificationManager.IMPORTANCE_LOW).apply {
                setShowBadge(false)
            },
        )
        val text = "Android 15 hides the text of verification messages from apps, so Synk cannot " +
            "read the code. Select the message text and choose Copy to PC, or use the Send to PC " +
            "quick settings tile. To restore automatic sync, run this on a computer with the " +
            "phone connected: $ADB_COMMAND"
        val notification = Notification.Builder(app, CHANNEL_ID)
            .setSmallIcon(R.drawable.ic_synk_mark)
            .setContentTitle("Synk can't read hidden verification codes")
            .setContentText("Use Copy to PC on the message, or grant access with adb.")
            .setStyle(Notification.BigTextStyle().bigText(text))
            .setAutoCancel(true)
            .build()
        manager.notify(NOTIF_ID, notification)
        app.redactionHintShown = true
    }
}
