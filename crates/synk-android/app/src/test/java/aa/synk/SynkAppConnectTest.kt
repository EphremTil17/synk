package aa.synk

import aa.synk.service.AttemptOwner
import aa.synk.service.AttemptTracker
import aa.synk.service.AutoConnect
import aa.synk.service.DetectWatch
import aa.synk.service.FakeTicker
import aa.synk.service.HostFollow
import aa.synk.service.NetFacts
import aa.synk.service.PairingRetry
import org.junit.Assert.assertEquals
import org.junit.Assert.assertNotNull
import org.junit.Test

class SynkAppConnectTest {

    // A SynkApp as onCreate leaves it, without Android or the native library: the engine counts
    // as running and the JNI connect is recorded.
    private fun app(calls: MutableList<Boolean>): SynkApp {
        val app = SynkApp()
        val ticker = FakeTicker()
        fun set(name: String, value: Any) {
            SynkApp::class.java.getDeclaredField(name).apply { isAccessible = true }.set(app, value)
        }
        set("prefs", ChoicesTest.MemoryPrefs())
        set("engineReady", true)
        set("attempts", AttemptTracker())
        set("pairingRetry", PairingRetry(ticker, connect = {}, onChange = {}, onExpired = {}))
        set("detectWatch", DetectWatch(ticker, { NetFacts(localNetwork = true, hotspot = false, vpn = false, permitted = true) }, {}))
        app.nativeConnect = { _, _, _, userInitiated ->
            calls += userInitiated
            calls.size.toLong()
        }
        app.sendWaiting = { false }
        return app
    }

    private fun event(json: String) = EngineJsonTest.TestJson.parse(json)

    private fun prompt(generation: Long) =
        event("""{"type":"PairingPrompt","generation":$generation,"host_name":"Desk PC","sas_code":"123456","fingerprint_short":"ab:cd"}""")

    @Test
    fun sharedAddressFollowsTheConnectedPcAndNeverGuessesAMissingId() {
        val app = app(mutableListOf())
        val ip = "192.168.1.20"
        app.connect(ip, 41721, false, AttemptOwner.AUTO_RECONNECT, deviceId = "pc-1")
        app.onConnected(ip, "Desk", "pc-2")
        assertEquals("pc-2", app.lastHostId)
        val other = HostFollow.Seen("pc-1", ip, 41721, trusted = true, compatible = true)
        val moved = other.copy(deviceId = "pc-2", ip = "192.168.1.23")
        val target = HostFollow.target(app.lastHostId, listOf(other, moved), true, true, 0L, null)
        assertEquals(HostFollow.Endpoint(moved.ip, moved.port), target)

        app.connect(ip, 41721, false, deviceId = "pc-1")
        app.onConnected(moved.ip, "Desk", "")
        assertEquals(null, app.lastHostId)
        assertEquals(moved.ip, app.lastHostIp)
    }

    @Test
    fun cancelAbortsOnlyThatRetryAndRejectsItsQueuedPromptEvenAfterANewConnect() {
        val app = app(mutableListOf())
        val cancelled = mutableListOf<Long>()
        app.nativeCancelRetry = { cancelled += it }
        app.connect("192.168.1.20", 41721, true, AttemptOwner.PAIRING_RETRY)
        app.cancelPairingRetry()
        assertEquals(listOf(1L), cancelled)
        assertEquals(false, app.acceptsEvent(prompt(1)))
        app.connect("192.168.1.20", 41721, true)
        app.cancelPairingRetry()
        assertEquals(listOf(1L), cancelled)
        assertEquals(false, app.acceptsEvent(prompt(1)))
        assertEquals(true, app.acceptsEvent(prompt(2)))
        app.connect("192.168.1.20", 41721, true, AttemptOwner.PAIRING_RETRY)
        assertEquals(true, app.acceptsEvent(prompt(3)))
    }

    @Test
    fun theServiceDropsAnOlderAttemptsPromptAndErrorAndKeepsEventsWithoutAGeneration() {
        val app = app(mutableListOf())
        app.connect("192.168.1.20", 41721, true, AttemptOwner.PAIRING_RETRY)
        app.connect("192.168.1.20", 41721, false)
        assertEquals(false, app.acceptsEvent(prompt(1)))
        assertEquals(false, app.acceptsEvent(event("""{"type":"Error","generation":1,"code":"pairing_failed","message":"Pairing failed"}""")))
        assertEquals(true, app.acceptsEvent(event("""{"type":"Error","generation":2,"code":"io","message":"Network error"}""")))
        assertEquals(true, app.acceptsEvent(event("""{"type":"Disconnected","reason":"","code":"switched"}""")))
    }

    @Test
    fun forgettingTheLastPcStopsReconnectingAtOnce() {
        val app = app(mutableListOf())
        var stops = 0
        app.onStopReconnecting = { stops++ }
        app.connect("192.168.1.20", 41721, false, AttemptOwner.AUTO_RECONNECT, deviceId = "pc-1")
        app.onConnected("192.168.1.20", "Desk PC", "pc-1")
        assertEquals(0, stops)
        app.forgetLastHost()
        assertEquals("forgetting the last PC must stop reconnecting now", 1, stops)
        assertEquals(null, app.lastHostIp)
    }

    @Test
    fun aConnectTheEngineRefusesLeavesReconnectingOnForTheLiveSession() {
        for ((code, next) in listOf("timeout" to "retries", "host_closed" to "waits for the PC")) {
            val app = app(mutableListOf())
            var pending: Long? = null
            val auto = AutoConnect(
                hostStatus = app.hostStatus,
                nowMs = { 0L },
                lastHost = { HostFollow.Endpoint("192.168.1.20", 41721) },
                lastHostId = { "pc-1" },
                connected = { app.connectedHost != null },
                schedule = { pending = it },
                connect = { _, _ -> },
                onNotificationChanged = {},
            )
            app.onStopReconnecting = auto::onUserConnect
            app.connectedHost = "Desk PC"
            auto.onConnected("pc-1", "192.168.1.20")
            app.nativeConnect = { _, _, _, _ -> 0L }
            app.connect("desk-pc", 41721, false)
            app.connectedHost = null
            auto.onDisconnected(code)
            assertNotNull("$code: $next", pending)
            assertEquals(code, code == "timeout", auto.policy.armed)
            assertEquals(code, code == "host_closed", auto.policy.waitingForPc)
        }
    }

    // An app whose pairing retry waits for the PC and whose service would connect for something shared.
    private class Pairing(app: SynkApp) {
        val ticker = FakeTicker()
        var connects = 0
        val retry = PairingRetry(
            ticker,
            connect = { app.connect(it.ip, it.port, pairingMode = true, owner = AttemptOwner.PAIRING_RETRY) },
            onChange = {},
            onExpired = { app.onPairingRetryEnded() },
        )

        init {
            SynkApp::class.java.getDeclaredField("pairingRetry").apply { isAccessible = true }.set(app, retry)
            app.onConnectForSend = { connects++ }
            retry.start(PairingRetry.Target("192.168.1.30", 41721, "Studio PC"))
        }

        // The service's handling of an Error of the retry's attempt.
        fun attemptFails(app: SynkApp, code: String) {
            app.attempts.onError(app.attempts.current, code)
            retry.onEngineError(code)
            app.onPairingRetryEnded()
        }
    }

    @Test
    fun whatWasSharedDuringAPairingRetryIsSentWhenItEndsWithoutAConnection() {
        for (waiting in listOf(true, false)) {
            val expected = if (waiting) 1 else 0

            val cancelled = app(mutableListOf()).apply { sendWaiting = { waiting } }
            cancelled.nativeCancelRetry = {}
            Pairing(cancelled).let {
                it.ticker.advance(PairingRetry.RETRY_MS)
                assertEquals("while pairing", 0, it.connects)
                cancelled.cancelPairingRetry()
                assertEquals("cancelled", expected, it.connects)
            }

            val rejected = app(mutableListOf()).apply { sendWaiting = { waiting } }
            Pairing(rejected).let {
                it.ticker.advance(PairingRetry.RETRY_MS)
                it.attemptFails(rejected, "pairing_closed")
                assertEquals("the retry goes on", 0, it.connects)
                it.ticker.advance(PairingRetry.RETRY_MS)
                it.attemptFails(rejected, "pairing_failed")
                assertEquals("rejected", expected, it.connects)
            }

            // It runs out during an attempt, which must end first: a connect would replace it.
            val ranOut = app(mutableListOf()).apply { sendWaiting = { waiting } }
            Pairing(ranOut).let {
                it.ticker.advance(PairingRetry.WINDOW_MS)
                assertEquals("its last attempt is still running", 0, it.connects)
                it.attemptFails(ranOut, "io")
                assertEquals("ran out during an attempt", expected, it.connects)
            }

            // It runs out between two attempts.
            val quiet = app(mutableListOf()).apply { sendWaiting = { waiting } }
            Pairing(quiet).let {
                it.ticker.advance(PairingRetry.WINDOW_MS - 1_000L)
                it.attemptFails(quiet, "pairing_closed")
                it.ticker.advance(1_000L)
                assertEquals("ran out", expected, it.connects)
            }
        }
    }

    @Test
    fun aPairingThatSucceedsOrIsReplacedByTheUsersConnectStartsNothingForAShare() {
        val app = app(mutableListOf()).apply { sendWaiting = { true } }
        val pairing = Pairing(app)
        pairing.ticker.advance(PairingRetry.RETRY_MS)
        app.attempts.onConnected(app.attempts.current)
        app.connectedHost = "Studio PC"
        pairing.retry.cancel()
        app.onPairingRetryEnded()
        assertEquals(0, pairing.connects)

        val replaced = app(mutableListOf()).apply { sendWaiting = { true } }
        val other = Pairing(replaced)
        replaced.connect("192.168.1.20", 41721, false)
        assertEquals(0, other.connects)
    }

    @Test
    fun aConnectThatStartsOrOneRefusedWithoutASessionStopsReconnecting() {
        for ((host, generation) in listOf("Desk PC" to 7L, null to 7L, null to 0L)) {
            val app = app(mutableListOf())
            var stops = 0
            app.onStopReconnecting = { stops++ }
            app.connectedHost = host
            app.nativeConnect = { _, _, _, _ -> generation }
            app.connect("192.168.1.20", 41721, false)
            assertEquals("connected to $host, generation $generation", 1, stops)
        }
    }

    @Test
    fun ac20OnlyAUserConnectReachesTheEngineAsUserInitiated() {
        for (owner in AttemptOwner.entries) {
            val calls = mutableListOf<Boolean>()
            app(calls).connect("192.168.1.20", 41721, pairingMode = owner == AttemptOwner.PAIRING_RETRY, owner = owner)
            assertEquals("userInitiated for $owner", listOf(owner == AttemptOwner.USER_CONNECT), calls)
        }
    }
}
