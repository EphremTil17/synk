package aa.synk.service

import aa.synk.ui.views.DevicesView
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNotNull
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test

class HostStatusTest {

    @Test
    fun ac4HostBusyShowsMessageWithConnectAndBlocksAutoAttemptsForSixtySeconds() {
        var now = 1_000L
        val status = HostStatus()
        val policy = ReconnectPolicy { now }
        policy.onConnected()
        policy.onDisconnected("timeout")

        val busyMsg = "Studio PC is connected to Pixel 9. Tap Connect to switch."
        status.markBusy("pc-1", "192.168.1.20", busyMsg, now)

        // Devices row shows the exact contract message and offers a user Connect button.
        val nearby = DevicesView.nearby(
            trusted = true,
            updateNeeded = "",
            connected = false,
            busyMessage = status.messageFor("pc-1", "192.168.1.20", now),
        )
        assertEquals(DevicesView.Nearby(busyMsg, DevicesView.Action.CONNECT), nearby)
        assertEquals(
            DevicesView.Paired(busyMsg, showConnect = true),
            DevicesView.paired(connected = false, hasAddress = true, statusMessage = status.messageFor("pc-1", "192.168.1.20", now)),
        )

        // Automatic attempts wait at least 60 s and stay silent.
        assertFalse(ReconnectPolicy.shouldToast("host_busy", automaticAttempt = true))
        val delay = policy.onAttemptFailed("host_busy")
        assertTrue(policy.armed)
        assertTrue("expected >= 60 s backoff, got $delay", delay != null && delay >= HostStatus.BUSY_COOLDOWN_MS)

        // Beacon follow is also blocked for the full 60 s.
        val seen = listOf(HostFollow.Seen("pc-1", "192.168.1.20", 41721, trusted = true, compatible = true, name = "Studio PC"))
        now += HostStatus.BUSY_COOLDOWN_MS - 1L
        assertTrue(status.isAutoBlocked("pc-1", "192.168.1.20", now))
        assertNull(
            HostFollow.target(
                lastId = "pc-1",
                seen = seen,
                wantsLink = policy.armed,
                idle = true,
                nowMs = now,
                lastTriggerMs = null,
                blocked = { id, ip -> status.isAutoBlocked(id, ip, now) },
            ),
        )

        // At 60 s, automatic attempts are allowed again.
        now += 1L
        assertFalse(status.isAutoBlocked("pc-1", "192.168.1.20", now))
        assertEquals(
            HostFollow.Endpoint("192.168.1.20", 41721),
            HostFollow.target(
                lastId = "pc-1",
                seen = seen,
                wantsLink = policy.armed,
                idle = true,
                nowMs = now,
                lastTriggerMs = null,
                blocked = { id, ip -> status.isAutoBlocked(id, ip, now) },
            ),
        )

        // Connecting clears the busy status.
        status.clear("pc-1", "192.168.1.20")
        assertNull(status.messageFor("pc-1", "192.168.1.20", now))
    }

    @Test
    fun ac5ReplacedShowsMessageDisarmsAutoRetryAndAllowsUserConnect() {
        val status = HostStatus()
        val policy = ReconnectPolicy { 0L }
        policy.onConnected()

        val shown = status.markReplaced("pc-1", "192.168.1.20", "Studio PC", 0L)
        assertEquals("Studio PC is now used by another phone", shown)
        assertNull(policy.onDisconnected("replaced"))
        assertFalse(policy.armed)

        // Devices shows the replaced message with Connect, and user Connect passes userInitiated = true.
        val nearby = DevicesView.nearby(
            trusted = true,
            updateNeeded = "",
            connected = false,
            busyMessage = status.messageFor("pc-1", "192.168.1.20", 0L),
        )
        assertEquals(DevicesView.Nearby("Studio PC is now used by another phone", DevicesView.Action.CONNECT), nearby)

        var userInitiatedSeen: Boolean? = null
        AttemptTracker().start(AttemptOwner.USER_CONNECT, "192.168.1.20", 41721, false) { _, _, _, ui ->
            userInitiatedSeen = ui
        }
        assertEquals(true, userInitiatedSeen)
    }

    @Test
    fun ac17BusyAndReplacedLinesGoAfterFiveMinutesWhenTheBeaconGoesOrOnConnect() {
        val heard = listOf(HostFollow.Seen("pc-1", "192.168.1.20", 41721, trusted = true, compatible = true))
        for (replaced in listOf(false, true)) {
            fun marked(): HostStatus = HostStatus().also {
                if (replaced) it.markReplaced("pc-1", "192.168.1.20", "Studio PC", 0L) else it.markBusy("pc-1", "192.168.1.20", "busy", 0L)
            }

            // After 5 minutes.
            val aged = marked()
            assertNotNull(aged.messageFor("pc-1", "192.168.1.20", HostStatus.LINE_MS - 1L))
            assertNull("replaced=$replaced: line outlived 5 min", aged.messageFor("pc-1", "192.168.1.20", HostStatus.LINE_MS))

            // When its beacon disappears, not while it is heard.
            val gone = marked()
            assertFalse(gone.hideUnheard(heard))
            assertNotNull(gone.messageFor("pc-1", "192.168.1.20", 1L))
            assertTrue(gone.hideUnheard(emptyList()))
            assertNull("replaced=$replaced: line outlived the beacon", gone.messageFor("pc-1", "192.168.1.20", 1L))

            // When it connects.
            val connected = marked()
            connected.clear("pc-1", "192.168.1.20")
            assertNull(connected.messageFor("pc-1", "192.168.1.20", 1L))
        }
    }

    @Test
    fun aBusyPcWhoseBeaconWentStillWaitsOutItsSixtySeconds() {
        val status = HostStatus()
        status.markBusy("pc-1", "192.168.1.20", "busy", 0L)
        status.hideUnheard(emptyList())
        assertTrue(status.isAutoBlocked("pc-1", "192.168.1.20", HostStatus.BUSY_COOLDOWN_MS - 1L))
    }
}
