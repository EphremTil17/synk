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
        var idle = true
        var snapshot = emptyList<Seen>()
        var pending: Long? = null
        val dialed = mutableListOf<Pair<AttemptOwner, Endpoint>>()

        // The ongoing notification, which the service rewrites only when asked to.
        var notification = ""
        val hostStatus = HostStatus()
        val auto = AutoConnect(
            hostStatus = hostStatus,
            nowMs = { now },
            lastHost = { remembered },
            lastHostId = { rememberedId },
            connected = { connected },
            schedule = { pending = it },
            connect = { owner, target -> dialed += owner to target },
            onNotificationChanged = ::refreshNotification,
        )

        fun refreshNotification() {
            notification = auto.notificationText(null, noLocalNetwork = false, lastHostName = "Desk PC")
        }

        // The pending retry fires after its delay, as the service's Runnable does.
        fun runPending() {
            val delay = pending ?: error("no retry pending")
            now += delay
            pending = null
            auto.retry(snapshot, idle)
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
    fun movedWhileDialingRetriesTheLiveEndpointEvenWithoutAnotherBeaconEvent() {
        val h = Harness()
        h.auto.resume()
        h.runPending()
        val moved = real.copy(ip = "192.168.1.23", port = 41731)
        h.snapshot = listOf(moved)
        h.auto.onHosts(h.snapshot, idle = false)
        assertEquals(listOf(AttemptOwner.AUTO_RECONNECT to h.remembered), h.dialed)
        h.auto.onAttemptFailed(AttemptOwner.AUTO_RECONNECT, "io", "", h.rememberedId, real.ip)
        h.runPending()
        val follow = AttemptOwner.BEACON_FOLLOW to Endpoint(moved.ip, moved.port)
        assertEquals(follow, h.dialed.last())
        h.auto.onAttemptFailed(AttemptOwner.BEACON_FOLLOW, "io", "", h.rememberedId, moved.ip)
        h.runPending()
        // Its remembered address has a turn before the beacon's is dialed again.
        assertEquals(AttemptOwner.AUTO_RECONNECT to h.remembered, h.dialed.last())
        h.auto.onAttemptFailed(AttemptOwner.AUTO_RECONNECT, "io", "", h.rememberedId, real.ip)
        h.runPending()
        assertEquals(follow, h.dialed.last())
        assertEquals(4, h.dialed.size)
        assertEquals(real.ip, h.remembered?.ip)
    }

    // One hour of a PC that beacons from [seen] and answers nothing, from the lost link on.
    private fun anHourOfFailedDials(h: Harness, seen: Seen): List<String> {
        h.lostLink()
        h.snapshot = listOf(seen)
        h.auto.onHosts(h.snapshot, idle = true)
        val end = h.now + 60L * 60_000L
        var failed = 0
        while (h.now < end) {
            if (h.dialed.size > failed) {
                failed = h.dialed.size
                h.now += 5_000L
                val (owner, to) = h.dialed.last()
                h.auto.onAttemptFailed(owner, "io", "", "pc-1", to.ip)
                // The PC's beacon goes on: it must not cut in before the remembered address.
                h.auto.onHosts(h.snapshot, idle = true)
                if (h.dialed.size > failed) continue
            }
            h.runPending()
        }
        return h.dialed.map { it.second.ip }
    }

    @Test
    fun aBeaconAddressThatNeverAnswersTakesTurnsWithTheRememberedOne() {
        val dead = real.copy(ip = "192.168.1.21")
        val ips = anHourOfFailedDials(Harness(), dead)
        assertEquals("one hour, ${ips.size} dials", setOf(dead.ip, real.ip), ips.toSet())
        assertEquals("the beacon address is heard first", dead.ip, ips.first())
        assertTrue("dialed twice in a row: $ips", ips.zipWithNext().none { (a, b) -> a == dead.ip && b == dead.ip })
    }

    @Test
    fun aBeaconPortThatNeverAnswersTakesTurnsWithTheRememberedOne() {
        val h = Harness()
        anHourOfFailedDials(h, real.copy(port = 41731))
        assertEquals(setOf(41721, 41731), h.dialed.map { it.second.port }.toSet())
    }

    @Test
    fun twoBeaconAddressesThatNeverAnswerDoNotKeepTheRememberedOneWaiting() {
        val h = Harness()
        h.auto.onConnected("pc-1", real.ip)
        h.auto.onDisconnected("host_closed")
        // Each is heard once and gone again before its retry.
        for (ip in listOf("192.168.1.21", "192.168.1.22", "192.168.1.21")) {
            h.auto.onHosts(listOf(real.copy(ip = ip)), idle = true)
            h.auto.onAttemptFailed(h.dialed.last().first, "io", "", "pc-1", h.dialed.last().second.ip)
            h.auto.onHosts(emptyList(), idle = true)
            h.now += 60_000L
        }
        assertEquals(listOf("192.168.1.21", "192.168.1.22", real.ip), h.dialed.map { it.second.ip })
    }

    @Test
    fun aPcHeardAtAThirdAddressIsDialedThereAtOnce() {
        val h = Harness()
        h.lostLink()
        h.auto.onHosts(listOf(real.copy(ip = "192.168.1.21")), idle = true)
        h.now += 5_000L
        h.auto.onAttemptFailed(AttemptOwner.BEACON_FOLLOW, "io", "", "pc-1", "192.168.1.21")
        h.auto.onHosts(listOf(real.copy(ip = "192.168.1.22")), idle = true)
        assertEquals("192.168.1.22", h.dialed.last().second.ip)
    }

    @Test
    fun retryWaitsOutTheBeaconGapAndDialsTheSavedAddressAfterABeaconIdentityFailure() {
        val h = Harness()
        h.snapshot = listOf(real)
        h.auto.resume()
        h.runPending()
        h.auto.onAttemptFailed(AttemptOwner.BEACON_FOLLOW, "io", "", h.rememberedId, real.ip)
        h.runPending()
        assertEquals(1, h.dialed.size)
        h.runPending()
        assertEquals(2, h.dialed.size)
        h.auto.onAttemptFailed(AttemptOwner.BEACON_FOLLOW, "peer_mismatch", "", h.rememberedId, real.ip)
        h.auto.onDisconnected("peer_mismatch")
        h.runPending()
        assertEquals(listOf(AttemptOwner.AUTO_RECONNECT to h.remembered), h.dialed.drop(2))
    }

    @Test
    fun aPcThatRejectsThisPhoneAtItsSavedAddressStopsReconnecting() {
        for ((errorCode, disconnectCode) in listOf("handshake_rejected" to "rejected", "peer_mismatch" to "peer_mismatch")) {
            val h = Harness()
            h.snapshot = listOf(real)
            h.lostLink()
            val toasts = mutableListOf<Boolean>()
            // The service's timer and the PC's answer to every dial, for 25 minutes.
            while (h.pending != null && h.now < 25L * 60_000L) {
                val before = h.dialed.size
                h.runPending()
                if (h.dialed.size == before) continue
                val (owner, to) = h.dialed.last()
                toasts += h.auto.onAttemptFailed(owner, errorCode, "", "pc-1", to.ip).toast
                h.auto.onDisconnected(disconnectCode)
            }
            assertFalse("$errorCode: still reconnecting after ${h.dialed}", h.auto.policy.armed)
            assertNull(h.pending)
            assertEquals("$errorCode: dials", listOf(AttemptOwner.BEACON_FOLLOW, AttemptOwner.AUTO_RECONNECT), h.dialed.map { it.first })
            assertEquals("$errorCode: only the saved-address dial is told", listOf(false, errorCode == "handshake_rejected"), toasts)
            h.now += HostFollow.REJECT_COOLDOWN_MS
            h.auto.onHosts(listOf(real), idle = true)
            assertEquals(2, h.dialed.size)
        }
    }

    @Test
    fun aPcThatQuitIsNotDialedUntilItIsHeardAgain() {
        val h = Harness()
        h.auto.onConnected("pc-1", real.ip)
        h.auto.onDisconnected("host_closed")
        // The one check finds nobody, and nothing is timed after it.
        h.runPending()
        assertNull(h.pending)
        h.now += 60L * 60_000L
        h.auto.onHosts(listOf(real.copy(deviceId = "other"), real.copy(compatible = false)), idle = true)
        assertEquals(emptyList<Any>(), h.dialed)
        h.auto.onHosts(listOf(real), idle = true)
        assertEquals(listOf(AttemptOwner.BEACON_FOLLOW to Endpoint(real.ip, real.port)), h.dialed)
        // It is there: a failed dial is retried like any other.
        h.auto.onAttemptFailed(AttemptOwner.BEACON_FOLLOW, "io", "", "pc-1", real.ip)
        assertNotNull(h.pending)
    }

    @Test
    fun aBeaconSentWhileThePcWasQuittingDoesNotStartTimedRetries() {
        val h = Harness()
        h.auto.onConnected("pc-1", real.ip)
        h.now += 60_000L
        h.auto.onDisconnected("host_closed")
        val beaconAt = h.now
        h.auto.onHosts(listOf(real), idle = true)
        assertEquals("Looking for Desk PC", h.auto.notificationText(null, noLocalNetwork = false, lastHostName = "Desk PC"))
        val end = h.now + 60L * 60_000L
        var failed = 0
        while (h.now < end) {
            if (h.dialed.size > failed) {
                failed = h.dialed.size
                h.auto.onAttemptFailed(h.dialed.last().first, "io", "", "pc-1", real.ip)
            }
            h.snapshot = if (h.now + (h.pending ?: break) - beaconAt < 10_000L) listOf(real) else emptyList()
            h.runPending()
        }
        assertTrue("dialed a PC that quit ${h.dialed.size} times in an hour", h.dialed.size <= 5)
        assertNull("nothing is timed while it waits", h.pending)
        assertTrue(h.auto.policy.waitingForPc)
        assertEquals(
            "Not connected · Open Synk to connect",
            h.auto.notificationText(null, noLocalNetwork = false, lastHostName = "Desk PC"),
        )
        val before = h.dialed.size
        h.auto.onHosts(listOf(real), idle = true)
        assertEquals("heard again, dialed at once", before + 1, h.dialed.size)
    }

    @Test
    fun aPcThatGoesQuietIsWaitedForAsSoonAsItLeavesTheList() {
        val h = Harness()
        h.auto.onConnected("pc-1", real.ip)
        h.auto.onDisconnected("host_closed")
        h.auto.onHosts(listOf(real), idle = true)
        // Gone during the dial: its result still counts, and the next look puts the phone back to waiting.
        h.auto.onHosts(emptyList(), idle = false)
        assertTrue(h.auto.policy.armed)
        h.auto.onAttemptFailed(AttemptOwner.BEACON_FOLLOW, "io", "", "pc-1", real.ip)
        h.auto.onHosts(emptyList(), idle = true)
        assertTrue(h.auto.policy.waitingForPc)
        // Only the one check is left, and it finds nobody.
        h.runPending()
        assertNull(h.pending)
        assertEquals(1, h.dialed.size)
    }

    @Test
    fun theNotificationFollowsAPcThatIsHeardAgainAndGoesQuiet() {
        val h = Harness()
        h.auto.onConnected("pc-1", real.ip)
        h.auto.onDisconnected("host_closed")
        h.refreshNotification()
        assertEquals("Not connected · Open Synk to connect", h.notification)
        h.auto.onHosts(listOf(real), idle = true)
        assertEquals(1, h.dialed.size)
        assertEquals("Looking for Desk PC", h.notification)
        h.auto.onAttemptFailed(AttemptOwner.BEACON_FOLLOW, "io", "", "pc-1", real.ip)
        h.auto.onHosts(emptyList(), idle = true)
        assertEquals("Not connected · Open Synk to connect", h.notification)
    }

    @Test
    fun aPcThatStaysHeardAndADroppedLinkKeepTheirTimedRetries() {
        for (dropped in listOf(false, true)) {
            val h = Harness()
            h.auto.onConnected("pc-1", real.ip)
            h.auto.onDisconnected(if (dropped) "timeout" else "host_closed")
            h.snapshot = if (dropped) emptyList() else listOf(real)
            h.auto.onHosts(h.snapshot, idle = true)
            val end = h.now + 60L * 60_000L
            var failed = 0
            while (h.now < end) {
                if (h.dialed.size > failed) {
                    failed = h.dialed.size
                    h.auto.onAttemptFailed(h.dialed.last().first, "io", "", "pc-1", real.ip)
                }
                h.runPending()
            }
            assertTrue("dropped=$dropped: ${h.dialed.size} dials in an hour", h.dialed.size > 100)
        }
    }

    @Test
    fun aPcBackBeforeItsBeaconExpiredIsFoundByTheOneCheck() {
        val h = Harness()
        h.auto.onConnected("pc-1", real.ip)
        h.auto.onDisconnected("host_closed")
        h.snapshot = listOf(real)
        assertTrue("before an old beacon has expired", h.pending!! > 10_000L)
        h.runPending()
        assertEquals(listOf(AttemptOwner.BEACON_FOLLOW), h.dialed.map { it.first })
    }

    @Test
    fun aPcHeardAgainInsideTheBeaconGapIsDialedAfterIt() {
        val h = Harness()
        h.lostLink()
        h.auto.onHosts(listOf(real), idle = true)
        h.auto.onConnected("pc-1", real.ip)
        h.auto.onDisconnected("host_closed")
        h.snapshot = listOf(real)
        h.auto.onHosts(h.snapshot, idle = true)
        assertEquals(1, h.dialed.size)
        while (h.dialed.size == 1) h.runPending()
        assertTrue(h.now < 5_000L)
    }

    @Test
    fun aPcThatRemovedThisPhoneIsTriedOnceHeardThenSaysToPairAgain() {
        val h = Harness()
        h.auto.onConnected("pc-1", real.ip)
        h.auto.onDisconnected("host_closed")
        h.snapshot = listOf(real)
        h.auto.onHosts(h.snapshot, idle = true)
        assertFalse(h.auto.onAttemptFailed(AttemptOwner.BEACON_FOLLOW, "handshake_rejected", "", "pc-1", real.ip).toast)
        h.auto.onDisconnected("rejected")
        while (h.dialed.size == 1) h.runPending()
        assertTrue(h.auto.onAttemptFailed(AttemptOwner.AUTO_RECONNECT, "handshake_rejected", "", "pc-1", real.ip).toast)
        h.auto.onDisconnected("rejected")
        assertNull(h.pending)
        h.auto.onHosts(listOf(real), idle = true)
        assertEquals(2, h.dialed.size)
    }

    @Test
    fun onlyAPcThatEndedTheSessionIsFollowedAfterReconnectingStopped() {
        for (code in listOf("user", "replaced", "rejected", "peer_mismatch")) {
            val h = Harness()
            h.auto.onConnected("pc-1", real.ip)
            h.auto.onDisconnected(code)
            assertNull(code, h.pending)
            h.auto.onHosts(listOf(real), idle = true)
            assertEquals(code, emptyList<Any>(), h.dialed)
        }
        // Forgetting the PC, or the user's own connect, ends the following too.
        val h = Harness()
        h.auto.onConnected("pc-1", real.ip)
        h.auto.onDisconnected("host_closed")
        h.auto.onUserConnect()
        assertNull(h.pending)
        h.auto.onHosts(listOf(real), idle = true)
        assertEquals(emptyList<Any>(), h.dialed)
    }

    @Test
    fun scheduledRetryRechecksEligibilityAndOwnership() {
        val moved = real.copy(ip = "192.168.1.23")
        for (snapshot in listOf(emptyList(), listOf(moved.copy(deviceId = "other")), listOf(moved.copy(compatible = false)))) {
            val h = Harness()
            h.lostLink()
            h.auto.onHosts(listOf(moved), idle = false)
            h.snapshot = snapshot
            h.runPending()
            assertEquals(listOf(AttemptOwner.AUTO_RECONNECT to h.remembered), h.dialed)
        }
        val h = Harness()
        h.lostLink()
        h.snapshot = listOf(moved)
        h.idle = false
        h.runPending()
        h.auto.onUserConnect()
        h.auto.retry(h.snapshot, idle = true)
        assertTrue(h.dialed.isEmpty())
    }

    @Test
    fun aRetryThatFiresWhileAPairingRetryRunsIsScheduledAgain() {
        val h = Harness()
        h.lostLink()
        h.idle = false
        h.runPending()
        assertNotNull("reconnecting is armed with nothing scheduled", h.pending)
        h.idle = true
        h.runPending()
        assertEquals(listOf(AttemptOwner.AUTO_RECONNECT to h.remembered), h.dialed)
    }

    @Test
    fun aShareWaitsWhileAPairingRetryRunsAndKeepsTheScheduledReconnect() {
        val h = Harness()
        h.lostLink()
        h.auto.connectForSend(idle = false)
        assertTrue("a send must not replace the pairing retry's attempt", h.dialed.isEmpty())
        assertEquals(1_000L, h.pending)
        h.auto.connectForSend(idle = true)
        assertEquals(listOf(AttemptOwner.CONNECT_FOR_SEND to h.remembered), h.dialed)
    }

    @Test
    fun forgettingTheLastPcDuringTheBackoffStopsReconnecting() {
        val h = Harness()
        h.lostLink()
        h.remembered = null
        h.rememberedId = null
        h.runPending()
        assertFalse("reconnecting to no PC", h.auto.policy.armed)
        assertEquals("Not connected · Open Synk to connect", h.auto.notificationText(null, noLocalNetwork = false, lastHostName = null))
        h.auto.connectForSend(idle = true)
        assertFalse("a share with no PC to reach", h.auto.policy.armed)
        assertTrue(h.dialed.isEmpty())
    }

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
            h.snapshot = listOf(forged)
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
        h.auto.connectForSend(idle = true)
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
