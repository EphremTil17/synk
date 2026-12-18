package aa.synk.service

import android.content.Context
import android.content.pm.PackageManager
import android.net.ConnectivityManager
import android.net.NetworkCapabilities
import android.os.Build
import java.net.Inet4Address
import java.net.NetworkInterface
import java.net.SocketException

/**
 * Reads [NetFacts] from Android using public SDK APIs only. No public Android SDK API reports
 * system tethering state on API 30–37 (`TetheringManager` and `WifiManager.isWifiApEnabled` are
 * system/hidden APIs). Instead, a hotspot or tether is detected as an interface from
 * [NetworkInterface.getNetworkInterfaces] that is up, non-loopback, has a site-local IPv4 address,
 * carries a known Android tethering name (`wlan*`, `swlan*`, `softap*`, `ap[0-9_]*`, `rndis*`,
 * `ncm*`, `usb*`, `bt-pan`), and is not owned by any network's [android.net.LinkProperties]
 * (interface name or route interfaces). Non-tethering interfaces (VPN `tun*`, IMS `rmnet_data*`,
 * stacked CLAT `v4-*`, Wi-Fi Direct `p2p*`, other profiles' tunnels) are rejected by the allowlist.
 */
class NetworkProbe(context: Context) {

    companion object {
        const val LOCAL_NETWORK_PERMISSION = "android.permission.ACCESS_LOCAL_NETWORK"
        const val LOCAL_NETWORK_PERMISSION_SDK = 37

        /** Whether an interface with these properties is one this phone serves as a hotspot or tether. */
        fun isTether(name: String, up: Boolean, loopback: Boolean, privateIpv4: Boolean, ownedByNetworks: Set<String>): Boolean =
            up && !loopback && privateIpv4 && name !in ownedByNetworks && isTetherName(name)

        private fun isTetherName(name: String): Boolean =
            name == "bt-pan" ||
                name.startsWith("wlan") ||
                name.startsWith("swlan") ||
                name.startsWith("softap") ||
                (name.startsWith("ap") && name.length > 2 && (name[2].isDigit() || name[2] == '_')) ||
                name.startsWith("rndis") ||
                name.startsWith("ncm") ||
                name.startsWith("usb")
    }

    private val app = context.applicationContext
    private val cm = app.getSystemService(ConnectivityManager::class.java)

    fun facts(): NetFacts {
        var local = false
        var vpn = false
        val owned = HashSet<String>()

        @Suppress("DEPRECATION") // allNetworks is the one call that lists networks without a callback
        val networks = cm?.allNetworks.orEmpty()
        for (network in networks) {
            cm?.getLinkProperties(network)?.let { lp ->
                lp.interfaceName?.let(owned::add)
                lp.routes.mapNotNull { it.`interface` }.forEach(owned::add)
            }
            val caps = cm?.getNetworkCapabilities(network) ?: continue
            when {
                caps.hasTransport(NetworkCapabilities.TRANSPORT_VPN) -> vpn = true
                caps.hasTransport(NetworkCapabilities.TRANSPORT_WIFI) || caps.hasTransport(NetworkCapabilities.TRANSPORT_ETHERNET) -> local = true
            }
        }
        val permitted = Build.VERSION.SDK_INT < LOCAL_NETWORK_PERMISSION_SDK ||
            app.checkSelfPermission(LOCAL_NETWORK_PERMISSION) == PackageManager.PERMISSION_GRANTED
        return NetFacts(localNetwork = local, hotspot = hotspotOn(owned), vpn = vpn, permitted = permitted)
    }

    private fun hotspotOn(owned: Set<String>): Boolean {
        val interfaces = try {
            NetworkInterface.getNetworkInterfaces() ?: return false
        } catch (_: SocketException) {
            return false
        }
        for (nif in interfaces) {
            val (up, loopback) = try {
                nif.isUp to nif.isLoopback
            } catch (_: SocketException) {
                continue
            }
            val privateIpv4 = nif.inetAddresses.asSequence().any { it is Inet4Address && it.isSiteLocalAddress }
            if (isTether(nif.name, up, loopback, privateIpv4, owned)) return true
        }
        return false
    }
}
