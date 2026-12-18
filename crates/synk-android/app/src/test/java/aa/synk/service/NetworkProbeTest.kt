package aa.synk.service

import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test

class NetworkProbeTest {

    private val owned = setOf("wlan0", "rmnet_data1", "tun0")

    @Test
    fun anInterfaceNoNetworkOwnsWithAPrivateAddressIsAHotspot() {
        assertTrue(NetworkProbe.isTether("ap0", up = true, loopback = false, privateIpv4 = true, ownedByNetworks = owned))
        assertTrue(NetworkProbe.isTether("rndis0", up = true, loopback = false, privateIpv4 = true, ownedByNetworks = owned))
    }

    @Test
    fun theWifiCellularOrVpnInterfacesAreNot() {
        for (name in owned) assertFalse(NetworkProbe.isTether(name, up = true, loopback = false, privateIpv4 = true, ownedByNetworks = owned))
    }

    @Test
    fun downLoopbackWifiDirectOrAddresslessInterfacesAreNot() {
        assertFalse(NetworkProbe.isTether("ap0", up = false, loopback = false, privateIpv4 = true, ownedByNetworks = owned))
        assertFalse(NetworkProbe.isTether("lo", up = true, loopback = true, privateIpv4 = true, ownedByNetworks = owned))
        assertFalse(NetworkProbe.isTether("p2p-wlan0-0", up = true, loopback = false, privateIpv4 = true, ownedByNetworks = owned))
        assertFalse(NetworkProbe.isTether("dummy0", up = true, loopback = false, privateIpv4 = false, ownedByNetworks = owned))
    }

    @Test
    fun ac6OnlyTetheringInterfacesMatchNeverVpnImsClatOrOtherProfiles() {
        val wifiOnlyOwned = setOf("wlan0")
        val tetherNames = listOf("wlan1", "ap0", "ap_br_wlan2", "swlan0", "softap0", "rndis0", "ncm0", "usb0", "bt-pan")
        for (name in tetherNames) {
            assertTrue(
                "$name should be recognized as tethering",
                NetworkProbe.isTether(name, up = true, loopback = false, privateIpv4 = true, ownedByNetworks = wifiOnlyOwned),
            )
        }

        // Unowned non-tether interfaces (VPN of another profile, IMS, stacked CLAT, etc.) must never match.
        val nonTetherNames = listOf(
            "tun0", // VPN with 10.x (unowned / another profile)
            "tun1", // another profile's VPN interface
            "rmnet_data7", // IMS PDN with carrier private IPv4 or 192.0.0.x
            "v4-rmnet", // stacked 464XLAT cellular interface
            "v4-rmnet_data0", // stacked CLAT
            "v4-wlan0", // stacked CLAT over Wi-Fi
            "ccmni0", // cellular interface
            "epdg0", // Wi-Fi calling / ePDG tunnel
            "wg0", // WireGuard VPN
            "ppp0", // PPP VPN
            "dummy0",
            "app0",
        )
        for (name in nonTetherNames) {
            assertFalse(
                "$name must not be treated as a hotspot even when unowned with a private IPv4",
                NetworkProbe.isTether(name, up = true, loopback = false, privateIpv4 = true, ownedByNetworks = wifiOnlyOwned),
            )
        }
        // IMS 192.0.0.x (RFC 6890, non-site-local) is also rejected.
        assertFalse(
            NetworkProbe.isTether("rmnet_data7", up = true, loopback = false, privateIpv4 = false, ownedByNetworks = wifiOnlyOwned),
        )
        // Wi-Fi client interface owned by ConnectivityManager is never treated as a hotspot.
        assertFalse(
            NetworkProbe.isTether("wlan0", up = true, loopback = false, privateIpv4 = true, ownedByNetworks = wifiOnlyOwned),
        )
    }
}
