package aa.synk.service

import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test

class NetLocksTest {

    @Test
    fun aDisconnectedPhoneListensForBeaconsOnAnyScreenThatCanReconnect() {
        assertTrue(NetLocks.multicastWanted(discoveryWanted = true, connected = false))
    }

    @Test
    fun noBeaconsAreNeededOnceConnectedOrWhenNothingIsShown() {
        assertFalse(NetLocks.multicastWanted(discoveryWanted = true, connected = true))
        assertFalse(NetLocks.multicastWanted(discoveryWanted = false, connected = false))
    }

    @Test
    fun lowLatencyNeedsTheTrackpadOnScreenAndAConnection() {
        assertTrue(NetLocks.lowLatencyWanted(trackpadVisible = true, connected = true))
        assertFalse(NetLocks.lowLatencyWanted(trackpadVisible = true, connected = false))
        assertFalse(NetLocks.lowLatencyWanted(trackpadVisible = false, connected = true))
    }

    @Test
    fun theHighPerformanceWifiLockIsTakenOnlyWhereItStillWorks() {
        assertTrue(NetLocks.highPerfWifiWorks(33))
        assertFalse("Android 14 turns it into a foreground-only low-latency lock", NetLocks.highPerfWifiWorks(34))
    }

    @Test
    fun transferLocksAreHeldOnlyWhileATransferRunsOverALiveLink() {
        assertTrue(NetLocks.transferWanted(transfersActive = true, connected = true))
        assertFalse(NetLocks.transferWanted(transfersActive = true, connected = false))
        assertFalse(NetLocks.transferWanted(transfersActive = false, connected = true))
    }
}
