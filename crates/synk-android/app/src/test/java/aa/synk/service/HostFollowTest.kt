package aa.synk.service

import aa.synk.service.HostFollow.Endpoint
import aa.synk.service.HostFollow.Seen
import org.junit.Assert.assertEquals
import org.junit.Assert.assertNull
import org.junit.Test

class HostFollowTest {

    private val home = Seen("pc-1", "192.168.1.20", 41721, trusted = true, compatible = true)
    private val moved = home.copy(ip = "10.42.0.17")

    private fun target(seen: List<Seen>, wantsLink: Boolean = true, idle: Boolean = true, now: Long = 10_000, lastTrigger: Long? = null) =
        HostFollow.target("pc-1", seen, wantsLink, idle, now, lastTrigger)

    @Test
    fun aPairedPcHeardAtANewAddressIsConnectedThere() {
        assertEquals(Endpoint("10.42.0.17", 41721), target(listOf(moved)))
    }

    @Test
    fun aPairedPcHeardAtItsOwnAddressIsConnectedAtOnce() {
        assertEquals(Endpoint("192.168.1.20", 41721), target(listOf(home)))
    }

    @Test
    fun anAttemptInFlightBlocksAnother() {
        assertNull(target(listOf(home), idle = false))
    }

    @Test
    fun aFlappingBeaconStartsAtMostOneAttemptPerTwoSeconds() {
        // The service's loop: every beacon list change asks; an attempt fails at once and the phone is idle again.
        var lastTrigger: Long? = null
        var attempts = 0
        var now = 0L
        repeat(40) {
            now += 250
            val heard = if (it % 2 == 0) listOf(home) else emptyList()
            if (target(heard, now = now, lastTrigger = lastTrigger) != null) {
                attempts++
                lastTrigger = now
            }
        }
        // 10 s of a beacon appearing and vanishing four times a second.
        assertEquals(5, attempts)
        assertNull(target(listOf(home), now = 11_999, lastTrigger = 10_000))
        assertEquals(Endpoint("192.168.1.20", 41721), target(listOf(home), now = 12_000, lastTrigger = 10_000))
    }

    @Test
    fun anUnpairedOrIncompatiblePcIsNeverFollowed() {
        assertNull(target(listOf(moved.copy(trusted = false))))
        assertNull(target(listOf(moved.copy(compatible = false))))
    }

    @Test
    fun anotherPairedPcIsNotTheOneToFollow() {
        assertNull(target(listOf(moved.copy(deviceId = "pc-2"))))
    }

    @Test
    fun nothingWhileConnectedOrNotWantingALink() {
        assertNull(target(listOf(moved), idle = false))
        assertNull(target(listOf(moved), wantsLink = false))
        assertNull(HostFollow.target(null, listOf(moved), wantsLink = true, idle = true, nowMs = 0, lastTriggerMs = null))
    }

    @Test
    fun ac1ForgedBeaconFailingPeerMismatchIsSilentKeepsArmedAndBlocksForFiveMinutes() {
        var now = 0L
        val policy = ReconnectPolicy { now }
        val blocklist = HostFollow.BeaconBlocklist()
        policy.onConnected()
        policy.onDisconnected("timeout")

        // Paired PC P is quiet for 10 s, then a forged beacon with P's id arrives from an attacker.
        now += 10_000L
        val forged = Seen("pc-1", "192.168.1.99", 41721, trusted = true, compatible = true, name = "Desk PC")
        val target = HostFollow.target(
            lastId = "pc-1",
            seen = listOf(forged),
            wantsLink = policy.armed,
            idle = true,
            nowMs = now,
            lastTriggerMs = null,
            blocked = { id, ip -> blocklist.isBlocked(id, ip, now) },
        )
        assertEquals(Endpoint("192.168.1.99", 41721), target)

        // Attempt fails peer_mismatch: silent, still armed, 5-min block.
        assertEquals(false, ReconnectPolicy.shouldToast("peer_mismatch", automaticAttempt = true, beaconFollow = true))
        val delay = policy.onAttemptFailed("peer_mismatch", beaconFollow = true)
        assertEquals(true, policy.armed)
        assertEquals(true, delay != null)
        blocklist.block("pc-1", "192.168.1.99", now)

        // Same PC id from attacker address is not retried within 5 minutes (even right before 5 min).
        now += HostFollow.REJECT_COOLDOWN_MS - 1L
        assertNull(
            HostFollow.target(
                lastId = "pc-1",
                seen = listOf(forged),
                wantsLink = policy.armed,
                idle = true,
                nowMs = now,
                lastTriggerMs = 10_000L,
                blocked = { id, ip -> blocklist.isBlocked(id, ip, now) },
            ),
        )

        // Real PC's own address is still followed during the 5-minute block on the attacker address.
        assertEquals(
            Endpoint("192.168.1.20", 41721),
            HostFollow.target(
                lastId = "pc-1",
                seen = listOf(forged, home),
                wantsLink = policy.armed,
                idle = true,
                nowMs = now,
                lastTriggerMs = 10_000L,
                blocked = { id, ip -> blocklist.isBlocked(id, ip, now) },
            ),
        )

        // At exactly 5 minutes the cooldown expires.
        now += 1L
        assertEquals(
            Endpoint("192.168.1.99", 41721),
            HostFollow.target(
                lastId = "pc-1",
                seen = listOf(forged),
                wantsLink = policy.armed,
                idle = true,
                nowMs = now,
                lastTriggerMs = 10_000L,
                blocked = { id, ip -> blocklist.isBlocked(id, ip, now) },
            ),
        )
    }
}
