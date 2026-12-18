package aa.synk.ui

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test

class TabTest {

    @Test
    fun theNavigationOrderIsTrackpadFilesDevicesSettings() {
        assertEquals(listOf(Tab.TRACKPAD, Tab.FILES, Tab.DEVICES, Tab.SETTINGS), Tab.entries)
    }

    @Test
    fun aSavedTabWinsOverEverythingElse() {
        assertEquals(Tab.SETTINGS, Tab.start(connected = true, pairedCount = 2, saved = Tab.SETTINGS))
        assertEquals(Tab.DEVICES, Tab.start(connected = false, pairedCount = 0, saved = Tab.DEVICES))
    }

    @Test
    fun aConnectedPhoneOpensTheTrackpad() {
        assertEquals(Tab.TRACKPAD, Tab.start(connected = true, pairedCount = 0, saved = null))
    }

    @Test
    fun aPairedPhoneOpensTheTrackpadEvenWhileDisconnected() {
        assertEquals(Tab.TRACKPAD, Tab.start(connected = false, pairedCount = 1, saved = null))
    }

    @Test
    fun aPhoneWithNoPcOpensDevices() {
        assertEquals(Tab.DEVICES, Tab.start(connected = false, pairedCount = 0, saved = null))
    }

    @Test
    fun staleUiRebuildsDevicesAndSettingsOnlyOnceAlreadyBuilt() {
        for (tab in Tab.entries) {
            assertTrue(Tab.shouldRebuild(tabBuilt = false, uiStale = false, tab = tab))
            assertFalse(Tab.shouldRebuild(tabBuilt = true, uiStale = false, tab = tab))
        }
        assertTrue(Tab.shouldRebuild(tabBuilt = true, uiStale = true, tab = Tab.DEVICES))
        assertTrue(Tab.shouldRebuild(tabBuilt = true, uiStale = true, tab = Tab.SETTINGS))
        assertFalse(Tab.shouldRebuild(tabBuilt = true, uiStale = true, tab = Tab.TRACKPAD))
        assertFalse(Tab.shouldRebuild(tabBuilt = true, uiStale = true, tab = Tab.FILES))
    }
}
