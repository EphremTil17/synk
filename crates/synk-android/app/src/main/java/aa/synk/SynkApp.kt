package aa.synk

import aa.synk.nativebridge.SynkNative
import android.app.Application
import android.content.BroadcastReceiver
import android.content.Context
import android.content.Intent
import android.content.IntentFilter
import android.content.SharedPreferences
import android.os.Build

/**
 * Process-scoped application root owning:
 * 1) Rust engine initialization
 * 2) In-memory `SessionUnlockState` (never persisted to disk)
 * 3) Lightweight local settings
 */
class SynkApp : Application() {

    @Volatile
    var isSessionUnlocked: Boolean = false
        private set

    lateinit var prefs: SharedPreferences
        private set

    private val screenOffReceiver = object : BroadcastReceiver() {
        override fun onReceive(context: Context?, intent: Intent?) {
            if (intent?.action == Intent.ACTION_SCREEN_OFF && relockOnScreenOff) {
                lockSession()
            }
        }
    }

    var otpAutoSyncEnabled: Boolean
        get() = prefs.getBoolean("otp_auto_sync", true)
        set(value) = prefs.edit().putBoolean("otp_auto_sync", value).apply()

    var receiveWinClipboardEnabled: Boolean
        get() = prefs.getBoolean("receive_win_clip", true)
        set(value) = prefs.edit().putBoolean("receive_win_clip", value).apply()

    var relockOnScreenOff: Boolean
        get() = prefs.getBoolean("relock_screen_off", true)
        set(value) = prefs.edit().putBoolean("relock_screen_off", value).apply()

    var debugLoggingEnabled: Boolean
        get() = prefs.getBoolean("debug_logging", false)
        set(value) {
            prefs.edit().putBoolean("debug_logging", value).apply()
            SynkNative.setDebugLogging(value)
        }

    override fun onCreate() {
        super.onCreate()
        prefs = getSharedPreferences("synk_prefs", MODE_PRIVATE)

        val deviceName = "${Build.MANUFACTURER} ${Build.MODEL}".trim()
        SynkNative.initEngine(filesDir.absolutePath, deviceName)
        if (debugLoggingEnabled) {
            SynkNative.setDebugLogging(true)
        }

        registerReceiver(screenOffReceiver, IntentFilter(Intent.ACTION_SCREEN_OFF))
    }

    fun markUnlocked() {
        isSessionUnlocked = true
    }

    fun lockSession() {
        isSessionUnlocked = false
    }
}
