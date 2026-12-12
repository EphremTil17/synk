package aa.synk

import aa.synk.files.NoTransfers
import aa.synk.files.SynkTransferHub
import aa.synk.files.TransferHub
import aa.synk.nativebridge.NativeFiles
import aa.synk.nativebridge.SynkNative
import aa.synk.service.NetLocks
import aa.synk.service.Outbound
import aa.synk.trackpad.AccelPreset
import android.app.Application
import android.app.NotificationManager
import android.content.BroadcastReceiver
import android.content.Context
import android.content.Intent
import android.content.IntentFilter
import android.content.SharedPreferences
import android.os.Build
import org.json.JSONException
import org.json.JSONObject

/** A SAS pairing request waiting for the user's decision. */
data class PairingInfo(val hostName: String, val sasCode: String, val fingerprintShort: String)

/**
 * Process-scoped state shared by the UI, the foreground service and the headless entry points:
 * the Rust engine (started lazily by [ensureEngine]), the in-memory unlock state, settings,
 * the current link state, the Wi-Fi locks and the transfer list.
 */
class SynkApp : Application() {

    @Volatile
    var isSessionUnlocked: Boolean = false
        private set

    lateinit var prefs: SharedPreferences
        private set

    lateinit var netLocks: NetLocks
        private set

    /** Name of the connected PC, or null. Maintained by the foreground service from engine events. */
    @Volatile
    var connectedHost: String? = null

    @Volatile
    var pendingPairing: PairingInfo? = null

    /**
     * Whether the trackpad's keyboard is in private mode (no voice typing). It is not saved:
     * tab switches and rotation keep it, and each fresh open of the app resets it to off.
     */
    @Volatile
    var privateKeyboard: Boolean = false

    /** Set when engine events arrived while no UI was attached, so the UI refreshes on resume. */
    @Volatile
    var uiStale: Boolean = false

    /**
     * Set by the foreground service: called when the user starts a connect, so a pending
     * automatic reconnect is cancelled and cannot replace the user's attempt.
     */
    @Volatile
    var onUserConnect: (() -> Unit)? = null

    /** Text and clipboard images ("Send to PC", clipboard grab, shared text) go through this. */
    val outbound: Outbound by lazy { Outbound(this) }

    /** Files and folders in both directions: the service feeds it, the share sheet sends through it. */
    lateinit var hub: SynkTransferHub
        private set

    /** The Files tab and Settings reach the transfer engine through this; [hub] from start-up. */
    var transfers: TransferHub = NoTransfers

    private var engineReady = false

    /** Whether the engine is running now (it is not started by asking). */
    val engineRunning: Boolean get() = engineReady
    private var nativeMissing = false

    private val keyguardReceiver = object : BroadcastReceiver() {
        override fun onReceive(context: Context?, intent: Intent?) {
            when (intent?.action) {
                Intent.ACTION_SCREEN_OFF -> if (relockOnScreenOff) lockSession()
                Intent.ACTION_USER_PRESENT -> markUnlocked()
            }
        }
    }

    var receiveWinClipboardEnabled: Boolean
        get() = prefs.getBoolean("receive_win_clip", true)
        set(value) {
            prefs.edit().putBoolean("receive_win_clip", value).apply()
            if (engineReady) SynkNative.setClipboardReceive(value)
        }

    var relockOnScreenOff: Boolean
        get() = prefs.getBoolean("relock_screen_off", true)
        set(value) = prefs.edit().putBoolean("relock_screen_off", value).apply()

    var debugLoggingEnabled: Boolean
        get() = prefs.getBoolean("debug_logging", false)
        set(value) {
            prefs.edit().putBoolean("debug_logging", value).apply()
            if (engineReady) SynkNative.setDebugLogging(value)
        }

    var pointerAccel: Boolean
        get() = prefs.getBoolean("pointer_accel", true)
        set(value) = prefs.edit().putBoolean("pointer_accel", value).apply()

    var pointerAccelPreset: AccelPreset
        get() = AccelPreset.entries.firstOrNull { it.name == prefs.getString("pointer_accel_preset", null) } ?: AccelPreset.BALANCED
        set(value) = prefs.edit().putString("pointer_accel_preset", value.name).apply()

    var lastHostIp: String?
        get() = prefs.getString("last_host_ip", null)
        private set(value) = prefs.edit().putString("last_host_ip", value).apply()

    var lastHostPort: Int
        get() = prefs.getInt("last_host_port", 41721)
        private set(value) = prefs.edit().putInt("last_host_port", value).apply()

    /** Whether the foreground service was started and has not given up since; read after a reboot. */
    var serviceWanted: Boolean
        get() = prefs.getBoolean("service_wanted", false)
        set(value) = prefs.edit().putBoolean("service_wanted", value).apply()

    // Where the last connect() was aimed; becomes the last host once the connection is up.
    private var attemptIp: String? = null
    private var attemptPort: Int = 41721

    override fun onCreate() {
        super.onCreate()
        prefs = getSharedPreferences("synk_prefs", MODE_PRIVATE)
        netLocks = NetLocks(this)
        hub = SynkTransferHub(this)
        transfers = hub
        getSystemService(NotificationManager::class.java)?.deleteNotificationChannel("synk_tips")
        registerReceiver(
            keyguardReceiver,
            IntentFilter().apply {
                addAction(Intent.ACTION_SCREEN_OFF)
                addAction(Intent.ACTION_USER_PRESENT)
            },
        )
    }

    /**
     * Starts the Rust engine the first time something needs it (the service, the UI, a share or
     * a clipboard push), not on every process start. Safe to call repeatedly from any thread.
     */
    @Synchronized
    fun ensureEngine(): Boolean {
        if (engineReady) return true
        // A library that failed to load never loads later, and the class that tried is unusable.
        if (nativeMissing) return false
        val deviceName = "${Build.MANUFACTURER} ${Build.MODEL}".trim()
        engineReady = try {
            SynkNative.initEngine(filesDir.absolutePath, cacheDir.absolutePath, deviceName)
        } catch (_: LinkageError) {
            nativeMissing = true
            false
        }
        if (engineReady) {
            SynkNative.setFileStore(NativeFiles(hub.store))
            SynkNative.setFilesReceive(hub.receiveFiles)
            SynkNative.setClipboardReceive(receiveWinClipboardEnabled)
            if (debugLoggingEnabled) SynkNative.setDebugLogging(true)
        }
        return engineReady
    }

    @Synchronized
    fun shutdownEngine() {
        if (!engineReady) return
        engineReady = false
        SynkNative.shutdownEngine()
    }

    /**
     * Starts a connection to a PC and remembers it as the reconnect target once connected.
     * A [userInitiated] connect (the default) also cancels any pending automatic reconnect.
     */
    fun connect(ip: String, port: Int, pairingMode: Boolean, userInitiated: Boolean = true) {
        if (!ensureEngine()) return
        if (userInitiated) onUserConnect?.invoke()
        attemptIp = ip
        attemptPort = port
        SynkNative.connectHost(ip, port, pairingMode)
    }

    /** Called by the service when the engine reports a connection. */
    fun onConnected() {
        attemptIp?.let {
            lastHostIp = it
            lastHostPort = attemptPort
        }
    }

    /** Whether the PC connected last is still one this phone is paired with. */
    fun lastHostIsPaired(): Boolean {
        val ip = lastHostIp ?: return false
        if (!ensureEngine()) return false
        val trusted = try {
            JSONObject(SynkNative.getSnapshotJson()).optJSONArray("trusted_hosts")
        } catch (_: JSONException) {
            null
        } ?: return false
        return (0 until trusted.length()).any { trusted.optJSONObject(it)?.optString("ip") == ip }
    }

    fun forgetLastHost() {
        prefs.edit().remove("last_host_ip").remove("last_host_port").apply()
        attemptIp = null
    }

    fun markUnlocked() {
        isSessionUnlocked = true
    }

    fun lockSession() {
        isSessionUnlocked = false
    }
}
