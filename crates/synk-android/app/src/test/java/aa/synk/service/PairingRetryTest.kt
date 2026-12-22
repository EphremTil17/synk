package aa.synk.service

import aa.synk.ConnectHelp
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test

class PairingRetryTest {

    private val pc = PairingRetry.Target("192.168.1.20", 41721, "Desk PC")

    private class Rig {
        val ticker = FakeTicker()
        val attempts = mutableListOf<Long>()
        val expired = mutableListOf<PairingRetry.Target>()
        var changes = 0
        val inFlightAtConnect = mutableListOf<Boolean>()
        lateinit var retry: PairingRetry

        init {
            retry = PairingRetry(
                ticker,
                connect = {
                    attempts += ticker.nowMs()
                    inFlightAtConnect += retry.attemptInFlight
                },
                onChange = { changes++ },
                onExpired = { expired += it },
            )
        }

        // Every attempt is refused 50 ms after it starts, as the PC's TLS alert would be.
        fun refuseEveryAttemptFor(ms: Long) {
            var left = ms
            while (left > 0) {
                ticker.advance(50)
                left -= 50
                if (retry.attemptInFlight && ticker.nowMs() - attempts.last() >= 50) retry.onAttemptEnded("pairing_closed")
            }
        }
    }

    @Test
    fun retriesTwoSecondsAfterEachRefusalWithOneAttemptInFlight() {
        val rig = Rig()
        rig.retry.start(pc)
        assertEquals(ConnectHelp.PairingClosed("Desk PC"), rig.retry.state)
        rig.refuseEveryAttemptFor(10_000)
        assertEquals(listOf(2_000L, 4_050L, 6_100L, 8_150L), rig.attempts)
        assertTrue(rig.inFlightAtConnect.all { it })
        // Each attempt waits for the last to end: nothing is started while one is in flight.
        rig.ticker.advance(5_000)
        assertEquals(5, rig.attempts.size)
        assertTrue(rig.retry.attemptInFlight)
    }

    @Test
    fun stopsAfterTwoMinutesWithThePlainNotPairedMessage() {
        val rig = Rig()
        rig.retry.start(pc)
        rig.refuseEveryAttemptFor(119_950)
        assertTrue(rig.retry.state != null)
        val attempts = rig.attempts.size
        rig.refuseEveryAttemptFor(10_000)
        assertNull(rig.retry.state)
        assertEquals(listOf(pc), rig.expired)
        assertTrue(rig.attempts.size <= attempts + 1)
        assertEquals(0, rig.ticker.pending)
        assertTrue(rig.attempts.all { it < PairingRetry.WINDOW_MS })
    }

    @Test
    fun anAttemptInFlightWhenTheWindowClosesIsSwallowed() {
        val rig = Rig()
        rig.retry.start(pc)
        // Attempts never answer until the window has closed.
        rig.ticker.advance(120_000)
        assertNull(rig.retry.state)
        assertTrue(rig.retry.attemptInFlight)
        rig.retry.onAttemptEnded("pairing_closed")
        assertFalse(rig.retry.attemptInFlight)
        rig.ticker.advance(10_000)
        assertEquals(1, rig.attempts.size)
    }

    @Test
    fun stopsOnCancel() {
        val rig = Rig()
        rig.retry.start(pc)
        rig.refuseEveryAttemptFor(3_000)
        rig.retry.cancel()
        assertNull(rig.retry.state)
        assertFalse(rig.retry.attemptInFlight)
        rig.ticker.advance(60_000)
        assertEquals(1, rig.attempts.size)
        assertTrue(rig.expired.isEmpty())
    }

    @Test
    fun stopsOnSuccess() {
        val rig = Rig()
        rig.retry.start(pc)
        rig.ticker.advance(2_000)
        // The attempt reaches the PC's pairing prompt, then connects: the service cancels on either.
        rig.retry.cancel()
        rig.ticker.advance(200_000)
        assertEquals(1, rig.attempts.size)
        assertNull(rig.retry.state)
        assertTrue(rig.expired.isEmpty())
    }

    @Test
    fun anotherFailureNeedsTheUserAndEndsIt() {
        val rig = Rig()
        rig.retry.start(pc)
        rig.ticker.advance(2_000)
        rig.retry.onAttemptEnded("pairing_failed")
        assertNull(rig.retry.state)
        rig.ticker.advance(10_000)
        assertEquals(1, rig.attempts.size)
    }

    @Test
    fun anErrorTheUserMustActOnEndsTheRetryAndIsNotAbsorbed() {
        // Rejected or timed out on the PC (pairing_failed), the PC needs an update (protocol), refused (handshake_rejected).
        for (code in listOf("pairing_failed", "protocol", "handshake_rejected")) {
            val rig = Rig()
            rig.retry.start(pc)
            rig.ticker.advance(PairingRetry.RETRY_MS)
            assertFalse("$code in flight must reach the user", rig.retry.onEngineError(code))
            assertNull(rig.retry.state)

            // The attempt got the PC's code (PairingPrompt cancels the retry), then the user rejected it.
            rig.retry.start(pc)
            rig.ticker.advance(PairingRetry.RETRY_MS)
            rig.retry.cancel()
            assertFalse("$code after the prompt must reach the user", rig.retry.onEngineError(code))
        }
    }

    @Test
    fun anErrorAfterTheWindowClosedIsAbsorbedBecauseTheUserWasTold() {
        val rig = Rig()
        rig.retry.start(pc)
        rig.ticker.advance(PairingRetry.WINDOW_MS)
        assertEquals(listOf(pc), rig.expired)
        assertTrue(rig.retry.onEngineError("pairing_failed"))
    }

    @Test
    fun aNetworkErrorKeepsRetrying() {
        val rig = Rig()
        rig.retry.start(pc)
        rig.ticker.advance(2_000)
        rig.retry.onAttemptEnded("io")
        rig.ticker.advance(2_000)
        assertEquals(2, rig.attempts.size)
    }

    @Test
    fun cancellingWhileAnAttemptIsInFlightSwallowsPairingClosedAndIoWithoutRestartOrToast() {
        for (trailingCode in listOf("pairing_closed", "io")) {
            val ticker = FakeTicker()
            var retryCount = 0
            lateinit var retry: PairingRetry
            retry = PairingRetry(
                ticker,
                connect = { retryCount++ },
                onChange = {},
                onExpired = {},
            )

            // Start retry and advance 2 s so a retry attempt is in flight.
            retry.start(pc)
            assertEquals(ConnectHelp.PairingClosed(pc.pcName), retry.state)
            ticker.advance(PairingRetry.RETRY_MS)
            assertTrue(retry.attemptInFlight)
            assertEquals(1, retryCount)

            // User taps Cancel while the engine attempt is still in flight.
            retry.cancel(swallowInFlight = true)
            assertNull(retry.state)
            assertFalse(retry.attemptInFlight)

            // An unrelated non-connect error does not consume the stale guard.
            assertFalse(retry.onEngineError("not_connected"))

            // The cancelled in-flight attempt finishes with pairing_closed or io: absorbed silently.
            assertTrue("$trailingCode must be absorbed after cancel", retry.onEngineError(trailingCode))
            assertNull(retry.state)
            ticker.advance(PairingRetry.WINDOW_MS)
            assertEquals(1, retryCount)

            // Once the stale attempt was consumed, a later error is not swallowed.
            assertFalse(retry.onEngineError("pairing_closed"))
        }
    }

    @Test
    fun cancellingForANewConnectDoesNotSwallowTheNewConnectsErrors() {
        val ticker = FakeTicker()
        lateinit var retry: PairingRetry
        retry = PairingRetry(ticker, connect = {}, onChange = {}, onExpired = {})
        retry.start(pc)
        ticker.advance(PairingRetry.RETRY_MS)
        assertTrue(retry.attemptInFlight)

        retry.cancel(swallowInFlight = false)
        assertFalse(retry.onEngineError("pairing_closed"))
        assertFalse(retry.onEngineError("io"))
    }

    @Test
    fun replacingAReconnectWithPairingRetryDoesNotLeaveReconnectInFlightStuck() {
        val ticker = FakeTicker()
        val attempts = AttemptTracker()
        val retry = PairingRetry(
            ticker,
            connect = { attempts.begin(AttemptOwner.PAIRING_RETRY) },
            onChange = {},
            onExpired = {},
        )

        attempts.begin(AttemptOwner.AUTO_RECONNECT)
        assertTrue(attempts.isInFlight(AttemptOwner.AUTO_RECONNECT))

        retry.start(pc)
        ticker.advance(PairingRetry.RETRY_MS)
        assertTrue(retry.attemptInFlight)
        assertFalse("replaced reconnect must clear immediately", attempts.isInFlight(AttemptOwner.AUTO_RECONNECT))
        val pairingToken = attempts.current

        assertEquals(AttemptOwner.PAIRING_RETRY, attempts.onError(pairingToken, "io"))
        assertTrue(retry.onEngineError("io"))
        assertFalse("attemptInFlight must not stay stuck after pairing retry error", attempts.inFlight)
    }

    @Test
    fun ac8PairingRetryRebuildsDevicesOnlyOnStartAndEndAcrossTwoMinutes() {
        val rig = Rig()
        rig.retry.start(pc)
        assertEquals(1, rig.changes)
        rig.refuseEveryAttemptFor(PairingRetry.WINDOW_MS + 1_000L)
        assertTrue("retry should run ~58 attempts over 2 minutes", rig.attempts.size >= 50)
        assertNull(rig.retry.state)
        assertEquals("shown state changes only at start and end, not on every attempt", 2, rig.changes)
    }
}
