package aa.synk.service

import aa.synk.service.HostFollow.Endpoint
import aa.synk.service.HostFollow.Seen
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test

class AttemptTrackerTest {

    private val pc = PairingRetry.Target("192.168.1.20", 41721, "Desk PC")
    private val seenPc = Seen("pc-1", "192.168.1.20", 41721, trusted = true, compatible = true)

    private enum class EngineResult { CONNECTED, ERROR_IO, ERROR_PAIRING_CLOSED }

    @Test
    fun theOldSessionsSwitchedDisconnectKeepsTheAttemptThatReplacedIt() {
        // Connect by address while connected: the tracker records the new attempt, then the engine ends the old
        // session with "switched" and the service files that event under the new attempt's token.
        val attempts = AttemptTracker { }
        val token = attempts.begin(AttemptOwner.USER_CONNECT)

        attempts.onDisconnected(token, "switched")

        assertEquals(token, attempts.current)
        assertEquals(AttemptOwner.USER_CONNECT, attempts.onConnected(token))
    }

    @Test
    fun everyOtherDisconnectStillEndsTheCurrentAttempt() {
        for (code in listOf("user", "timeout", "rejected", "replaced", "peer_mismatch", "host_closed", "error")) {
            val attempts = AttemptTracker { }
            val token = attempts.begin(AttemptOwner.AUTO_RECONNECT)

            attempts.onDisconnected(token, code)

            assertNull(code, attempts.current)
        }
    }

    @Test
    fun ac1ReconnectReplacesPairingRetryIgnoresStaleFailureAndRestoresBeaconFollow() {
        val ticker = FakeTicker()
        val policy = ReconnectPolicy { ticker.nowMs() }
        lateinit var retry: PairingRetry
        lateinit var attempts: AttemptTracker
        var pairingToken: AttemptToken? = null

        attempts = AttemptTracker { replaced ->
            if (replaced.owner == AttemptOwner.PAIRING_RETRY) retry.cancel(swallowInFlight = false)
        }
        retry = PairingRetry(
            ticker,
            connect = { pairingToken = attempts.begin(AttemptOwner.PAIRING_RETRY) },
            onChange = {},
            onExpired = {},
        )

        // Pairing retry attempt A is running.
        retry.start(pc)
        ticker.advance(PairingRetry.RETRY_MS)
        val tokenA = requireNotNull(pairingToken)
        assertTrue(retry.attemptInFlight)
        assertTrue(attempts.inFlight)
        assertTrue(attempts.isInFlight(AttemptOwner.PAIRING_RETRY))

        // Automatic reconnect B replaces A: A's in-flight state clears at once.
        policy.arm()
        val tokenB = attempts.begin(AttemptOwner.AUTO_RECONNECT)
        assertFalse(retry.attemptInFlight)
        assertNull(retry.state)
        assertFalse(attempts.isInFlight(AttemptOwner.PAIRING_RETRY))
        assertTrue(attempts.isInFlight(AttemptOwner.AUTO_RECONNECT))

        // Engine reports A's failure: ignored; B remains in flight.
        assertNull(attempts.onError(tokenA, "io"))
        assertTrue(attempts.inFlight)
        assertEquals(tokenB, attempts.current)

        // Engine reports B's success: B connects and attemptInFlight is false afterwards.
        assertEquals(AttemptOwner.AUTO_RECONNECT, attempts.onConnected(tokenB))
        assertFalse(attempts.inFlight)
        policy.onConnected()

        // After a later drop, beacon follow sees idle == true and works again.
        policy.onDisconnected("timeout")
        val idle = !attempts.inFlight && retry.state == null
        assertTrue(idle)
        assertEquals(
            Endpoint("192.168.1.20", 41721),
            HostFollow.target("pc-1", listOf(seenPc), policy.armed, idle, nowMs = 10_000L, lastTriggerMs = null),
        )
    }

    @Test
    fun ac2ReplacingThenNewFailsThenLateOldResultActsOnlyOnNewWithoutRetryStorm() {
        val ticker = FakeTicker()
        val policy = ReconnectPolicy { ticker.nowMs() }
        var pairingAttempts = 0
        lateinit var retry: PairingRetry
        lateinit var attempts: AttemptTracker
        var pairingToken: AttemptToken? = null

        attempts = AttemptTracker { replaced ->
            if (replaced.owner == AttemptOwner.PAIRING_RETRY) retry.cancel(swallowInFlight = false)
        }
        retry = PairingRetry(
            ticker,
            connect = {
                pairingAttempts++
                pairingToken = attempts.begin(AttemptOwner.PAIRING_RETRY)
            },
            onChange = {},
            onExpired = {},
        )

        retry.start(pc)
        ticker.advance(PairingRetry.RETRY_MS)
        val tokenA = requireNotNull(pairingToken)
        assertEquals(1, pairingAttempts)

        // B replaces A.
        policy.arm()
        val tokenB = attempts.begin(AttemptOwner.AUTO_RECONNECT)
        assertFalse(retry.attemptInFlight)

        // B fails: only B's failure is acted on.
        val creditedB = attempts.onError(tokenB, "io")
        assertEquals(AttemptOwner.AUTO_RECONNECT, creditedB)
        assertFalse(attempts.inFlight)
        assertEquals(1_000L, policy.onAttemptFailed("io"))

        // Late results for A arrive (both error and connected): ignored, no retry storm.
        assertNull(attempts.onError(tokenA, "pairing_closed"))
        assertNull(attempts.onConnected(tokenA))
        assertFalse(attempts.inFlight)

        ticker.advance(PairingRetry.WINDOW_MS)
        assertEquals(1, pairingAttempts)
        // Policy backoff was not bumped a second time by A's failure (next delay is 2 s, not 4 s).
        assertEquals(2_000L, policy.onAttemptFailed("io"))
    }

    @Test
    fun ac3EveryPairOfOwnersAndAllResultOrderingsHoldInvariant1() {
        val results = EngineResult.entries
        for (ownerA in AttemptOwner.entries) {
            for (ownerB in AttemptOwner.entries) {
                for (resultA in results) {
                    for (resultB in results) {
                        for (bFirst in listOf(false, true)) {
                            val replaced = mutableListOf<AttemptToken>()
                            val tracker = AttemptTracker { replaced += it }

                            val tokenA = tracker.begin(ownerA)
                            assertTrue(tracker.inFlight)
                            assertEquals(tokenA, tracker.current)
                            assertTrue(replaced.isEmpty())

                            val tokenB = tracker.begin(ownerB)
                            assertTrue(tracker.inFlight)
                            assertEquals(tokenB, tracker.current)
                            assertEquals(listOf(tokenA), replaced)

                            // A non-attempt error must never clear the active attempt.
                            assertNull(tracker.onError(tokenA, "not_connected"))
                            assertNull(tracker.onError(tokenB, "not_connected"))
                            assertEquals(tokenB, tracker.current)

                            fun deliver(token: AttemptToken, result: EngineResult): AttemptOwner? = when (result) {
                                EngineResult.CONNECTED -> tracker.onConnected(token)
                                EngineResult.ERROR_IO -> tracker.onError(token, "io")
                                EngineResult.ERROR_PAIRING_CLOSED -> tracker.onError(token, "pairing_closed")
                            }

                            if (bFirst) {
                                assertEquals(
                                    "$ownerA->$ownerB ($resultA,$resultB,B first): B must be credited",
                                    ownerB,
                                    deliver(tokenB, resultB),
                                )
                                assertFalse(tracker.inFlight)
                                assertNull(
                                    "$ownerA->$ownerB ($resultA,$resultB,B first): late A must be ignored",
                                    deliver(tokenA, resultA),
                                )
                                assertFalse(tracker.inFlight)
                            } else {
                                assertNull(
                                    "$ownerA->$ownerB ($resultA,$resultB,A first): replaced A must be ignored",
                                    deliver(tokenA, resultA),
                                )
                                assertTrue(tracker.inFlight)
                                assertEquals(tokenB, tracker.current)
                                assertEquals(
                                    "$ownerA->$ownerB ($resultA,$resultB,A first): B must be credited",
                                    ownerB,
                                    deliver(tokenB, resultB),
                                )
                                assertFalse(tracker.inFlight)
                            }
                            assertNull(tracker.current)
                        }
                    }
                }
            }
        }
    }

    @Test
    fun ac3OnlyUserConnectSetsUserInitiatedThroughNativeSeam() {
        val synkNative = Class.forName(
            "aa.synk.nativebridge.SynkNative",
            false,
            AttemptTrackerTest::class.java.classLoader,
        )
        synkNative.getDeclaredMethod(
            "connectHost",
            String::class.java,
            Int::class.javaPrimitiveType,
            Boolean::class.javaPrimitiveType,
            Boolean::class.javaPrimitiveType,
        )

        val calls = mutableListOf<Triple<AttemptOwner, Boolean, Boolean>>()
        val tracker = AttemptTracker()
        for (owner in AttemptOwner.entries) {
            var tokenBeforeNative: AttemptToken? = null
            val pairing = owner == AttemptOwner.PAIRING_RETRY
            val token = tracker.start(owner, "192.168.1.20", 41721, pairing) { _, _, mode, userInitiated ->
                tokenBeforeNative = tracker.current
                calls += Triple(owner, mode, userInitiated)
            }
            assertEquals("tracker must record attempt before native connect", token, tokenBeforeNative)
        }
        assertEquals(AttemptOwner.entries.size, calls.size)
        for ((owner, _, userInitiated) in calls) {
            assertEquals(
                "userInitiated must be true only for USER_CONNECT (was $userInitiated for $owner)",
                owner == AttemptOwner.USER_CONNECT,
                userInitiated,
            )
        }
    }
}
