package aa.synk.service

import aa.synk.ConnectHelp
import aa.synk.ConnectHelp.Reason
import aa.synk.ui.views.DevicesView
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test

class DetectWatchTest {

    private class Rig(var facts: NetFacts = WIFI) {
        val ticker = FakeTicker()
        var changes = 0
        val watch = DetectWatch(ticker, { facts }) { changes++ }
    }

    private companion object {
        val WIFI = NetFacts(localNetwork = true, hotspot = false, vpn = false, permitted = true)
        val MOBILE_ONLY = NetFacts(localNetwork = false, hotspot = false, vpn = false, permitted = true)
        val HOTSPOT = NetFacts(localNetwork = false, hotspot = true, vpn = false, permitted = true)
    }

    @Test
    fun mobileDataOnlyOrWifiAndHotspotOffIsNoLocalNetworkAtOnce() {
        val rig = Rig(MOBILE_ONLY)
        rig.watch.setSearching(true)
        assertEquals(Reason.NO_LOCAL_NETWORK, rig.watch.reason)
    }

    @Test
    fun aHotspotIsALocalNetwork() {
        val rig = Rig(HOTSPOT)
        rig.watch.setSearching(true)
        assertNull(rig.watch.reason)
        rig.ticker.advance(DetectWatch.NO_BEACON_MS)
        assertEquals(Reason.NOTHING_FOUND, rig.watch.reason)
    }

    @Test
    fun aDeniedPermissionComesFirst() {
        val rig = Rig(MOBILE_ONLY.copy(permitted = false))
        rig.watch.setSearching(true)
        assertEquals(Reason.PERMISSION_DENIED, rig.watch.reason)
    }

    @Test
    fun onWifiNoBeaconForEightSecondsIsNothingFoundAndABeaconClearsIt() {
        val rig = Rig()
        rig.watch.setSearching(true)
        rig.ticker.advance(DetectWatch.NO_BEACON_MS - 1)
        assertNull(rig.watch.reason)
        rig.ticker.advance(1)
        assertEquals(Reason.NOTHING_FOUND, rig.watch.reason)
        rig.watch.onHosts(1)
        assertNull(rig.watch.reason)
        // The PC disappears from the list: another 8 s before it says so again.
        rig.watch.onHosts(0)
        rig.ticker.advance(DetectWatch.NO_BEACON_MS - 1)
        assertNull(rig.watch.reason)
        rig.ticker.advance(1)
        assertEquals(Reason.NOTHING_FOUND, rig.watch.reason)
    }

    @Test
    fun aVpnExplainsNothingFound() {
        val rig = Rig(WIFI.copy(vpn = true))
        rig.watch.setSearching(true)
        assertNull(rig.watch.reason)
        rig.ticker.advance(DetectWatch.NO_BEACON_MS)
        assertEquals(Reason.VPN, rig.watch.reason)
    }

    @Test
    fun aKnownPcUnreachableForTenSecondsIsNothingFoundEvenWhileHeard() {
        val rig = Rig()
        rig.watch.setSearching(true)
        rig.watch.onHosts(1)
        rig.watch.onAttemptStarted()
        rig.ticker.advance(5_000)
        rig.watch.onAttemptFailed(network = true)
        assertNull(rig.watch.reason)
        rig.ticker.advance(4_999)
        assertNull(rig.watch.reason)
        rig.ticker.advance(1)
        assertEquals(Reason.NOTHING_FOUND, rig.watch.reason)
        rig.watch.onConnected()
        assertNull(rig.watch.reason)
    }

    @Test
    fun aRefusalIsNeverBlamedOnTheNetwork() {
        val rig = Rig()
        rig.watch.setSearching(true)
        rig.watch.onHosts(1)
        rig.watch.onAttemptStarted()
        rig.watch.onAttemptFailed(network = false)
        rig.ticker.advance(60_000)
        assertNull(rig.watch.reason)
    }

    @Test
    fun nothingIsSaidWhenNotLookingAndTheWaitRestartsWhenTheNetworkComesBack() {
        val rig = Rig(MOBILE_ONLY)
        rig.watch.setSearching(false)
        rig.ticker.advance(60_000)
        assertNull(rig.watch.reason)

        rig.watch.setSearching(true)
        rig.ticker.advance(30_000)
        assertEquals(Reason.NO_LOCAL_NETWORK, rig.watch.reason)
        rig.facts = WIFI
        rig.watch.refresh()
        assertNull(rig.watch.reason)
        rig.ticker.advance(DetectWatch.NO_BEACON_MS)
        assertEquals(Reason.NOTHING_FOUND, rig.watch.reason)
        rig.watch.setSearching(false)
        assertNull(rig.watch.reason)
    }

    @Test
    fun aBackgroundFailureDoesNotCarryIntoALaterSearch() {
        val rig = Rig()
        // Background reconnect fails while nobody is looking (PC asleep overnight).
        rig.watch.onAttemptStarted()
        rig.watch.onAttemptFailed(network = true)
        rig.ticker.advance(60_000)
        assertNull(rig.watch.reason)

        // Later the user opens Devices and the PC's beacon is heard: no stale NOTHING_FOUND.
        rig.watch.setSearching(true)
        rig.watch.onHosts(1)
        assertNull(rig.watch.reason)
        rig.ticker.advance(DetectWatch.UNREACHABLE_MS)
        assertNull(rig.watch.reason)
    }

    @Test
    fun aTargetBeaconClearsTheUnreachableMarkDuringASearch() {
        val rig = Rig()
        rig.watch.setSearching(true)
        rig.watch.onAttemptStarted()
        rig.watch.onAttemptFailed(network = true)
        rig.ticker.advance(DetectWatch.UNREACHABLE_MS)
        assertEquals(Reason.NOTHING_FOUND, rig.watch.reason)

        // The PC wakes up and its beacon arrives: unreachable mark clears at once.
        rig.watch.onHosts(1)
        assertNull(rig.watch.reason)
        rig.ticker.advance(DetectWatch.UNREACHABLE_MS)
        assertNull(rig.watch.reason)
    }

    @Test
    fun aReplacedAttemptDoesNotBackdateALaterNetworkFailure() {
        val rig = Rig()
        rig.watch.setSearching(true)
        rig.watch.onHosts(1)
        // First attempt starts and is replaced silently (no error).
        rig.watch.onAttemptStarted()
        rig.ticker.advance(60_000)
        // A new attempt starts and fails 1 s later: the 10 s clock runs from the new attempt, not 60 s ago.
        rig.watch.onAttemptStarted()
        rig.ticker.advance(1_000)
        rig.watch.onAttemptFailed(network = true)
        assertNull(rig.watch.reason)
        rig.ticker.advance(DetectWatch.UNREACHABLE_MS - 1_001)
        assertNull(rig.watch.reason)
        rig.ticker.advance(1)
        assertEquals(Reason.NOTHING_FOUND, rig.watch.reason)
    }

    @Test
    fun aHeardPcSuppressesPermissionDeniedUntilBeaconsStop() {
        val rig = Rig(WIFI.copy(permitted = false))
        rig.watch.setSearching(true)
        assertEquals(Reason.PERMISSION_DENIED, rig.watch.reason)

        // A beacon arrives: the PC is heard, so no blocking notice may show.
        rig.watch.onHosts(1)
        assertNull(rig.watch.reason)
        rig.ticker.advance(DetectWatch.NO_BEACON_MS)
        assertNull(rig.watch.reason)

        // Beacons stop and the host expires from the discovered list: PERMISSION_DENIED returns.
        rig.watch.onHosts(0)
        assertEquals(Reason.PERMISSION_DENIED, rig.watch.reason)
    }

    @Test
    fun aHeardPcSuppressesNoLocalNetworkUntilBeaconsStop() {
        val rig = Rig(MOBILE_ONLY)
        rig.watch.setSearching(true)
        assertEquals(Reason.NO_LOCAL_NETWORK, rig.watch.reason)

        rig.watch.onHosts(1)
        assertNull(rig.watch.reason)

        rig.watch.onHosts(0)
        assertEquals(Reason.NO_LOCAL_NETWORK, rig.watch.reason)
    }

    @Test
    fun ac8OwnHotspotOnWithNoPcHeardForEightSecondsShowsPrivateNetworkAdviceWithNoHotspotButton() {
        val rig = Rig(HOTSPOT)
        rig.watch.setSearching(true)
        assertNull(rig.watch.help)
        rig.ticker.advance(DetectWatch.NO_BEACON_MS)

        val help = requireNotNull(rig.watch.help)
        assertEquals(ConnectHelp.NotDetecting(Reason.NOTHING_FOUND, hotspotOn = true), help)

        val card = requireNotNull(DevicesView.help(help, hotspotOpens = true))
        assertEquals(
            "Your hotspot is on, but no PC is reachable on it. If your PC is connected to this hotspot, set that " +
                "network to Private on the PC: Settings > Network & internet > (your hotspot) > Private network.",
            card.detail,
        )
        assertEquals(DevicesView.HelpAction.NONE, card.action)
        assertNull(card.actionLabel)
        assertNull(card.note)
        assertFalse(listOfNotNull(card.title, card.detail, card.message, card.note).any { it.contains("Use your phone's hotspot") })

        // Switching from Wi-Fi to hotspot while NOTHING_FOUND is shown notifies listeners and drops the hotspot button.
        val wifiRig = Rig(WIFI)
        wifiRig.watch.setSearching(true)
        wifiRig.ticker.advance(DetectWatch.NO_BEACON_MS)
        assertEquals(ConnectHelp.NotDetecting(Reason.NOTHING_FOUND, hotspotOn = false), wifiRig.watch.help)
        val changesBefore = wifiRig.changes
        wifiRig.facts = HOTSPOT
        wifiRig.watch.refresh()
        assertTrue(wifiRig.changes > changesBefore)
        assertEquals(ConnectHelp.NotDetecting(Reason.NOTHING_FOUND, hotspotOn = true), wifiRig.watch.help)
    }
}
