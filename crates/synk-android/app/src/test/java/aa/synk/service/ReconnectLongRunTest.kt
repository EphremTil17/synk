package aa.synk.service

import aa.synk.service.HostFollow.Endpoint
import aa.synk.service.HostFollow.Seen
import org.junit.Assert.assertEquals
import org.junit.Assert.assertNotNull
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test
import kotlin.random.Random

/**
 * Days of a phone and a PC in 100 ms steps: the PC quits, returns, moves and drops the link while
 * the phone hears its beacons as the engine reports them (a row for 10 s after the last one, an
 * event when the list changes). After every step: something is scheduled whenever reconnecting is
 * on with nothing in flight, and nothing but the one check is while the phone waits for the PC.
 */
class ReconnectLongRunTest {

    private class World(private val beaconEveryMs: Long = 2_000L) {
        var now = 0L

        // The PC: whether Synk runs there, where it answers, and where its beacons come from.
        var running = true
        var answers = Endpoint(FIRST, PORT)
        var beacons = Endpoint(DEAD, PORT)

        // What a dial that does not connect ends with; an identity failure only at a beacon's address.
        var failure = "io"

        var remembered = answers
        var connected = false
        val dials = mutableListOf<Endpoint>()

        // Addresses other than the remembered one that failed since that one was dialed.
        private val unreachable = mutableSetOf<Endpoint>()

        private var row: Endpoint? = null
        private var rowHeardAt = 0L
        private var nextBeaconAt = 0L
        private var timerAt: Long? = null
        private var inFlight: Pair<AttemptOwner, Endpoint>? = null
        private var resultAt = 0L
        private var timersWhileWaiting = 0

        val auto = AutoConnect(
            hostStatus = HostStatus(),
            nowMs = { now },
            lastHost = { remembered },
            lastHostId = { "pc-1" },
            connected = { connected },
            schedule = { delay -> timerAt = delay?.let { now + it } },
            connect = { owner, target ->
                assertNull("two dials at once", inFlight)
                if (target == remembered) unreachable.clear()
                assertTrue("$target dialed again before $remembered", target !in unreachable)
                dials += target
                inFlight = owner to target
                resultAt = now + DIAL_MS
            },
            onNotificationChanged = {},
        )

        private fun seen() = listOfNotNull(row).map { Seen("pc-1", it.ip, it.port, trusted = true, compatible = true) }

        private fun hostsChanged() {
            if (!connected) auto.onHosts(seen(), idle = inFlight == null)
        }

        private fun hear() {
            if (connected) return
            val changed = row != beacons
            row = beacons
            rowHeardAt = now
            if (changed) hostsChanged()
        }

        private fun dialEnds() {
            val (owner, target) = inFlight ?: return
            if (now < resultAt) return
            inFlight = null
            if (running && target == answers) {
                connected = true
                remembered = target
                unreachable.clear()
                row = null
                auto.onConnected("pc-1", target.ip)
            } else {
                val code = if (failure == "peer_mismatch" && owner != AttemptOwner.BEACON_FOLLOW) "io" else failure
                if (target != remembered && (code == "io" || code == "protocol")) unreachable += target
                auto.onAttemptFailed(owner, code, "", "pc-1", target.ip)
                if (code == "peer_mismatch") auto.onDisconnected(code)
            }
        }

        private fun step() {
            now += STEP_MS
            if (row != null && now - rowHeardAt >= 10_000L) {
                row = null
                hostsChanged()
            }
            if (now >= nextBeaconAt) {
                nextBeaconAt = now + beaconEveryMs
                if (running) hear()
            }
            dialEnds()
            val due = timerAt
            if (due != null && now >= due) {
                timerAt = null
                if (auto.policy.waitingForPc) timersWhileWaiting++
                auto.retry(seen(), idle = !connected && inFlight == null)
            }
            check()
        }

        private fun check() {
            val policy = auto.policy
            if (policy.armed && !connected && inFlight == null) assertNotNull("armed, idle, nothing scheduled at $now", timerAt)
            if (connected) assertNull("connected with a retry scheduled at $now", timerAt)
            if (!policy.waitingForPc) timersWhileWaiting = 0
            assertTrue("$timersWhileWaiting timers while waiting at $now", timersWhileWaiting + (if (policy.waitingForPc && timerAt != null) 1 else 0) <= 1)
        }

        fun run(ms: Long) {
            val end = now + ms
            while (now < end) step()
        }

        /** Runs until the link is up, at most [ms]. */
        fun reconnects(what: String, ms: Long) {
            val from = now
            while (!connected && now < from + ms) step()
            assertTrue("$what: not connected after $ms ms, dialed ${dials.takeLast(6).map { it.ip }}", connected)
        }

        fun drop() {
            connected = false
            auto.onDisconnected("timeout")
        }

        /** Synk quits on the PC, which still sends one beacon after it closed the session. */
        fun quit() {
            connected = false
            running = false
            auto.onDisconnected("host_closed")
            hear()
        }

        fun networkCameUp() {
            if (!connected && inFlight == null) auto.onNetworkAvailable()
            check()
        }

        fun share() {
            if (!connected) auto.connectForSend(idle = inFlight == null)
            check()
        }

        fun assertWaiting(what: String) {
            assertTrue("$what: armed=${auto.policy.armed}", auto.policy.waitingForPc)
            assertNull("$what: still on a timer", timerAt)
            assertEquals(what, "Not connected · Open Synk to connect", auto.notificationText(null, noLocalNetwork = false, lastHostName = "Desk PC"))
        }
    }

    private companion object {
        const val STEP_MS = 100L
        const val DIAL_MS = 700L
        const val HOUR = 3_600_000L
        const val PORT = 41721
        const val FIRST = "192.168.1.20"
        const val DEAD = "192.168.1.21"
    }

    @Test
    fun aPcWithADeadSecondAddressIsFoundAfterEveryQuitDropAndMove() {
        val w = World()
        w.auto.resume()
        w.reconnects("start", 10_000L)
        repeat(24) { day ->
            w.run(60_000L)
            w.drop()
            w.reconnects("day $day, dropped", 15_000L)

            w.run(60_000L)
            val dialed = w.dials.size
            w.quit()
            w.run(HOUR)
            w.assertWaiting("day $day, an hour after the quit")
            assertTrue("day $day: ${w.dials.size - dialed} dials to a PC that quit", w.dials.size - dialed <= 6)
            w.running = true
            // Heard, dialed at the dead address, then at the remembered one after the longest backoff at most.
            w.reconnects("day $day, Synk reopened", 35_000L)

            // It quits, and comes back at an address nobody dialed before, where its beacons come from too.
            w.run(60_000L)
            w.quit()
            w.run(HOUR)
            w.answers = Endpoint("192.168.1.${30 + day}", PORT)
            w.beacons = w.answers
            w.running = true
            val before = w.dials.size
            w.reconnects("day $day, moved", 5_000L)
            assertEquals("day $day: the first heard beacon is dialed there", listOf(w.answers), w.dials.drop(before))
            // Its beacons then come from the dead second address again.
            w.beacons = Endpoint(DEAD, PORT)
        }
    }

    @Test
    fun aPcHeardOnlyNowAndThenIsStillReachedAtItsRememberedAddress() {
        // A phone in the background: one beacon in 45 s gets through, so the PC leaves the list in between.
        val w = World(beaconEveryMs = 45_000L)
        w.auto.resume()
        w.reconnects("start", 10_000L)
        repeat(24) { day ->
            w.run(60_000L)
            w.quit()
            w.run(HOUR)
            w.assertWaiting("day $day, an hour after the quit")
            w.running = true
            w.reconnects("day $day, Synk reopened", 100_000L)
        }
    }

    @Test
    fun anyOrderOfEventsKeepsReconnectingScheduledAndEndsConnected() {
        for (seed in 1..40) {
            val random = Random(seed)
            val w = World(beaconEveryMs = if (seed % 2 == 0) 2_000L else 25_000L)
            w.auto.resume()
            repeat(300) {
                when (random.nextInt(8)) {
                    0 -> if (w.connected) w.drop()
                    1 -> if (w.connected) w.quit() else w.running = false
                    2 -> w.running = true
                    3 -> w.beacons = Endpoint("192.168.1.${30 + random.nextInt(3)}", PORT)
                    4 -> if (!w.connected) w.answers = if (random.nextBoolean()) w.beacons else w.remembered
                    5 -> w.networkCameUp()
                    6 -> if (random.nextInt(4) == 0) w.share()
                    else -> w.failure = listOf("io", "protocol", "peer_mismatch", "host_busy").random(random)
                }
                w.run(random.nextLong(100L, 60_000L))
            }
            w.failure = "io"
            w.running = true
            if (!w.connected) w.answers = w.remembered
            // Longer than an address stays blocked after an identity failure.
            w.reconnects("seed $seed", 400_000L)
        }
    }

    @Test
    fun aMovedPcWhoseFirstDialsFailIsReachedOnceItAnswers() {
        val w = World()
        w.auto.resume()
        w.reconnects("start", 10_000L)
        w.run(60_000L)
        w.quit()
        w.run(HOUR)
        // Heard at the new address, but not answering there yet; the remembered one stays dead.
        w.beacons = Endpoint("192.168.1.40", PORT)
        w.answers = Endpoint("192.168.1.41", PORT)
        w.running = true
        w.run(HOUR)
        w.answers = w.beacons
        w.reconnects("answers at last", 65_000L)
        assertEquals(w.beacons, w.remembered)
    }
}
