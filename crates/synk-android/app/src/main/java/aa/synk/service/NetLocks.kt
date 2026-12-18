package aa.synk.service

import android.content.Context
import android.net.wifi.WifiManager
import android.os.Build
import android.os.PowerManager

/**
 * Wi-Fi and CPU locks tied to what the user is doing, with no service round-trips:
 * - low-latency mode only while the trackpad is visible and a PC is connected;
 * - a multicast lock only while the devices list or the trackpad (which links to it) is visible
 *   and no PC is connected, so a PC that moved address is already listed when the user looks;
 * - a partial wake lock while a file transfer is active and a PC is connected, so a transfer with
 *   the screen off does not stop when the phone sleeps; below Android 14 also a high-performance
 *   Wi-Fi lock, so Wi-Fi stays out of power save. From Android 14 that lock is silently turned into
 *   a low-latency one, which works only while the app is in front with the screen on, so it is
 *   not taken there.
 *
 * None of the locks is needed or harmful when the phone is the hotspot: a Wi-Fi lock without a
 * Wi-Fi connection does nothing. [onSearchingChanged] hears whether the user is looking for a PC
 * (the multicast condition).
 */
class NetLocks(context: Context) {

    companion object {
        fun lowLatencyWanted(trackpadVisible: Boolean, connected: Boolean) = trackpadVisible && connected

        fun multicastWanted(discoveryWanted: Boolean, connected: Boolean) = discoveryWanted && !connected

        fun transferWanted(transfersActive: Boolean, connected: Boolean) = transfersActive && connected

        /** Whether the high-performance Wi-Fi lock does what it says on Android [sdk]. */
        fun highPerfWifiWorks(sdk: Int) = sdk < Build.VERSION_CODES.UPSIDE_DOWN_CAKE
    }

    private val wifi = context.applicationContext.getSystemService(Context.WIFI_SERVICE) as WifiManager

    private val lowLatency = wifi.createWifiLock(WifiManager.WIFI_MODE_FULL_LOW_LATENCY, "synk:trackpad").apply {
        setReferenceCounted(false)
    }
    private val multicast = wifi.createMulticastLock("synk:discovery").apply {
        setReferenceCounted(false)
    }

    @Suppress("DEPRECATION")
    private val transferWifi = if (highPerfWifiWorks(Build.VERSION.SDK_INT)) {
        wifi.createWifiLock(WifiManager.WIFI_MODE_FULL_HIGH_PERF, "synk:transfer").apply {
            setReferenceCounted(false)
        }
    } else {
        null
    }
    private val transferCpu = (context.applicationContext.getSystemService(Context.POWER_SERVICE) as PowerManager)
        .newWakeLock(PowerManager.PARTIAL_WAKE_LOCK, "synk:transfer").apply {
            setReferenceCounted(false)
        }

    private var trackpadVisible = false
    private var discoveryWanted = false
    private var connected = false
    private var transfersActive = false
    private var searching = false

    /** Called on the caller's thread when [multicastWanted] turns on or off. */
    var onSearchingChanged: ((Boolean) -> Unit)? = null

    @Synchronized
    fun setTrackpadVisible(visible: Boolean) {
        trackpadVisible = visible
        refresh()
    }

    @Synchronized
    fun setDiscoveryWanted(wanted: Boolean) {
        discoveryWanted = wanted
        refresh()
    }

    @Synchronized
    fun setConnected(value: Boolean) {
        connected = value
        refresh()
    }

    @Synchronized
    fun setTransfersActive(active: Boolean) {
        transfersActive = active
        refresh()
    }

    @Synchronized
    fun releaseAll() {
        trackpadVisible = false
        discoveryWanted = false
        transfersActive = false
        refresh()
    }

    private fun refresh() {
        hold(lowLatency, lowLatencyWanted(trackpadVisible, connected))
        val nowSearching = multicastWanted(discoveryWanted, connected)
        hold(multicast, nowSearching)
        if (nowSearching != searching) {
            searching = nowSearching
            onSearchingChanged?.invoke(nowSearching)
        }
        val transferring = transferWanted(transfersActive, connected)
        transferWifi?.let { hold(it, transferring) }
        if (transferring && !transferCpu.isHeld) transferCpu.acquire() else if (!transferring && transferCpu.isHeld) transferCpu.release()
    }

    private fun hold(lock: WifiManager.WifiLock, wanted: Boolean) {
        if (wanted && !lock.isHeld) lock.acquire() else if (!wanted && lock.isHeld) lock.release()
    }

    private fun hold(lock: WifiManager.MulticastLock, wanted: Boolean) {
        if (wanted && !lock.isHeld) lock.acquire() else if (!wanted && lock.isHeld) lock.release()
    }
}
