package aa.synk.service

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test

class ReconnectPolicyTest {

    private var now = 0L
    private fun policy() = ReconnectPolicy { now }

    @Test
    fun doesNothingBeforeTheFirstConnection() {
        val policy = policy()
        assertNull(policy.onDisconnected("timeout"))
        assertFalse(policy.armed)
    }

    @Test
    fun backsOffOneTwoFourUpToThirtySeconds() {
        val policy = policy()
        policy.onConnected()
        val delays = List(8) { policy.onDisconnected("timeout") }
        assertEquals(listOf(1000L, 2000L, 4000L, 8000L, 16000L, 30000L, 30000L, 30000L), delays)
    }

    @Test
    fun onlyConnectionErrorsEndARetry() {
        assertFalse(ReconnectPolicy.endsConnectAttempt("not_connected"))
        for (code in listOf("io", "protocol", "handshake_rejected", "pairing_required", "pairing_failed", "peer_mismatch")) {
            assertTrue(code, ReconnectPolicy.endsConnectAttempt(code))
        }
    }

    @Test
    fun errorCodeAlsoReconnects() {
        val policy = policy()
        policy.onConnected()
        assertEquals(1000L, policy.onDisconnected("error"))
    }

    @Test
    fun aLinkThatDiesAtOnceDoesNotResetTheBackoff() {
        val policy = policy()
        policy.onConnected()
        now += 100
        assertEquals(1000L, policy.onDisconnected("error"))
        now += 1_000
        policy.onConnected()
        now += 100
        assertEquals(2000L, policy.onDisconnected("error"))
        now += 2_000
        policy.onConnected()
        now += 9_999
        assertEquals(4000L, policy.onDisconnected("error"))
    }

    @Test
    fun aLinkThatStayedUpSixtySecondsResetsTheBackoff() {
        val policy = policy()
        policy.onConnected()
        policy.onDisconnected("error")
        policy.onDisconnected("error")
        policy.onDisconnected("error")
        policy.onConnected()
        now += 60_000
        assertEquals(1000L, policy.onDisconnected("error"))
        assertEquals(2000L, policy.onAttemptFailed("io"))
    }

    @Test
    fun aLinkUpForExactlyTenSecondsCountsAsStable() {
        val policy = policy()
        policy.onConnected()
        policy.onDisconnected("error")
        policy.onConnected()
        now += 10_000
        assertEquals(1000L, policy.onDisconnected("error"))
    }

    @Test
    fun twoPhonesEvictingEachOtherBackOff() {
        val policy = policy()
        policy.onConnected()
        val delays = mutableListOf<Long?>()
        repeat(4) {
            now += 200
            delays += policy.onDisconnected("error")
            now += delays.last()!!
            policy.onConnected()
        }
        assertEquals(listOf(1000L, 2000L, 4000L, 8000L), delays)
    }

    @Test
    fun armingWithoutAConnectionNeverCountsAsAStableLink() {
        val policy = policy()
        policy.arm()
        now += 120_000
        assertEquals(1000L, policy.onAttemptFailed("io"))
        now += 120_000
        assertEquals(2000L, policy.onAttemptFailed("io"))
    }

    @Test
    fun userDisconnectStopsReconnecting() {
        val policy = policy()
        policy.onConnected()
        assertNull(policy.onDisconnected("user"))
        assertFalse(policy.armed)
        assertNull(policy.onDisconnected("timeout"))
    }

    @Test
    fun replacedRejectedHostClosedAndPeerMismatchAreNotRetried() {
        for (code in listOf("replaced", "rejected", "host_closed", "peer_mismatch")) {
            val policy = policy()
            policy.onConnected()
            assertNull(code, policy.onDisconnected(code))
            assertFalse(code, policy.armed)
            assertNull(code, policy.onDisconnected("timeout"))
        }
    }

    @Test
    fun disarmingStopsEveryRetryUntilTheNextConnection() {
        val policy = policy()
        policy.onConnected()
        policy.disarm()
        assertFalse(policy.armed)
        assertNull(policy.onDisconnected("timeout"))
        assertNull(policy.onAttemptFailed("io"))
        policy.onConnected()
        now += 30_000
        assertEquals(1000L, policy.onDisconnected("timeout"))
    }

    @Test
    fun automaticAttemptErrorsStaySilentUnlessTheUserMustAct() {
        assertFalse(ReconnectPolicy.shouldToast("io", automaticAttempt = true))
        assertFalse(ReconnectPolicy.shouldToast("protocol", automaticAttempt = true))
        assertTrue(ReconnectPolicy.shouldToast("pairing_required", automaticAttempt = true))
        assertTrue(ReconnectPolicy.shouldToast("handshake_rejected", automaticAttempt = true))
        assertFalse(ReconnectPolicy.shouldToast("peer_mismatch", automaticAttempt = true))
        assertTrue(ReconnectPolicy.shouldToast("io", automaticAttempt = false))
    }

    @Test
    fun failedAttemptsKeepBackingOffButAuthFailuresStop() {
        val policy = policy()
        policy.onConnected()
        assertEquals(1000L, policy.onDisconnected("timeout"))
        assertEquals(2000L, policy.onAttemptFailed("io"))
        assertEquals(4000L, policy.onAttemptFailed("protocol"))
        assertNull(policy.onAttemptFailed("pairing_required"))
        assertFalse(policy.armed)
        assertNull(policy.onAttemptFailed("io"))
    }

    @Test
    fun aPeerMismatchDuringAnAttemptStopsRetrying() {
        val policy = policy()
        policy.onConnected()
        policy.onDisconnected("timeout")
        assertNull(policy.onAttemptFailed("peer_mismatch"))
        assertFalse(policy.armed)
    }

    @Test
    fun aClosedPairingIsNeverRetriedByTheReconnectPolicy() {
        val p = policy()
        p.onConnected()
        assertNull(p.onAttemptFailed("pairing_closed"))
        assertTrue(ReconnectPolicy.shouldToast("pairing_closed", automaticAttempt = true))
    }

    @Test
    fun aClosedPairingShownAsConnectionHelpIsNotAlsoAToast() {
        assertFalse(ReconnectPolicy.shouldToast("pairing_closed", automaticAttempt = false, shownAsHelp = true))
        // Only if the help could not show it does the toast say it.
        assertTrue(ReconnectPolicy.shouldToast("pairing_closed", automaticAttempt = false, shownAsHelp = false))
    }

    @Test
    fun aBeaconFollowIdentityFailureKeepsReconnectingAndStaysSilent() {
        for (code in listOf("peer_mismatch", "handshake_rejected")) {
            val p = policy()
            p.onConnected()
            p.onDisconnected("timeout")
            val delay = p.onAttemptFailed(code, beaconFollow = true)
            assertTrue("$code on beacon follow must stay armed", p.armed)
            assertEquals("$code on beacon follow must back off normally", 2000L, delay)
            assertFalse("$code on beacon follow must stay silent", ReconnectPolicy.shouldToast(code, automaticAttempt = true, beaconFollow = true))
        }
        assertFalse(
            "identity warning must never show on automatic reconnect",
            ReconnectPolicy.shouldToast("peer_mismatch", automaticAttempt = true),
        )
    }

    @Test
    fun aUserConnectPeerMismatchShowsIdentityMessage() {
        assertTrue(ReconnectPolicy.shouldToast("peer_mismatch", automaticAttempt = false))
        assertTrue(ErrorText.describe("peer_mismatch", "").contains("This PC's identity changed"))
    }
}
