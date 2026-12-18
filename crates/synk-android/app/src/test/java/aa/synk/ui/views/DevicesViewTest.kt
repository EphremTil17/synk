package aa.synk.ui.views

import aa.synk.ConnectHelp
import aa.synk.ConnectHelp.Reason
import aa.synk.ui.views.DevicesView.HelpAction
import aa.synk.ui.views.DevicesView.HelpIcon
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNotEquals
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test

class DevicesViewTest {

    @Test
    fun aPcOnAnOlderVersionAsksForAPcUpdate() {
        assertEquals("Update Synk on the PC", DevicesView.updateNotice("pc"))
    }

    @Test
    fun aPcOnANewerVersionAsksForAnAppUpdate() {
        assertEquals("Update this app", DevicesView.updateNotice("phone"))
    }

    @Test
    fun matchingOrMissingVersionsNeedNoUpdate() {
        assertNull(DevicesView.updateNotice(""))
        assertNull(DevicesView.updateNotice("unknown"))
    }

    @Test
    fun aNewPcIsOfferedForPairing() {
        assertEquals(DevicesView.Nearby("On this network · not paired yet", DevicesView.Action.PAIR), DevicesView.nearby(false, "", false))
    }

    @Test
    fun aPairedPcIsOfferedAConnection() {
        assertEquals(DevicesView.Nearby("On this network · paired", DevicesView.Action.CONNECT), DevicesView.nearby(true, "", false))
    }

    @Test
    fun theLinkedPcOffersDisconnect() {
        assertEquals(DevicesView.Nearby("Connected", DevicesView.Action.DISCONNECT), DevicesView.nearby(true, "", true))
        assertEquals(DevicesView.Nearby("Connected", DevicesView.Action.DISCONNECT), DevicesView.nearby(true, "", true, delayUs = 0L))
    }

    @Test
    fun theLinkedPcShowsDelayWhenAvailable() {
        assertEquals(
            DevicesView.Nearby("Connected · 4.8 ms delay", DevicesView.Action.DISCONNECT),
            DevicesView.nearby(trusted = true, updateNeeded = "", connected = true, delayUs = 4_820L),
        )
        assertEquals(listOf("4.8 ms"), DevicesView.connectedParts(4_820L).filter { it.mono }.map { it.text })
    }

    @Test
    fun aPcOnAnotherVersionOnlySaysWhatToUpdate() {
        assertEquals(DevicesView.Nearby("Update Synk on the PC", DevicesView.Action.NONE), DevicesView.nearby(true, "pc", false))
        assertEquals(DevicesView.Nearby("Update this app", DevicesView.Action.UPDATE_APP), DevicesView.nearby(false, "phone", false))
    }

    @Test
    fun ac10Truth12UpdateThisAppLinksToLatestReleasesAndOlderPcExplainsHowToUpdate() {
        val phoneCard = DevicesView.nearby(trusted = true, updateNeeded = "phone", connected = false)
        assertEquals("Update this app", phoneCard.detail)
        assertEquals(DevicesView.Action.UPDATE_APP, phoneCard.action)
        assertEquals("https://github.com/EphremTil17/synk/releases/latest", DevicesView.UPDATE_URL)
        assertEquals("Open Synk on the PC and click Update", DevicesView.updateHint("pc"))
        assertNull(DevicesView.updateHint("phone"))
        assertNull(DevicesView.updateHint(""))
    }

    @Test
    fun noWordingAssumesThePhoneIsAWiFiClient() {
        val lines = listOf(DevicesView.nearby(false, "", false).detail, DevicesView.nearby(true, "", false).detail)
        lines.forEach { assertFalse(it, it.contains("Wi-Fi") || it.contains("LAN")) }
    }

    @Test
    fun noHelpShowsNoCard() {
        assertNull(DevicesView.help(ConnectHelp.None, hotspotOpens = true))
    }

    @Test
    fun aClosedPairingTellsWhatToClickOnThePcAndOffersCancel() {
        val h = requireNotNull(DevicesView.help(ConnectHelp.PairingClosed("STUDIO-PC"), hotspotOpens = true))
        assertEquals(HelpIcon.PC, h.icon)
        assertEquals("STUDIO-PC", h.title)
        assertEquals("Pairing…", h.detail)
        assertEquals("Your PC isn't accepting new phones yet. In Synk on the PC, click Pair new phone.", h.message)
        assertEquals("Pair new phone", h.bold)
        assertEquals(HelpAction.CANCEL_RETRY, h.action)
        assertEquals("Cancel", h.actionLabel)
        assertEquals("Trying again by itself", h.note)
        assertFalse(h.openAdvanced)
    }

    @Test
    fun aClosedPairingNeverBlamesTheNetwork() {
        val h = requireNotNull(DevicesView.help(ConnectHelp.PairingClosed("STUDIO-PC"), hotspotOpens = true))
        assertNoNetworkBlame(h)
        assertNotEquals(HelpAction.OPEN_HOTSPOT, h.action)
    }

    @Test
    fun nothingFoundOffersTheHotspot() {
        val h = requireNotNull(DevicesView.help(ConnectHelp.NotDetecting(Reason.NOTHING_FOUND), hotspotOpens = true))
        assertEquals(HelpIcon.NO_NETWORK, h.icon)
        assertEquals("Not detecting your PC on this network", h.title)
        assertEquals("Make sure both are on the same private network.", h.detail)
        assertNull(h.message)
        assertEquals(HelpAction.OPEN_HOTSPOT, h.action)
        assertEquals("Use your phone's hotspot", h.actionLabel)
        assertEquals("Turn it on, then join it from the PC. Synk finds the PC by itself.", h.note)
        assertTrue(h.openAdvanced)
    }

    @Test
    fun withoutAHotspotScreenAPlainLineReplacesTheButton() {
        for (reason in listOf(Reason.NOTHING_FOUND, Reason.NO_LOCAL_NETWORK)) {
            val h = requireNotNull(DevicesView.help(ConnectHelp.NotDetecting(reason), hotspotOpens = false))
            assertEquals(HelpAction.NONE, h.action)
            assertNull(h.actionLabel)
            assertEquals("Turn on the hotspot in your phone's settings, then join it from the PC.", h.note)
        }
    }

    @Test
    fun noLocalNetworkSaysSoAndOffersTheSameHotspot() {
        val h = requireNotNull(DevicesView.help(ConnectHelp.NotDetecting(Reason.NO_LOCAL_NETWORK), hotspotOpens = true))
        assertEquals(HelpIcon.NO_NETWORK, h.icon)
        assertEquals("This phone isn't on a local network", h.title)
        assertEquals("Join the same Wi-Fi as your PC, or share this phone's hotspot with it.", h.detail)
        assertEquals(HelpAction.OPEN_HOTSPOT, h.action)
        assertEquals("Use your phone's hotspot", h.actionLabel)
        assertTrue(h.openAdvanced)
    }

    @Test
    fun aDeniedPermissionAsksForItWithoutBlamingTheNetwork() {
        val h = requireNotNull(DevicesView.help(ConnectHelp.NotDetecting(Reason.PERMISSION_DENIED), hotspotOpens = true))
        assertEquals(HelpIcon.SHIELD, h.icon)
        assertEquals("Synk can't look for your PC", h.title)
        assertEquals(HelpAction.ALLOW_LOCAL_NETWORK, h.action)
        assertEquals("Allow local network access", h.actionLabel)
        assertNull(h.note)
        assertNoNetworkBlame(h)
        assertTrue(h.openAdvanced)
    }

    @Test
    fun aVpnGetsAdviceOnly() {
        val h = requireNotNull(DevicesView.help(ConnectHelp.NotDetecting(Reason.VPN), hotspotOpens = true))
        assertEquals(HelpIcon.SHIELD, h.icon)
        assertEquals("A VPN may be hiding your PC", h.title)
        assertEquals("Turn off the VPN on this phone, or allow local network access in the VPN app.", h.detail)
        assertEquals(HelpAction.NONE, h.action)
        assertNull(h.actionLabel)
        assertNull(h.note)
        assertTrue(h.openAdvanced)
    }

    @Test
    fun everyStateHasOneMessageAndAtMostOneAction() {
        val states = listOf(ConnectHelp.PairingClosed("PC")) + Reason.entries.map { ConnectHelp.NotDetecting(it) }
        for (state in states) {
            for (opens in listOf(true, false)) {
                val h = requireNotNull(DevicesView.help(state, opens))
                assertEquals(h.action == HelpAction.NONE, h.actionLabel == null)
                val texts = listOfNotNull(h.detail, h.message, h.note)
                assertEquals("$state repeats itself", texts.size, texts.toSet().size)
            }
        }
    }

    private fun assertNoNetworkBlame(h: DevicesView.Help) {
        listOfNotNull(h.title, h.detail, h.message, h.note).forEach {
            assertFalse(it, it.contains("network", ignoreCase = true) && !it.contains("local network access"))
            assertFalse(it, it.contains("Wi-Fi"))
        }
    }
}
