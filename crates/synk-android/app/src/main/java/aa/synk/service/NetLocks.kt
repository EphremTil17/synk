package aa.synk.service

import android.content.Context
import android.net.wifi.WifiManager

/**
 * Wi-Fi locks tied to what the user is doing, with no service round-trips:
 * - low-latency mode only while the trackpad is visible and a PC is connected;
 * - a multicast lock only while the devices list is visible and no PC is connected, which is
 *   when beacons from PCs on the LAN are needed.
 */
class NetLocks(context: Context) {

    private val wifi = context.applicationContext.getSystemService(Context.WIFI_SERVICE) as WifiManager

    private val lowLatency = wifi.createWifiLock(WifiManager.WIFI_MODE_FULL_LOW_LATENCY, "synk:trackpad").apply {
        setReferenceCounted(false)
    }
    private val multicast = wifi.createMulticastLock("synk:discovery").apply {
        setReferenceCounted(false)
    }

    private var trackpadVisible = false
    private var devicesVisible = false
    private var connected = false

    @Synchronized
    fun setTrackpadVisible(visible: Boolean) {
        trackpadVisible = visible
        refresh()
    }

    @Synchronized
    fun setDevicesVisible(visible: Boolean) {
        devicesVisible = visible
        refresh()
    }

    @Synchronized
    fun setConnected(value: Boolean) {
        connected = value
        refresh()
    }

    @Synchronized
    fun releaseAll() {
        trackpadVisible = false
        devicesVisible = false
        refresh()
    }

    private fun refresh() {
        hold(lowLatency, trackpadVisible && connected)
        hold(multicast, devicesVisible && !connected)
    }

    private fun hold(lock: WifiManager.WifiLock, wanted: Boolean) {
        if (wanted && !lock.isHeld) lock.acquire() else if (!wanted && lock.isHeld) lock.release()
    }

    private fun hold(lock: WifiManager.MulticastLock, wanted: Boolean) {
        if (wanted && !lock.isHeld) lock.acquire() else if (!wanted && lock.isHeld) lock.release()
    }
}
