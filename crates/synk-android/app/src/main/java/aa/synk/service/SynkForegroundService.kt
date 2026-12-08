package aa.synk.service

import aa.synk.SynkApp
import aa.synk.clipboard.ClipboardGrabActivity
import aa.synk.nativebridge.SynkNative
import aa.synk.ui.MainActivity
import android.app.Notification
import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.PendingIntent
import android.app.Service
import android.content.ClipData
import android.content.ClipboardManager
import android.content.Context
import android.content.Intent
import android.content.pm.ServiceInfo
import android.net.wifi.WifiManager
import android.os.Build
import android.os.Handler
import android.os.IBinder
import android.os.Looper
import android.util.Base64
import androidx.core.app.NotificationCompat
import androidx.core.content.FileProvider
import org.json.JSONObject
import java.io.File
import java.util.concurrent.atomic.AtomicBoolean

/**
 * Persistent LAN foreground service managing:
 * - Android 17 `connectedDevice` foreground notification with 1-tap "Send Clipboard" action
 * - `WIFI_MODE_FULL_LOW_LATENCY` lock when Trackpad mode is active
 * - Draining Rust engine events (including automatic Windows -> Android text & image clipboard)
 * - Smart re-lock when the user swipes Synk out of Recents (`onTaskRemoved`)
 */
class SynkForegroundService : Service() {

    companion object {
        const val CHANNEL_ID = "synk_lan_channel"
        const val NOTIF_ID = 1001

        const val ACTION_START = "aa.synk.action.START"
        const val ACTION_LOW_LATENCY_ON = "aa.synk.action.LOW_LATENCY_ON"
        const val ACTION_LOW_LATENCY_OFF = "aa.synk.action.LOW_LATENCY_OFF"

        // Simple in-process observer callback for MainActivity while open.
        @Volatile
        var uiEventListener: ((JSONObject) -> Unit)? = null

        fun start(context: Context) {
            val intent = Intent(context, SynkForegroundService::class.java).apply {
                action = ACTION_START
            }
            context.startForegroundService(intent)
        }

        fun setLowLatencyMode(context: Context, enabled: Boolean) {
            val intent = Intent(context, SynkForegroundService::class.java).apply {
                action = if (enabled) ACTION_LOW_LATENCY_ON else ACTION_LOW_LATENCY_OFF
            }
            context.startService(intent)
        }
    }

    private val mainHandler = Handler(Looper.getMainLooper())
    private val running = AtomicBoolean(false)
    private var eventThread: Thread? = null
    private var wifiLock: WifiManager.WifiLock? = null
    private var statusText: String = "Listening on LAN"

    override fun onCreate() {
        super.onCreate()
        createNotificationChannel()
        val notif = buildNotification(statusText)
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q) {
            startForeground(
                NOTIF_ID,
                notif,
                ServiceInfo.FOREGROUND_SERVICE_TYPE_CONNECTED_DEVICE,
            )
        } else {
            startForeground(NOTIF_ID, notif)
        }

        // Event-driven Condvar waiter: sleeps at 0% CPU until Rust emits a real event.
        running.set(true)
        eventThread = Thread({
            while (running.get()) {
                val raw = SynkNative.waitNextEventJson()
                if (!running.get() || raw.isEmpty() || raw == "{}") continue
                try {
                    val ev = JSONObject(raw)
                    mainHandler.post {
                        handleNativeEvent(ev)
                        uiEventListener?.invoke(ev)
                    }
                } catch (_: Exception) {
                    // Ignore malformed payloads safely.
                }
            }
        }, "synk-event-waiter").apply {
            isDaemon = true
            start()
        }
    }

    override fun onStartCommand(intent: Intent?, flags: Int, startId: Int): Int {
        when (intent?.action) {
            ACTION_LOW_LATENCY_ON -> acquireLowLatencyWifiLock()
            ACTION_LOW_LATENCY_OFF -> releaseLowLatencyWifiLock()
        }
        return START_STICKY
    }

    override fun onTaskRemoved(rootIntent: Intent?) {
        super.onTaskRemoved(rootIntent)
        // User swiped Synk away from Recents -> require BiometricPrompt on next open!
        (application as? SynkApp)?.lockSession()
        releaseLowLatencyWifiLock()
    }

    override fun onDestroy() {
        running.set(false)
        eventThread?.interrupt()
        releaseLowLatencyWifiLock()
        super.onDestroy()
    }

    override fun onBind(intent: Intent?): IBinder? = null

    private fun handleNativeEvent(ev: JSONObject) {
        val app = application as? SynkApp
        when (ev.optString("type")) {
            "Connected" -> {
                val host = ev.optString("host_name", "Windows PC")
                updateNotification("Connected to $host")
            }
            "Disconnected" -> {
                releaseLowLatencyWifiLock()
                updateNotification("Listening on LAN")
            }
            "IncomingClipboardText" -> {
                if (app?.receiveWinClipboardEnabled == true) {
                    val text = ev.optString("text", "")
                    if (text.isNotEmpty()) {
                        val cm = getSystemService(ClipboardManager::class.java)
                        cm?.setPrimaryClip(ClipData.newPlainText("Synk PC", text))
                    }
                }
            }
            "IncomingClipboardImage" -> {
                if (app?.receiveWinClipboardEnabled == true) {
                    val b64 = ev.optString("png_base64", "")
                    if (b64.isNotEmpty()) {
                        writeIncomingPngToClipboard(b64)
                    }
                }
            }
        }
    }

    private fun writeIncomingPngToClipboard(pngBase64: String) {
        try {
            val bytes = Base64.decode(pngBase64, Base64.DEFAULT)
            val dir = File(cacheDir, "clipboard").apply { mkdirs() }
            val file = File(dir, "win_clip.png")
            file.writeBytes(bytes)

            val uri = FileProvider.getUriForFile(this, "aa.synk.fileprovider", file)
            val clip = ClipData.newUri(contentResolver, "Synk Image", uri)
            val cm = getSystemService(ClipboardManager::class.java)
            cm?.setPrimaryClip(clip)
        } catch (_: Exception) {
            // Non-fatal if OS rejects background image write.
        }
    }

    private fun acquireLowLatencyWifiLock() {
        if (wifiLock?.isHeld == true) return
        val wm = applicationContext.getSystemService(Context.WIFI_SERVICE) as? WifiManager ?: return
        wifiLock = wm.createWifiLock(WifiManager.WIFI_MODE_FULL_LOW_LATENCY, "synk:trackpad_low_latency")
        wifiLock?.setReferenceCounted(false)
        wifiLock?.acquire()
    }

    private fun releaseLowLatencyWifiLock() {
        if (wifiLock?.isHeld == true) {
            wifiLock?.release()
        }
    }

    private fun createNotificationChannel() {
        val mgr = getSystemService(NotificationManager::class.java) ?: return
        val channel = NotificationChannel(
            CHANNEL_ID,
            "Synk LAN Link",
            NotificationManager.IMPORTANCE_LOW,
        ).apply {
            description = "Keeps Synk connected to your Windows PC on local Wi-Fi"
            setShowBadge(false)
        }
        mgr.createNotificationChannel(channel)
    }

    private fun updateNotification(text: String) {
        statusText = text
        val mgr = getSystemService(NotificationManager::class.java) ?: return
        mgr.notify(NOTIF_ID, buildNotification(text))
    }

    private fun buildNotification(text: String): Notification {
        val openIntent = PendingIntent.getActivity(
            this,
            1,
            Intent(this, MainActivity::class.java),
            PendingIntent.FLAG_UPDATE_CURRENT or PendingIntent.FLAG_IMMUTABLE,
        )
        val sendClipIntent = PendingIntent.getActivity(
            this,
            2,
            Intent(this, ClipboardGrabActivity::class.java).apply {
                addFlags(Intent.FLAG_ACTIVITY_NEW_TASK)
            },
            PendingIntent.FLAG_UPDATE_CURRENT or PendingIntent.FLAG_IMMUTABLE,
        )

        return NotificationCompat.Builder(this, CHANNEL_ID)
            .setSmallIcon(aa.synk.R.drawable.ic_synk_mark)
            .setContentTitle("Synk")
            .setContentText(text)
            .setOngoing(true)
            .setContentIntent(openIntent)
            .addAction(0, "Send Clipboard", sendClipIntent)
            .build()
    }
}
