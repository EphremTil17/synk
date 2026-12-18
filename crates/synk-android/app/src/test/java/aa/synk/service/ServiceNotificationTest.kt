package aa.synk.service

import org.junit.Assert.assertEquals
import org.junit.Test

class ServiceNotificationTest {

    @Test
    fun ac10Truth8NotificationTextMatchesEveryLinkAndNetworkState() {
        // Connected to a PC.
        assertEquals(
            "Connected to Studio PC",
            SynkForegroundService.notificationText(
                connectedHost = "Studio PC",
                reconnecting = true,
                noLocalNetwork = false,
                lastHostName = "Studio PC",
            ),
        )

        // Disconnected with reconnect armed and a local network (e.g. after timeout/error).
        val policy = ReconnectPolicy { 0L }
        policy.onConnected()
        policy.onDisconnected("timeout")
        assertEquals(
            "Looking for Studio PC",
            SynkForegroundService.notificationText(
                connectedHost = null,
                reconnecting = policy.armed,
                noLocalNetwork = false,
                lastHostName = "Studio PC",
            ),
        )

        // After user disconnect / replaced / host_closed / rejected: policy is disarmed.
        for (code in listOf("user", "replaced", "host_closed", "rejected")) {
            val p = ReconnectPolicy { 0L }
            p.onConnected()
            p.onDisconnected(code)
            assertEquals(
                "code=$code must not claim to be looking for PC",
                "Not connected · Open Synk to connect",
                SynkForegroundService.notificationText(
                    connectedHost = null,
                    reconnecting = p.armed,
                    noLocalNetwork = false,
                    lastHostName = "Studio PC",
                ),
            )
        }

        // Mobile data only (no Wi-Fi, Ethernet, or hotspot): always says "No local network".
        assertEquals(
            "No local network",
            SynkForegroundService.notificationText(
                connectedHost = null,
                reconnecting = true,
                noLocalNetwork = true,
                lastHostName = "Studio PC",
            ),
        )
        assertEquals(
            "No local network",
            SynkForegroundService.notificationText(
                connectedHost = null,
                reconnecting = false,
                noLocalNetwork = true,
                lastHostName = null,
            ),
        )
    }
}
