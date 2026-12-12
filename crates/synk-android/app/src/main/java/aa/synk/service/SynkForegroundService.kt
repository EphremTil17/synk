package aa.synk.service

import aa.synk.R
import aa.synk.SynkApp
import aa.synk.PairingInfo
import aa.synk.clipboard.ClipboardGrabActivity
import aa.synk.clipboard.IncomingClipboard
import aa.synk.nativebridge.SynkNative
import aa.synk.ui.MainActivity
import android.app.Notification
import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.PendingIntent
import android.app.Service
import android.content.Context
import android.content.Intent
import android.content.pm.ServiceInfo
import android.graphics.drawable.Icon
import android.net.ConnectivityManager
import android.net.Network
import android.net.NetworkCapabilities
import android.net.NetworkRequest
import android.os.Handler
import android.os.IBinder
import android.os.Looper
import android.os.SystemClock
import android.widget.Toast
import org.json.JSONException
import org.json.JSONObject

/**
 * Keeps the process and the LAN link alive and owns the engine event stream:
 * - the `connectedDevice` foreground notification with a "Send Clipboard" action;
 * - one event thread blocked in `waitNextEventJson` (no polling), which writes incoming PC
 *   clipboard items itself and forwards everything else to the main thread;
 * - reconnecting to the last host after a timeout or error, with backoff, and immediately when
 *   Wi-Fi comes back;
 * - feeding transfer events to the transfer list ([SynkApp.hub]), which posts their
 *   notifications, and error toasts.
 *
 * The Wi-Fi locks are not held here: they follow the UI and the transfers through [NetLocks].
 */
class SynkForegroundService : Service() {

    companion object {
        const val CHANNEL_ID = "synk_lan_channel"
        const val NOTIF_ID = 1001
        private const val FAILURE_NOTIF_ID = 1002

        const val ACTION_START = "aa.synk.action.START"

        /** A zero-tap channel has something to send and no session is up: connect to the last PC. */
        const val ACTION_CONNECT_FOR_SEND = "aa.synk.action.CONNECT_FOR_SEND"

        private const val HOSTS_REFRESH_MS = 500L

        /** Set by MainActivity while it is resumed; receives every engine event on the main thread. */
        @Volatile
        var uiEventListener: ((JSONObject) -> Unit)? = null

        /**
         * Starts the service. Returns false when Android refuses a foreground start from the
         * background (ForegroundServiceStartNotAllowedException, an IllegalStateException).
         */
        fun start(context: Context, action: String = ACTION_START): Boolean {
            val intent = Intent(context, SynkForegroundService::class.java).apply {
                this.action = action
            }
            return try {
                context.startForegroundService(intent)
                true
            } catch (_: IllegalStateException) {
                false
            } catch (_: SecurityException) {
                false
            }
        }
    }

    private val main = Handler(Looper.getMainLooper())
    private val policy = ReconnectPolicy()
    private val hostsGate = RefreshGate(HOSTS_REFRESH_MS, SystemClock::elapsedRealtime)
    private lateinit var app: SynkApp
    private var engineUp = false
    private var reconnect: Runnable? = null
    private var attemptInFlight = false
    private var mismatchToasted = false
    private var networkCallback: ConnectivityManager.NetworkCallback? = null

    override fun onCreate() {
        super.onCreate()
        app = application as SynkApp
        createNotificationChannel()
        try {
            startForeground(NOTIF_ID, buildNotification("Listening on LAN"), ServiceInfo.FOREGROUND_SERVICE_TYPE_CONNECTED_DEVICE)
        } catch (_: IllegalStateException) {
            // Android refused a foreground start from the background (ForegroundServiceStartNotAllowedException).
            stopSelf()
            return
        } catch (_: SecurityException) {
            stopSelf()
            return
        }

        if (!app.ensureEngine()) {
            app.serviceWanted = false
            notifyEngineFailure()
            stopSelf()
            return
        }
        engineUp = true
        app.serviceWanted = true

        app.onUserConnect = ::onUserConnect
        registerNetworkCallback()
        Thread(::pumpEvents, "synk-events").apply {
            isDaemon = true
            start()
        }

        // After a process restart, rejoin the PC that was connected last.
        if (app.lastHostIp != null) {
            policy.arm()
            scheduleReconnect(0L)
        }
    }

    override fun onStartCommand(intent: Intent?, flags: Int, startId: Int): Int {
        if (engineUp && intent?.action == ACTION_CONNECT_FOR_SEND) main.post(::connectForSend)
        return START_STICKY
    }

    override fun onTaskRemoved(rootIntent: Intent?) {
        super.onTaskRemoved(rootIntent)
        // Swiped out of Recents: require the unlock prompt on next open.
        app.lockSession()
    }

    override fun onDestroy() {
        app.onUserConnect = null
        cancelReconnect()
        networkCallback?.let {
            try {
                getSystemService(ConnectivityManager::class.java)?.unregisterNetworkCallback(it)
            } catch (_: IllegalArgumentException) {
                // Already unregistered.
            }
        }
        networkCallback = null
        app.netLocks.releaseAll()
        // The engine's events for what was in flight die with it.
        if (engineUp) app.hub.onEngineStopped()
        // Wakes the event thread, which then exits.
        app.shutdownEngine()
        super.onDestroy()
    }

    override fun onBind(intent: Intent?): IBinder? = null

    // Runs on the event thread: blocks in the engine until an event arrives, exits on "".
    private fun pumpEvents() {
        while (true) {
            val raw = SynkNative.waitNextEventJson()
            if (raw.isEmpty()) return
            val event = try {
                JSONObject(raw)
            } catch (_: JSONException) {
                continue
            }
            try {
                when (event.optString("type")) {
                    "IncomingClipboardText" -> if (app.receiveWinClipboardEnabled) {
                        IncomingClipboard.setText(this, event.optString("text"), event.optBoolean("sensitive"))
                    }
                    "IncomingClipboardImage" -> if (app.receiveWinClipboardEnabled) {
                        IncomingClipboard.setImage(this, event.optString("path"))
                    }
                    // Only a visible MainActivity shows these. Without one nothing is posted, and a
                    // burst of beacons is one refresh at most every HOSTS_REFRESH_MS.
                    "LatencySample" -> if (uiEventListener != null) main.post { onEvent(event) }
                    "HostsChanged" -> if (uiEventListener == null) {
                        app.uiStale = true
                    } else {
                        hostsGate.request()?.let { delay ->
                            main.postDelayed({
                                hostsGate.ran()
                                onEvent(event)
                            }, delay)
                        }
                    }
                    else -> main.post { onEvent(event) }
                }
            } catch (_: RuntimeException) {
                // One bad event must not stop the stream.
            }
        }
    }

    private fun onEvent(event: JSONObject) {
        when (event.optString("type")) {
            "Connected" -> {
                val host = event.optString("host_name", "Windows PC")
                app.connectedHost = host
                app.onConnected()
                app.netLocks.setConnected(true)
                attemptInFlight = false
                mismatchToasted = false
                policy.onConnected()
                cancelReconnect()
                updateNotification("Connected to $host")
                app.outbound.flush()
                app.hub.onConnected(host)
            }
            "Disconnected" -> {
                app.connectedHost = null
                app.netLocks.setConnected(false)
                attemptInFlight = false
                app.hub.onDisconnected()
                updateNotification("Listening on LAN")
                val code = event.optString("code")
                if (code == "user") app.forgetLastHost()
                if (code == "host_closed" || code == "peer_mismatch") toastError(code, event.optString("reason"))
                scheduleReconnect(policy.onDisconnected(code))
            }
            "PairingPrompt" -> app.pendingPairing = PairingInfo(
                hostName = event.optString("host_name", "Windows PC"),
                sasCode = event.optString("sas_code", "------"),
                fingerprintShort = event.optString("fingerprint_short", ""),
            )
            "PairingResolved" -> app.pendingPairing = null
            "IncomingTransfer", "TransferProgress", "TransferAsked", "TransferUnavailable" -> app.hub.onEngineEvent(event)
            "TransferStatus" -> if (!app.hub.onEngineEvent(event) && event.optString("state") == "failed") {
                // A clipboard image: it has no row, so a failure is a toast.
                val reason = event.optString("reason")
                showToast("Transfer failed: ${event.optString("file_name")}${if (reason.isBlank()) "" else " ($reason)"}")
            }
            "Error" -> {
                val code = event.optString("code")
                val fromAttempt = attemptInFlight && ReconnectPolicy.endsConnectAttempt(code)
                if (ReconnectPolicy.shouldToast(code, fromAttempt)) {
                    toastError(code, event.optString("message"))
                }
                if (fromAttempt) {
                    attemptInFlight = false
                    scheduleReconnect(policy.onAttemptFailed(code))
                }
            }
        }

        val listener = uiEventListener
        if (listener != null) {
            listener(event)
        } else when (event.optString("type")) {
            "HostsChanged", "Connected", "Disconnected" -> app.uiStale = true
        }
    }

    private fun scheduleReconnect(delayMs: Long?) {
        cancelReconnect()
        if (delayMs == null) return
        val task = Runnable { attemptReconnect() }
        reconnect = task
        main.postDelayed(task, delayMs)
    }

    private fun cancelReconnect() {
        reconnect?.let { main.removeCallbacks(it) }
        reconnect = null
    }

    // The user started a connect: drop the automatic one so it cannot replace theirs. Reconnecting
    // stays off until the next successful connection. Runs inline on the main thread so the policy
    // is disarmed before the connect starts; any other thread posts.
    private fun onUserConnect() {
        if (Looper.myLooper() == Looper.getMainLooper()) {
            dropAutomaticReconnect()
        } else {
            main.post(::dropAutomaticReconnect)
        }
    }

    private fun dropAutomaticReconnect() {
        cancelReconnect()
        policy.disarm()
        attemptInFlight = false
        mismatchToasted = false
    }

    // Something is waiting in Outbound: connect now instead of after the backoff, even if an
    // earlier failure had stopped the automatic reconnect. Nothing happens while an attempt or a
    // session is already there.
    private fun connectForSend() {
        if (app.connectedHost != null || attemptInFlight) return
        policy.arm()
        cancelReconnect()
        attemptReconnect()
    }

    private fun attemptReconnect() {
        reconnect = null
        val ip = app.lastHostIp ?: return
        if (!policy.armed || app.connectedHost != null) return
        attemptInFlight = true
        mismatchToasted = false
        app.connect(ip, app.lastHostPort, false, userInitiated = false)
    }

    private fun registerNetworkCallback() {
        val cm = getSystemService(ConnectivityManager::class.java) ?: return
        val callback = object : ConnectivityManager.NetworkCallback() {
            override fun onAvailable(network: Network) {
                main.post {
                    if (policy.armed && app.connectedHost == null && !attemptInFlight) {
                        cancelReconnect()
                        attemptReconnect()
                    }
                }
            }
        }
        val request = NetworkRequest.Builder()
            .addTransportType(NetworkCapabilities.TRANSPORT_WIFI)
            .build()
        cm.registerNetworkCallback(request, callback)
        networkCallback = callback
    }

    // A peer_mismatch can arrive as an Error and as a Disconnected for one connect attempt: one toast.
    private fun toastError(code: String, message: String) {
        if (code == "peer_mismatch") {
            if (mismatchToasted) return
            mismatchToasted = true
        }
        showToast(ErrorText.describe(code, message))
    }

    private fun showToast(text: String) {
        main.post { Toast.makeText(applicationContext, text, Toast.LENGTH_LONG).show() }
    }

    private fun createNotificationChannel() {
        val manager = getSystemService(NotificationManager::class.java) ?: return
        manager.createNotificationChannel(
            NotificationChannel(CHANNEL_ID, "Synk LAN Link", NotificationManager.IMPORTANCE_LOW).apply {
                description = "Keeps Synk connected to your Windows PC on local Wi-Fi"
                setShowBadge(false)
            },
        )
    }

    private fun notifyEngineFailure() {
        val notification = Notification.Builder(this, CHANNEL_ID)
            .setSmallIcon(R.drawable.ic_synk_mark)
            .setContentTitle("Synk could not start")
            .setContentText("Restart Synk. If this keeps happening, clear its storage in Android settings.")
            .setAutoCancel(true)
            .setContentIntent(openAppIntent())
            .build()
        getSystemService(NotificationManager::class.java)?.notify(FAILURE_NOTIF_ID, notification)
    }

    private fun updateNotification(text: String) {
        getSystemService(NotificationManager::class.java)?.notify(NOTIF_ID, buildNotification(text))
    }

    private fun openAppIntent(): PendingIntent = PendingIntent.getActivity(
        this,
        1,
        Intent(this, MainActivity::class.java),
        PendingIntent.FLAG_UPDATE_CURRENT or PendingIntent.FLAG_IMMUTABLE,
    )

    private fun buildNotification(text: String): Notification {
        val sendClipIntent = PendingIntent.getActivity(
            this,
            2,
            Intent(this, ClipboardGrabActivity::class.java).apply {
                addFlags(Intent.FLAG_ACTIVITY_NEW_TASK)
            },
            PendingIntent.FLAG_UPDATE_CURRENT or PendingIntent.FLAG_IMMUTABLE,
        )
        val sendClipAction = Notification.Action.Builder(
            Icon.createWithResource(this, R.drawable.ic_clipboard),
            "Send Clipboard",
            sendClipIntent,
        ).build()

        return Notification.Builder(this, CHANNEL_ID)
            .setSmallIcon(R.drawable.ic_synk_mark)
            .setContentTitle("Synk")
            .setContentText(text)
            .setOngoing(true)
            .setContentIntent(openAppIntent())
            .addAction(sendClipAction)
            .build()
    }
}
