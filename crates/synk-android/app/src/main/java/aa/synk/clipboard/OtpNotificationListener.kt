package aa.synk.clipboard

import aa.synk.SynkApp
import aa.synk.nativebridge.SynkNative
import android.app.Notification
import android.service.notification.NotificationListenerService
import android.service.notification.StatusBarNotification

/**
 * Pushes one-time codes from allowlisted SMS and email notifications to the PC as sensitive
 * clipboard text (kept out of clipboard history and auto-cleared there).
 *
 * The service is only bound while the "OTP auto-sync" setting is on (the setting enables and
 * disables this component). It is declared with conversation and alerting notifications only.
 * Chat apps are not allowlisted: any message from a contact could otherwise overwrite the PC
 * clipboard. A code is pushed once per notification, so an update or re-post of the same
 * notification never replays it over newer clipboard content.
 *
 * A message whose text Android 15 has hidden cannot yield a code; [RedactionHint] tells the user
 * once what to do instead.
 *
 * This listener does not start [aa.synk.service.SynkForegroundService]: a connection could not
 * be up before the code is sent, and a background start of a foreground service is not always
 * allowed. A process started only for this listener runs the engine without an event consumer,
 * which is fine because the engine keeps a bounded event queue and drops the oldest event when
 * it is full. The code is sent only if a session already exists.
 */
class OtpNotificationListener : NotificationListenerService() {

    companion object {
        private val ALLOWLIST_PACKAGES = setOf(
            "com.google.android.apps.messaging", // Google Messages
            "com.google.android.gm",             // Gmail
            "com.microsoft.office.outlook",      // Outlook
            "com.samsung.android.messaging",     // Samsung Messages
        )

        private const val MAX_REMEMBERED = 16
    }

    // notification key -> last code pushed for it
    private val sent = object : LinkedHashMap<String, String>() {
        override fun removeEldestEntry(eldest: MutableMap.MutableEntry<String, String>?): Boolean =
            size > MAX_REMEMBERED
    }

    override fun onNotificationPosted(sbn: StatusBarNotification?) {
        if (sbn == null) return
        val app = application as? SynkApp ?: return
        if (!app.otpAutoSyncEnabled) return
        if (sbn.packageName !in ALLOWLIST_PACKAGES) return

        val notification = sbn.notification
        if (sbn.isOngoing || (notification.flags and Notification.FLAG_GROUP_SUMMARY) != 0) return

        val extras = notification.extras ?: return
        val title = extras.getCharSequence(Notification.EXTRA_TITLE)?.toString()
        val text = extras.getCharSequence(Notification.EXTRA_BIG_TEXT)?.toString()
            ?: extras.getCharSequence(Notification.EXTRA_TEXT)?.toString()
        if (OtpExtractor.isRedacted(text)) {
            RedactionHint.showOnce(app)
            return
        }

        val code = OtpExtractor.extract(title, text) ?: return
        if (sent[sbn.key] == code) return

        if (app.connectedHost == null || !app.ensureEngine()) return
        if (SynkNative.sendClipboardText(code, true)) {
            sent[sbn.key] = code
        }
    }
}
