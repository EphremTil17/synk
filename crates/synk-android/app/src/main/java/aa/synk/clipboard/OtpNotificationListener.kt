package aa.synk.clipboard

import aa.synk.SynkApp
import aa.synk.nativebridge.SynkNative
import android.app.Notification
import android.service.notification.NotificationListenerService
import android.service.notification.StatusBarNotification

/**
 * Channel 1 (0 taps): Opt-in SMS & Email OTP auto-pusher.
 *
 * Listens strictly to allowlisted messaging/mail packages and forwards ONLY
 * verified 4-8 digit codes with `isOtp = true` so Windows hides them from
 * Clipboard History and auto-clears them after 60 seconds.
 */
class OtpNotificationListener : NotificationListenerService() {

    companion object {
        private val ALLOWLIST_PACKAGES = setOf(
            "com.google.android.apps.messaging", // Google Messages
            "com.google.android.gm",             // Gmail
            "com.microsoft.office.outlook",      // Outlook
            "com.whatsapp",                      // WhatsApp
            "org.thoughtcrime.securesms",        // Signal
            "com.samsung.android.messaging",     // Samsung Messages
        )
    }

    private var lastCode: String? = null
    private var lastSentMs: Long = 0L

    override fun onNotificationPosted(sbn: StatusBarNotification?) {
        if (sbn == null) return
        val app = application as? SynkApp ?: return
        if (!app.otpAutoSyncEnabled) return
        if (sbn.packageName !in ALLOWLIST_PACKAGES) return

        val extras = sbn.notification.extras ?: return
        val title = extras.getCharSequence(Notification.EXTRA_TITLE)?.toString()
        val text = extras.getCharSequence(Notification.EXTRA_BIG_TEXT)?.toString()
            ?: extras.getCharSequence(Notification.EXTRA_TEXT)?.toString()

        val code = OtpExtractor.extract(title, text) ?: return
        val now = System.currentTimeMillis()
        if (code == lastCode && (now - lastSentMs) < 15_000L) {
            return
        }

        if (SynkNative.sendClipboardText(code, true)) {
            lastCode = code
            lastSentMs = now
        }
    }
}
