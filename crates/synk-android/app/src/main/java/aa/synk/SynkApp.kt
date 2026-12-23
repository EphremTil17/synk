package aa.synk

import aa.synk.clipboard.UriPolicy
import aa.synk.files.NoTransfers
import aa.synk.files.SynkTransferHub
import aa.synk.files.TransferHub
import aa.synk.nativebridge.NativeFiles
import aa.synk.nativebridge.SynkNative
import aa.synk.service.AttemptOwner
import aa.synk.service.AttemptToken
import aa.synk.service.AttemptTracker
import aa.synk.service.CrashCapture
import aa.synk.service.DetectWatch
import aa.synk.service.ErrorText
import aa.synk.service.EventFields
import aa.synk.service.HandlerTicker
import aa.synk.service.HostStatus
import aa.synk.service.HotspotSettings
import aa.synk.service.JsonFields
import aa.synk.service.NetLocks
import aa.synk.service.NetworkProbe
import aa.synk.service.Outbound
import aa.synk.service.PairingRetry
import aa.synk.service.SynkForegroundService
import aa.synk.trackpad.AccelPreset
import android.app.Activity
import android.app.Application
import android.app.NotificationManager
import android.content.ActivityNotFoundException
import android.content.BroadcastReceiver
import android.content.ClipData
import android.content.ComponentName
import android.content.Context
import android.content.Intent
import android.content.IntentFilter
import android.content.SharedPreferences
import android.content.pm.PackageManager
import android.net.Uri
import android.os.Build
import android.os.Bundle
import android.os.Handler
import android.os.Looper
import android.provider.Settings
import android.widget.Toast
import androidx.core.content.FileProvider
import androidx.core.content.edit
import org.json.JSONException
import org.json.JSONObject
import java.io.File
import java.time.Instant

/** A SAS pairing request waiting for the user's decision. */
data class PairingInfo(val hostName: String, val sasCode: String, val fingerprintShort: String)

/**
 * Process-scoped state shared by the UI, the foreground service and the headless entry points:
 * the Rust engine (started lazily by [ensureEngine]), the in-memory unlock state, settings,
 * the current link state, the Wi-Fi locks and the transfer list, the connection help shown when no
 * PC can be paired or found ([connectHelp]) and the crash report the last run left
 * ([pendingCrashReport]).
 */
class SynkApp : Application() {

    @Volatile
    var isSessionUnlocked: Boolean = false
        private set

    lateinit var prefs: SharedPreferences
        private set

    /** Page layout and gesture choices made in the app's screens. */
    val choices: Choices by lazy { Choices(prefs) }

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
     * automatic reconnect is cancelled and cannot replace the user's attempt, and when the last PC
     * is forgotten, so nothing keeps looking for it.
     */
    @Volatile
    var onStopReconnecting: (() -> Unit)? = null

    /** Set by the foreground service: called when something waits to be sent and pairing no longer holds it up. */
    @Volatile
    var onConnectForSend: (() -> Unit)? = null

    /** Set by the foreground service: called when [connectHelp] changes so the notification stays truthful. */
    @Volatile
    var onHelpChanged: (() -> Unit)? = null

    /**
     * Why the phone cannot pair with or find a PC right now, for the UI to explain. Changes are
     * announced to the UI listener as a `{"type":"ConnectHelpChanged"}` event. Main thread only.
     */
    var connectHelp: ConnectHelp = ConnectHelp.None
        private set

    /** Per-PC busy/replaced status shown on Devices and automatic-attempt cooldown. Main thread only. */
    val hostStatus = HostStatus()

    /** The PC's state and version, from engine events; see [hostNotice] and [pcIsNewer]. Main thread only. */
    val link = LinkFacts(BuildConfig.VERSION_NAME)

    /** The connected PC's Synk version, when its engine says (0.5.0 on); null otherwise. */
    val hostAppVersion: String? get() = link.hostAppVersion

    /** Whether the connected PC runs a newer Synk than this app (false when unknown). */
    val pcIsNewer: Boolean get() = link.pcIsNewer

    /**
     * What the connected PC says about its input (blocked by an administrator window, a UAC
     * prompt, the lock screen); null until it says something and after a disconnect. Changes are
     * announced to the UI listener as a `{"type":"HostNoticeChanged"}` event.
     */
    val hostNotice: HostNotice? get() = link.hostNotice

    /** Whether the connected PC's notice about text garbled in Notepad is open; announced like [hostNotice]. */
    val notepadTip: Boolean get() = link.notepadTip

    /** The crash report the last run left (files/crash.txt), or null; see [shareCrashReport]. */
    var pendingCrashReport: File? = null
        private set

    /** The quiet pairing retry after `pairing_closed`; the service feeds it engine events. */
    lateinit var pairingRetry: PairingRetry
        private set

    /** Tracks the single connection attempt currently in flight and who started it. */
    lateinit var attempts: AttemptTracker
        private set

    /** Watches for "no PC found" while the user is looking; the service feeds it engine events. */
    lateinit var detectWatch: DetectWatch
        private set

    private lateinit var networkProbe: NetworkProbe

    private lateinit var crashCapture: CrashCapture

    // Short commit of this build, from the engine once it runs; in the crash report header.
    @Volatile
    private var buildCommit = ""

    private var resumedActivity: Activity? = null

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
        set(value) {
            prefs.edit().putBoolean("relock_screen_off", value).apply()
            if (value) hub.clearNotifications()
        }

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

    val lastHostIp: String?
        get() = prefs.getString("last_host_ip", null)

    val lastHostPort: Int
        get() = prefs.getInt("last_host_port", 41721)

    /** Whether the foreground service was started and has not given up since; read after a reboot. */
    var serviceWanted: Boolean
        get() = prefs.getBoolean("service_wanted", false)
        set(value) = prefs.edit().putBoolean("service_wanted", value).apply()

    /** Device id of the PC connected last, so it can be followed to a new address. */
    val lastHostId: String?
        get() = prefs.getString("last_host_id", null)

    /** Name of the PC connected last, shown while reconnecting to it. */
    val lastHostName: String?
        get() = prefs.getString("last_host_name", null)

    // Where the last connect() was aimed; becomes the last host once the connection is up.
    private var attemptIp: String? = null
    private var attemptPort: Int = 41721
    private var attemptDeviceId: String? = null

    // The JNI connect [connect] calls; a JVM test replaces it to read the flags without the native library.
    internal var nativeConnect: (ip: String, port: Int, pairingMode: Boolean, userInitiated: Boolean) -> Long =
        { ip, port, pairingMode, userInitiated -> SynkNative.connectHost(ip, port, pairingMode, userInitiated) }

    // Whether something waits to be sent to the last PC, which is still paired; replaced in JVM tests.
    internal var sendWaiting: () -> Boolean = { (outbound.waiting || hub.waiting) && lastHostIsPaired() }

    internal var nativeCancelRetry: (Long) -> Unit = { SynkNative.cancelPairingAttempt(it) }
    private var generation: Long? = null

    /** Whether the last connect() asked to pair. */
    var attemptPairing: Boolean = false
        private set

    /** Where the last connect() was aimed, or null. */
    val attemptAddress: Pair<String, Int>? get() = attemptIp?.let { it to attemptPort }

    /** Device id the last connect() was aimed at, or null. */
    val attemptTargetId: String? get() = attemptDeviceId

    override fun onCreate() {
        super.onCreate()
        crashCapture = CrashCapture(File(filesDir, "crash.txt"), ::crashHeader)
        pendingCrashReport = crashCapture.pending
        crashCapture.install()
        prefs = getSharedPreferences("synk_prefs", MODE_PRIVATE)
        val ticker = HandlerTicker(Handler(Looper.getMainLooper()))
        attempts = AttemptTracker { replaced ->
            if (replaced.owner == AttemptOwner.PAIRING_RETRY) pairingRetry.cancel(swallowInFlight = false)
        }
        pairingRetry = PairingRetry(
            ticker,
            connect = { connect(it.ip, it.port, pairingMode = true, owner = AttemptOwner.PAIRING_RETRY) },
            onChange = ::helpChanged,
            onExpired = {
                Toast.makeText(this, ErrorText.notPaired(it.pcName), Toast.LENGTH_LONG).show()
                onPairingRetryEnded()
            },
        )
        networkProbe = NetworkProbe(this)
        detectWatch = DetectWatch(ticker, networkProbe::facts, ::helpChanged)
        netLocks = NetLocks(this)
        netLocks.onSearchingChanged = detectWatch::setSearching
        registerActivityLifecycleCallbacks(ResumedActivity())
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
            buildCommit = try {
                readBuildCommit(JsonFields(JSONObject(SynkNative.getSnapshotJson())))
            } catch (_: JSONException) {
                ""
            }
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
     * A [AttemptOwner.USER_CONNECT] connect (the default) also cancels any pending automatic
     * reconnect and pairing retry. One that the engine refuses to start (an address it can't use)
     * leaves the session that is up and its reconnecting as they are.
     */
    fun connect(
        ip: String,
        port: Int,
        pairingMode: Boolean,
        owner: AttemptOwner = AttemptOwner.USER_CONNECT,
        deviceId: String? = null,
    ): AttemptToken? {
        if (!ensureEngine()) return null
        if (owner == AttemptOwner.USER_CONNECT) pairingRetry.cancel()
        attemptIp = ip
        attemptPort = port
        attemptDeviceId = deviceId
        attemptPairing = pairingMode
        detectWatch.onAttemptStarted()
        return attempts.start(owner, ip, port, pairingMode) { address, portNumber, pairing, userInitiated ->
            val started = nativeConnect(address, portNumber, pairing, userInitiated)
            generation = started
            if (owner == AttemptOwner.USER_CONNECT && (started != 0L || connectedHost == null)) onStopReconnecting?.invoke()
        }
    }

    /** Called by the service when the engine reports a connection to [hostName] at [hostIp]. */
    fun onConnected(hostIp: String, hostName: String, hostId: String) {
        attemptDeviceId = null
        attemptPairing = false
        prefs.edit {
            putString("last_host_id", hostId.takeIf { it.isNotBlank() })
            putString("last_host_name", hostName.takeIf { it.isNotBlank() })
            putString("last_host_ip", hostIp.ifBlank { attemptIp })
            putInt("last_host_port", attemptPort)
        }
    }

    /** Stops the quiet pairing retry (the user cancelled it). */
    fun cancelPairingRetry() {
        if (attempts.isInFlight(AttemptOwner.PAIRING_RETRY)) {
            attemptPairing = false
            attempts.clear()
            generation?.let(nativeCancelRetry)
            generation = null
        }
        pairingRetry.cancel(swallowInFlight = true)
        onPairingRetryEnded()
    }

    /**
     * The quiet pairing retry, or an attempt of it, ended without a connection. Once nothing of it
     * is left, what was shared meanwhile and still waits is sent through a connect to the last PC.
     */
    fun onPairingRetryEnded() {
        if (connectedHost != null || attempts.inFlight || pairingRetry.state != null) return
        if (sendWaiting()) onConnectForSend?.invoke()
    }

    /** Whether the service handles engine [event]: one without a `generation`, or from the latest connect(). */
    internal fun acceptsEvent(event: EventFields): Boolean = event.long("generation").let { it == null || it == generation }

    internal fun consumeAttemptPairing(): Boolean = attemptPairing.also { attemptPairing = false }

    /** Opens Android's hotspot settings, or the nearest screen there is. Returns false when none opened. */
    fun openHotspotSettings(): Boolean {
        val from: Context = resumedActivity ?: this
        return HotspotSettings.open { screen ->
            val intent = Intent(screen.action).apply {
                if (screen.pkg != null && screen.cls != null) component = ComponentName(screen.pkg, screen.cls)
                if (from !is Activity) addFlags(Intent.FLAG_ACTIVITY_NEW_TASK)
            }
            try {
                from.startActivity(intent)
                true
            } catch (_: ActivityNotFoundException) {
                false
            } catch (_: SecurityException) {
                false
            }
        }
    }

    /**
     * Asks for Android's local-network permission (Android 17+): the system dialog while Android
     * still shows it, else Synk's page in Android settings, where it can be granted.
     */
    fun requestLocalNetworkPermission() {
        val permission = NetworkProbe.LOCAL_NETWORK_PERMISSION
        if (Build.VERSION.SDK_INT < NetworkProbe.LOCAL_NETWORK_PERMISSION_SDK || checkSelfPermission(permission) == PackageManager.PERMISSION_GRANTED) return
        val activity = resumedActivity
        if (activity != null && activity.shouldShowRequestPermissionRationale(permission)) {
            activity.requestPermissions(arrayOf(permission), REQUEST_LOCAL_NETWORK)
            return
        }
        val intent = Intent(Settings.ACTION_APPLICATION_DETAILS_SETTINGS, Uri.fromParts("package", packageName, null))
        try {
            (activity ?: this).startActivity(if (activity == null) intent.addFlags(Intent.FLAG_ACTIVITY_NEW_TASK) else intent)
        } catch (_: ActivityNotFoundException) {
            // No settings app to send the user to.
        }
    }

    /**
     * Opens the share sheet with the last crash report and the engine's bug report. Returns false
     * when there is no crash report. The report stays until [dismissCrashReport].
     */
    fun shareCrashReport(): Boolean {
        val crash = pendingCrashReport?.takeIf { it.isFile } ?: return false
        // Only files under logs/ can be shared (res/xml/file_paths.xml).
        val shared = File(filesDir, "logs/synk-crash.txt")
        try {
            shared.parentFile?.mkdirs()
            crash.copyTo(shared, overwrite = true)
        } catch (_: java.io.IOException) {
            return false
        }
        val files = listOfNotNull(shared, if (ensureEngine()) SynkNative.exportBugReport().takeIf { it.isNotEmpty() }?.let(::File) else null)
        val uris = ArrayList(files.map { FileProvider.getUriForFile(this, UriPolicy.OWN_AUTHORITY, it) })
        val send = Intent(Intent.ACTION_SEND_MULTIPLE).apply {
            type = "text/plain"
            putExtra(Intent.EXTRA_SUBJECT, "Synk Android crash report")
            putExtra(Intent.EXTRA_TEXT, "Synk closed unexpectedly. Attached: what happened, and Synk's diagnostic log (it never contains keys or clipboard text).")
            putParcelableArrayListExtra(Intent.EXTRA_STREAM, uris)
            clipData = ClipData.newRawUri("", uris.first()).apply { uris.drop(1).forEach { addItem(ClipData.Item(it)) } }
            addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION)
        }
        val from: Context = resumedActivity ?: this
        val chooser = Intent.createChooser(send, "Send Synk crash report").apply {
            if (from !is Activity) addFlags(Intent.FLAG_ACTIVITY_NEW_TASK)
        }
        return try {
            from.startActivity(chooser)
            true
        } catch (_: ActivityNotFoundException) {
            false
        }
    }

    /** Deletes the last crash report; the prompt does not come back. */
    fun dismissCrashReport() {
        crashCapture.dismiss()
        File(filesDir, "logs/synk-crash.txt").delete()
        pendingCrashReport = null
    }

    private fun helpChanged() {
        val next = pairingRetry.state ?: detectWatch.help ?: ConnectHelp.None
        if (next == connectHelp) return
        connectHelp = next
        onHelpChanged?.invoke()
        announce(CONNECT_HELP_CHANGED)
    }

    /** Whether this phone currently has Wi-Fi, Ethernet, or its own hotspot active. */
    fun hasLocalNetwork(): Boolean = networkProbe.facts().let { it.localNetwork || it.hotspot }

    /** Tells the UI listener that app state of [type] changed, or marks the UI stale when none listens. */
    fun announce(type: String) {
        val listener = SynkForegroundService.uiEventListener
        if (listener != null) listener(JSONObject().put("type", type)) else uiStale = true
    }

    private fun crashHeader(): String = listOf(
        "=== Synk Android crash report ===",
        "Version: ${BuildConfig.VERSION_NAME} (${BuildConfig.VERSION_CODE})",
        "Commit: ${buildCommit.ifEmpty { "unknown" }}",
        "Android: ${Build.VERSION.RELEASE} (API ${Build.VERSION.SDK_INT})",
        "Device: ${Build.MANUFACTURER} ${Build.MODEL}",
        "Time: ${Instant.now()}",
    ).joinToString("\n")

    private inner class ResumedActivity : ActivityLifecycleCallbacks {
        override fun onActivityResumed(activity: Activity) {
            resumedActivity = activity
        }

        override fun onActivityPaused(activity: Activity) {
            if (resumedActivity === activity) resumedActivity = null
        }

        override fun onActivityCreated(activity: Activity, savedInstanceState: Bundle?) = Unit

        override fun onActivityStarted(activity: Activity) = Unit

        override fun onActivityStopped(activity: Activity) = Unit

        override fun onActivitySaveInstanceState(activity: Activity, outState: Bundle) = Unit

        override fun onActivityDestroyed(activity: Activity) = Unit
    }

    companion object {
        /** The UI listener's event type when [connectHelp] changed. */
        const val CONNECT_HELP_CHANGED = "ConnectHelpChanged"

        /** The UI listener's event type when [hostNotice] or [notepadTip] changed. */
        const val HOST_NOTICE_CHANGED = "HostNoticeChanged"

        /** The UI listener's event type when [hostStatus] changed. */
        const val HOST_STATUS_CHANGED = "HostStatusChanged"
        private const val REQUEST_LOCAL_NETWORK = 43

        internal fun readBuildCommit(fields: EventFields): String = fields.string("build_commit")
    }

    /** Whether the PC connected last is still one this phone is paired with. */
    fun lastHostIsPaired(): Boolean {
        val id = lastHostId
        val ip = lastHostIp
        if (id == null && ip == null) return false
        if (!ensureEngine()) return false
        val trusted = try {
            JSONObject(SynkNative.getSnapshotJson()).optJSONArray("trusted_hosts")
        } catch (_: JSONException) {
            null
        } ?: return false
        return if (id != null) {
            (0 until trusted.length()).any { trusted.optJSONObject(it)?.optString("device_id") == id }
        } else {
            (0 until trusted.length()).any { trusted.optJSONObject(it)?.optString("ip") == ip }
        }
    }

    fun forgetLastHost() {
        prefs.edit {
            remove("last_host_ip")
            remove("last_host_port")
            remove("last_host_id")
            remove("last_host_name")
        }
        attemptIp = null
        attemptDeviceId = null
        onStopReconnecting?.invoke()
    }

    fun markUnlocked() {
        isSessionUnlocked = true
    }

    fun lockSession() {
        isSessionUnlocked = false
    }
}
