package aa.synk.service

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test

class HotspotSettingsTest {

    @Test
    fun theTetheringScreenIsTriedFirst() {
        val tried = mutableListOf<HotspotSettings.Screen>()
        assertTrue(
            HotspotSettings.open {
                tried += it
                true
            },
        )
        assertEquals(listOf(HotspotSettings.Screen("android.settings.TETHER_SETTINGS")), tried)
    }

    @Test
    fun aMissingScreenFallsBackToTheNext() {
        val tried = mutableListOf<HotspotSettings.Screen>()
        assertTrue(
            HotspotSettings.open {
                tried += it
                it.action == "android.settings.WIRELESS_SETTINGS"
            },
        )
        assertEquals(HotspotSettings.SCREENS.indexOfFirst { it.action == "android.settings.WIRELESS_SETTINGS" } + 1, tried.size)
    }

    @Test
    fun whenNothingOpensItSaysSo() {
        var tries = 0
        assertFalse(
            HotspotSettings.open {
                tries++
                false
            },
        )
        assertEquals(HotspotSettings.SCREENS.size, tries)
    }
}
