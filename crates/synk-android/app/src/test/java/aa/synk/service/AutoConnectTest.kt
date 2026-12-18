package aa.synk.service

import aa.synk.service.HostFollow.Endpoint
import aa.synk.service.HostFollow.Seen
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNotNull
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test

class AutoConnectTest {

    // The service's side of AutoConnect: a clock, the remembered PC, the pending retry, and the attempts started.
    private class Harness {
        var now = 1_000L
        var remembered: Endpoint? = Endpoint("192.168.1.20", 41721)
        var rememberedId: String? = "pc-1"
        var connected = false
        var pending: Long? = null
        val dialed = mutableListOf<Pair<AttemptOwner, Endpoint>>()
        val hostStatus = HostStatus()
        val auto = AutoConnect(
            hostStatus = hostStatus,
            nowMs = { now },
            lastHost = { remembered },
            lastHostId = { rememberedId },
            connected = { connected },
            schedule = { pending = it },
            connect = { owner, target -> dialed += owner to target },
        )

        // The pending retry fires after its delay, as the service's Runnable does.
        fun runPending() {
            val delay = pending ?: error("no retry pending")
            now += delay
            pending = null
            auto.attempt(AttemptOwner.AUTO_RECONNECT)
        }

        // The PC was connected, then went quiet: reconnecting is armed with a retry pending.
        fun lostLink() {
            auto.onConnected(rememberedId, remembered!!.ip)
            auto.onDisconnected("timeout")
        }
    }

    private val forged = Seen("pc-1", "192.168.1.99", 41721, trusted = true, compatible = true, name = "Desk PC")
    private val real = Seen("pc-1", "192.168.1.20", 41721, trusted = true, compatible = true, name = "Desk PC")

    @Test
    fun ac14ForgedBeaconIdentityFailureThenDisconnectedStaysSilentArmedAndBlocksThatAddressFiveMinutes() {
        for ((errorCode, disconnectCode) in listOf("peer_mismatch" to "peer_mismatch", "handshake_rejected" to "rejected")) {
            val h = Harness()
            val rememberedBefore = h.remembered
            h.lostLink()
            h.now += 10_000L

            h.auto.onHosts(listOf(forged), idle = true)
            assertEquals(listOf(AttemptOwner.BEACON_FOLLOW to Endpoint("192.168.1.99", 41721)), h.dialed)

            // The engine reports the identity failure as an Error, then a Disconnected.
            val failure = h.auto.onAttemptFailed(AttemptOwner.BEACON_FOLLOW, errorCode, "", "pc-1", "192.168.1.99")
            assertFalse("$errorCode: no toast", failure.toast)
            h.auto.onDisconnected(disconnectCode)
            assertTrue("$disconnectCode after a beacon failure must not disarm reconnecting", h.auto.policy.armed)
            assertNotNull("$disconnectCode must keep the retry pending", h.pending)

            // The automatic retry dials the address remembered before the beacon, not the forged one.
            h.runPending()
            assertEquals(rememberedBefore, h.dialed.last().second)
            assertEquals(AttemptOwner.AUTO_RECONNECT, h.dialed.last().first)
            h.auto.onAttemptFailed(AttemptOwner.AUTO_RECONNECT, "io", "", "pc-1", "192.168.1.20")

            // That address with that id is not dialed again for 5 minutes, and is after.
            val dialedBefore = h.dialed.size
            h.now = 11_000L + HostFollow.REJECT_COOLDOWN_MS - 1L
            h.auto.onHosts(listOf(forged), idle = true)
            assertEquals("$errorCode: forged address retried inside 5 min", dialedBefore, h.dialed.size)
            h.now += 1L
            h.auto.onHosts(listOf(forged), idle = true)
            assertEquals(Endpoint("192.168.1.99", 41721), h.dialed.last().second)
        }
    }

    @Test
    fun ac14TheRealPcIsStillFollowedWhileItsForgedAddressIsBlocked() {
        val h = Harness()
        h.lostLink()
        h.now += 10_000L
        h.auto.onHosts(listOf(forged), idle = true)
        h.auto.onAttemptFailed(AttemptOwner.BEACON_FOLLOW, "peer_mismatch", "", "pc-1", "192.168.1.99")
        h.auto.onDisconnected("peer_mismatch")
        h.now += HostFollow.MIN_GAP_MS
        h.auto.onHosts(listOf(real), idle = true)
        assertEquals(AttemptOwner.BEACON_FOLLOW to Endpoint("192.168.1.20", 41721), h.dialed.last())
    }

    @Test
    fun aUserConnectIdentityFailureIsNotAbsorbedAndStopsReconnecting() {
        val h = Harness()
        h.lostLink()
        h.auto.onUserConnect()
        h.auto.onDisconnected("peer_mismatch")
        assertFalse(h.auto.policy.armed)
    }

    @Test
    fun ac15HostBusyHoldsEveryAutomaticAttemptForSixtySeconds() {
        val h = Harness()
        val busy = "Studio PC is connected to Pixel 9. Tap Connect to switch."
        h.lostLink()
        h.runPending()
        assertEquals(1, h.dialed.size)
        val failure = h.auto.onAttemptFailed(AttemptOwner.AUTO_RECONNECT, "host_busy", busy, "pc-1", "192.168.1.20")
        assertTrue(failure.hostStatusChanged)
        assertFalse(failure.toast)
        val busyAt = h.now
        assertTrue("retry must wait >= 60 s, got ${h.pending}", h.pending!! >= HostStatus.BUSY_COOLDOWN_MS)

        // At 30 s: a share (connect-for-send), a network coming back, a beacon and a timer all hold off.
        h.now = busyAt + 30_000L
        h.auto.connectForSend()
        assertEquals(30_000L, h.pending)
        h.auto.onNetworkAvailable()
        h.auto.attempt(AttemptOwner.AUTO_RECONNECT)
        h.auto.onHosts(listOf(real), idle = true)
        assertEquals("no automatic attempt to a busy PC at 30 s", 1, h.dialed.size)

        // After 60 s one is allowed.
        h.now = busyAt + 61_000L
        h.auto.attempt(AttemptOwner.AUTO_RECONNECT)
        assertEquals(2, h.dialed.size)
        assertEquals(AttemptOwner.AUTO_RECONNECT to Endpoint("192.168.1.20", 41721), h.dialed.last())
    }

    @Test
    fun ac16TheOngoingNotificationSaysABusyPcIsConnectedToAnotherPhone() {
        val h = Harness()
        h.lostLink()
        assertEquals("Looking for Desk PC", h.auto.notificationText(null, noLocalNetwork = false, lastHostName = "Desk PC"))
        h.runPending()
        h.auto.onAttemptFailed(AttemptOwner.AUTO_RECONNECT, "host_busy", "Desk PC is connected to Pixel 9. Tap Connect to switch.", "pc-1", "192.168.1.20")
        assertEquals("Desk PC is connected to another phone", h.auto.notificationText(null, noLocalNetwork = false, lastHostName = "Desk PC"))
        assertEquals("Connected to Desk PC", h.auto.notificationText("Desk PC", noLocalNetwork = false, lastHostName = "Desk PC"))
        h.auto.onUserConnect()
        assertEquals("Not connected · Open Synk to connect", h.auto.notificationText(null, noLocalNetwork = false, lastHostName = "Desk PC"))
    }

    @Test
    fun ac17ABusyLineGoesWhenThePcIsNoLongerHeard() {
        val h = Harness()
        h.lostLink()
        h.runPending()
        h.auto.onAttemptFailed(AttemptOwner.AUTO_RECONNECT, "host_busy", "busy", "pc-1", "192.168.1.20")
        assertFalse(h.auto.onHosts(listOf(real), idle = false))
        assertEquals("busy", h.hostStatus.messageFor("pc-1", "192.168.1.20", h.now))
        assertTrue(h.auto.onHosts(emptyList(), idle = false))
        assertNull(h.hostStatus.messageFor("pc-1", "192.168.1.20", h.now))
    }
}
