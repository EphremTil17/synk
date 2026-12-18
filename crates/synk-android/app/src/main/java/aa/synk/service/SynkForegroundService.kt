package aa.synk.service

import aa.synk.ConnectHelp
import aa.synk.HostNotice
import aa.synk.PairingInfo
import aa.synk.R
import aa.synk.SynkApp
import aa.synk.clipboard.ClipboardGrabActivity
import aa.synk.clipboard.IncomingClipboard
import aa.synk.nativebridge.SynkNative
import aa.synk.trackpad.Buttons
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
 * - reconnecting to the last host after a timeout or error, with backoff, and immediately when a
 *   Wi-Fi or Ethernet network comes back or the PC is heard (at its address, old or new);
 * - feeding the pairing retry and the "no PC found" watch behind [SynkApp.connectHelp];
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
        private const val LISTENING = "Looking for your PC on this network"
        private const val NOT_CONNECTED = "Not connected · Open Synk to connect"
        private const val NO_LOCAL_NETWORK = "No local network"

        /**
         * Ongoing notification line that is true in the current link, reconnect and network state.
         * [inUse]: the last PC said it is connected to another phone.
         */
        fun notificationText(
            connectedHost: String?,
            reconnecting: Boolean,
            noLocalNetwork: Boolean,
            lastHostName: String? = null,
            inUse: Boolean = false,
        ): String = when {
            !connectedHost.isNullOrBlank() -> "Connected to $connectedHost"
            noLocalNetwork -> NO_LOCAL_NETWORK
            reconnecting && inUse -> "${lastHostName?.takeIf { it.isNotBlank() } ?: "Your PC"} is connected to another phone"
            reconnecting -> if (!lastHostName.isNullOrBlank()) "Looking for $lastHostName" else LISTENING
            else -> NOT_CONNECTED
        }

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
    private val hostsGate = RefreshGate(HOSTS_REFRESH_MS, SystemClock::elapsedRealtime)
    private val noticeGate = HostNoticeGate()
    private lateinit var app: SynkApp
    private var engineUp = false
    private var reconnect: Runnable? = null
    private var mismatchToasted = false
    private var networkCallback: ConnectivityManager.NetworkCallback? = null
    private var seenEndpoints = emptyMap<String, Pair<String, Int>>()
    private lateinit var auto: AutoConnect

    override fun onCreate() {
        super.onCreate()
        app = application as SynkApp
        auto = AutoConnect(
            hostStatus = app.hostStatus,
            nowMs = SystemClock::elapsedRealtime,
            lastHost = { app.lastHostIp?.let { HostFollow.Endpoint(it, app.lastHostPort) } },
            lastHostId = { app.lastHostId },
            connected = { app.connectedHost != null },
            schedule = ::scheduleReconnect,
            connect = { owner, target ->
                mismatchToasted = false
                app.connect(target.ip, target.port, false, owner = owner, deviceId = app.lastHostId)
            },
        )
        createNotificationChannel()
        try {
            startForeground(NOTIF_ID, buildNotification(NOT_CONNECTED), ServiceInfo.FOREGROUND_SERVICE_TYPE_CONNECTED_DEVICE)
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
        app.onHelpChanged = ::refreshNotification
        registerNetworkCallback()
        Thread(::pumpEvents, "synk-events").apply {
            isDaemon = true
            start()
        }

        // After a process restart, rejoin the PC that was connected last.
        if (app.lastHostIp != null) auto.resume()
        refreshNotification()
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
        app.onHelpChanged = null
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
                    // Only a visible MainActivity shows latency. A burst of beacons is one refresh
                    // at most every HOSTS_REFRESH_MS, also without a UI, so a PC that moved is followed.
                    "LatencySample" -> if (uiEventListener != null) main.post { onEvent(event) }
                    "HostNotice" -> {
                        val notice = HostNotice.of(event.optInt("input_block", HostNotice.UAC_PROMPT), event.optBoolean("helper_on"))
                        noticeGate.deliver(notice, { main.post(it) }) { next ->
                            if (app.link.onHostNotice(next.inputBlock, next.helperOn)) app.announce(SynkApp.HOST_NOTICE_CHANGED)
                        }
                    }
                    "HostsChanged" -> hostsGate.request()?.let { delay ->
                        main.postDelayed({
                            hostsGate.ran()
                            onEvent(event)
                        }, delay)
                    }
                    else -> {
                        if (event.optString("type") == "Disconnected") noticeGate.reset()
                        val token = app.attempts.current
                        main.post { onEvent(event, token) }
                    }
                }
            } catch (_: RuntimeException) {
                // One bad event must not stop the stream.
            }
        }
    }

    private fun onEvent(event: JSONObject, token: AttemptToken? = null) {
        val fields = JsonFields(event)
        val type = fields.string("type")
        if (type == "Connected" && token != null && app.attempts.onConnected(token) == null) return
        if (type == "Disconnected" && token != null && app.attempts.current != null && app.attempts.current != token && app.connectedHost == null) return
        if (app.link.onEvent(type, fields)) app.announce(SynkApp.HOST_NOTICE_CHANGED)
        when (type) {
            "Connected" -> {
                if (token == null) app.attempts.onConnected(null)
                val host = event.optString("host_name", "Windows PC")
                val hostIp = event.optString("host_ip")
                app.connectedHost = host
                app.onConnected(hostIp, host)
                auto.onConnected(app.lastHostId, hostIp)
                app.pairingRetry.cancel()
                app.detectWatch.onConnected()
                app.netLocks.setConnected(true)
                mismatchToasted = false
                refreshNotification()
                app.outbound.flush()
                app.hub.onConnected(host)
            }
            "Disconnected" -> {
                val code = event.optString("code")
                // A drag or pinch in progress must not carry its held button into the next session.
                Buttons.state.releaseAll()
                val previousHost = app.connectedHost
                app.connectedHost = null
                app.netLocks.setConnected(false)
                app.attempts.onDisconnected(token, code)
                app.hub.onDisconnected()
                if (code == "user") app.forgetLastHost()
                if (code == "replaced") {
                    val msg = app.hostStatus.markReplaced(app.lastHostId, app.lastHostIp, previousHost.orEmpty(), SystemClock.elapsedRealtime())
                    showToast(msg)
                }
                if (code == "host_closed") toastError(code, event.optString("reason"))
                auto.onDisconnected(code)
                refreshNotification()
            }
            "HostsChanged" -> onHostsChanged()
            "PairingPrompt" -> {
                // The PC is in pairing mode now: the retry's attempt got through.
                app.pairingRetry.cancel()
                app.pendingPairing = PairingInfo(
                    hostName = event.optString("host_name", "Windows PC"),
                    sasCode = event.optString("sas_code", "------"),
                    fingerprintShort = event.optString("fingerprint_short", ""),
                )
            }
            "PairingResolved" -> app.pendingPairing = null
            "IncomingTransfer", "TransferProgress", "TransferAsked", "TransferUnavailable" -> app.hub.onEngineEvent(event)
            "TransferStatus" -> if (!app.hub.onEngineEvent(event) && event.optString("state") == "failed") {
                // A clipboard image: it has no row, so a failure is a toast.
                val reason = event.optString("reason")
                showToast("Transfer failed: ${event.optString("file_name")}${if (reason.isBlank()) "" else " ($reason)"}")
            }
            "Error" -> {
                val (code, message) = ErrorText.read(fields)
                val connected = app.connectedHost != null
                if (!ReconnectPolicy.endsConnectAttempt(code)) {
                    if (ReconnectPolicy.shouldToast(code, automaticAttempt = false)) toastError(code, message)
                } else if (token != null) {
                    when (val owner = app.attempts.onError(token, code)) {
                        null -> {}
                        AttemptOwner.PAIRING_RETRY -> {
                            app.pairingRetry.onEngineError(code)
                            if (!connected && app.pairingRetry.state != null) {
                                app.detectWatch.onAttemptFailed(network = code == "io")
                            }
                        }
                        AttemptOwner.USER_CONNECT -> {
                            if (!connected) app.detectWatch.onAttemptFailed(network = code == "io")
                            if (code == "pairing_closed") {
                                startPairingRetry()
                                if (ReconnectPolicy.shouldToast(code, automaticAttempt = false, shownAsHelp = app.connectHelp is ConnectHelp.PairingClosed)) {
                                    toastError(code, message)
                                }
                            } else if (ReconnectPolicy.shouldToast(code, automaticAttempt = false)) {
                                toastError(code, message)
                            }
                        }
                        AttemptOwner.BEACON_FOLLOW, AttemptOwner.AUTO_RECONNECT, AttemptOwner.CONNECT_FOR_SEND -> {
                            val failure = auto.onAttemptFailed(owner, code, message, app.attemptTargetId ?: app.lastHostId, app.attemptAddress?.first)
                            if (failure.hostStatusChanged) app.announce(SynkApp.HOST_STATUS_CHANGED)
                            if (failure.countsAsMiss && !connected) app.detectWatch.onAttemptFailed(network = code == "io")
                            if (failure.toast) toastError(code, message)
                            refreshNotification()
                        }
                    }
                } else if (app.pairingRetry.onEngineError(code)) {
                    if (!connected && app.pairingRetry.state != null) {
                        app.detectWatch.onAttemptFailed(network = code == "io")
                    }
                } else {
                    if (!connected) app.detectWatch.onAttemptFailed(network = code == "io")
                    if (code == "pairing_closed") {
                        startPairingRetry()
                        if (ReconnectPolicy.shouldToast(code, automaticAttempt = false, shownAsHelp = app.connectHelp is ConnectHelp.PairingClosed)) {
                            toastError(code, message)
                        }
                    } else if (ReconnectPolicy.shouldToast(code, automaticAttempt = false)) {
                        toastError(code, message)
                    }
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

    // The PC refused a pairing because it is not in pairing mode: retry quietly while the user opens it there.
    private fun startPairingRetry() {
        val (ip, port) = app.attemptAddress ?: return
        if (!app.consumeAttemptPairing()) return
        val name = discovered().firstOrNull { it.ip == ip }?.name?.ifEmpty { ip } ?: ip
        app.pairingRetry.start(PairingRetry.Target(ip, port, name))
    }

    private fun discovered(): List<HostFollow.Seen> {
        val hosts = try {
            JSONObject(SynkNative.getSnapshotJson()).optJSONArray("discovered_hosts")
        } catch (_: JSONException) {
            null
        } ?: return emptyList()
        return (0 until hosts.length()).mapNotNull { hosts.optJSONObject(it) }.map {
            HostFollow.Seen(
                deviceId = it.optString("device_id"),
                ip = it.optString("ip"),
                port = it.optInt("control_port"),
                trusted = it.optBoolean("is_trusted"),
                compatible = it.optString("update_needed").isEmpty(),
                name = it.optString("device_name", "your PC"),
            )
        }
    }

    private fun onHostsChanged() {
        val seen = discovered()
        val targetId = app.lastHostId
        val targetIp = app.attemptAddress?.first
        val targetBeacon = seen.any { host ->
            val isTarget = if (targetId != null) host.deviceId == targetId else targetIp != null && host.ip == targetIp
            isTarget && seenEndpoints[host.deviceId] != (host.ip to host.port)
        }
        seenEndpoints = seen.associate { it.deviceId to (it.ip to it.port) }
        app.detectWatch.onHosts(seen.size, targetBeacon)
        if (auto.onHosts(seen, idle = app.connectedHost == null && !app.attempts.inFlight && app.pairingRetry.state == null)) {
            app.announce(SynkApp.HOST_STATUS_CHANGED)
        }
    }

    private fun scheduleReconnect(delayMs: Long?) {
        cancelReconnect()
        if (delayMs == null) return
        val task = Runnable {
            reconnect = null
            auto.attempt(AttemptOwner.AUTO_RECONNECT)
        }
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
        auto.onUserConnect()
        mismatchToasted = false
        refreshNotification()
    }

    // Something is waiting in Outbound: connect now instead of after the backoff, even if an
    // earlier failure had stopped the automatic reconnect. Nothing happens while an attempt or a
    // session is already there.
    private fun connectForSend() {
        if (app.connectedHost != null || app.attempts.inFlight) return
        auto.connectForSend()
        refreshNotification()
    }

    private fun registerNetworkCallback() {
        val cm = getSystemService(ConnectivityManager::class.java) ?: return
        val callback = object : ConnectivityManager.NetworkCallback() {
            override fun onAvailable(network: Network) {
                main.post {
                    app.detectWatch.refresh()
                    refreshNotification()
                    if (app.connectedHost == null && !app.attempts.inFlight && app.pairingRetry.state == null) {
                        auto.onNetworkAvailable()
                    }
                }
            }

            override fun onLost(network: Network) {
                main.post {
                    app.detectWatch.refresh()
                    refreshNotification()
                }
            }
        }
        // Any Wi-Fi or Ethernet network, also one without internet access (a router with no uplink is a fine LAN).
        val request = NetworkRequest.Builder()
            .addTransportType(NetworkCapabilities.TRANSPORT_WIFI)
            .addTransportType(NetworkCapabilities.TRANSPORT_ETHERNET)
            .removeCapability(NetworkCapabilities.NET_CAPABILITY_INTERNET)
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
            NotificationChannel(CHANNEL_ID, "Synk Link", NotificationManager.IMPORTANCE_LOW).apply {
                description = "Keeps Synk connected to your Windows PC on your Wi-Fi or this phone's hotspot"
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

    private fun refreshNotification() {
        val noLocal = app.connectedHost == null &&
            (app.detectWatch.reason == ConnectHelp.Reason.NO_LOCAL_NETWORK || !app.hasLocalNetwork())
        updateNotification(auto.notificationText(app.connectedHost, noLocal, app.lastHostName))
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
