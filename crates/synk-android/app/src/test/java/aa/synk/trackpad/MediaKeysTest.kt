package aa.synk.trackpad

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test

class MediaKeysTest {

    @Test
    fun eachKeyCarriesTheContractVirtualKeyCode() {
        val codes = MediaKey.entries.associateWith { it.vk }
        assertEquals(
            mapOf(
                MediaKey.PREVIOUS to 0xB1,
                MediaKey.PLAY_PAUSE to 0xB3,
                MediaKey.NEXT to 0xB0,
                MediaKey.VOLUME_DOWN to 0xAE,
                MediaKey.MUTE to 0xAD,
                MediaKey.VOLUME_UP to 0xAF,
            ),
            codes,
        )
    }

    @Test
    fun aPressSendsTheKeyDownThenUp() {
        val sent = mutableListOf<Pair<Int, Boolean>>()
        val tap = MediaKeys.send(MediaKey.MUTE) { vk, down ->
            sent += vk to down
            true
        }
        assertEquals(listOf(0xAD to true, 0xAD to false), sent)
        assertTrue(tap.complete)
    }

    @Test
    fun theUpHalfIsSentEvenWhenTheDownHalfFails() {
        val sent = mutableListOf<Boolean>()
        val tap = MediaKeys.send(MediaKey.NEXT) { _, down ->
            sent += down
            false
        }
        assertEquals(listOf(true, false), sent)
        assertFalse(tap.performed)
        assertFalse(tap.complete)
    }
}
