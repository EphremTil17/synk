package aa.synk.ui.views

import aa.synk.HostNotice
import aa.synk.trackpad.TrackpadView
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Test

class TrackpadScreenTest {

    @Test
    fun nullOrZeroInputBlockClearsTheNotice() {
        assertNull(TrackpadScreen.blockedNotice(null))
        assertNull(TrackpadScreen.blockedNotice(HostNotice(0, helperOn = false)))
        assertNull(TrackpadScreen.blockedNotice(HostNotice(0, helperOn = true)))
    }

    @Test
    fun adminWindowWithoutHelperShowsOneLine() {
        val notice = requireNotNull(TrackpadScreen.blockedNotice(HostNotice(1, helperOn = false)))
        assertEquals("Windows is blocking Synk: an administrator window is in front.", notice.primary)
    }

    @Test
    fun adminWindowWithHelperShowsTheSameLine() {
        val notice = requireNotNull(TrackpadScreen.blockedNotice(HostNotice(1, helperOn = true)))
        assertEquals("Windows is blocking Synk: an administrator window is in front.", notice.primary)
    }

    @Test
    fun uacPromptWithoutHelperShowsOneLine() {
        val notice = requireNotNull(TrackpadScreen.blockedNotice(HostNotice(2, helperOn = false)))
        assertEquals("Windows is blocking Synk: a UAC prompt is up.", notice.primary)
    }

    @Test
    fun uacPromptWithHelperShowsTheSameLine() {
        val notice = requireNotNull(TrackpadScreen.blockedNotice(HostNotice(2, helperOn = true)))
        assertEquals("Windows is blocking Synk: a UAC prompt is up.", notice.primary)
    }

    @Test
    fun lockedPcShowsSingleLineRegardlessOfHelper() {
        for (helper in listOf(false, true)) {
            val notice = requireNotNull(TrackpadScreen.blockedNotice(HostNotice(3, helperOn = helper)))
            assertEquals("Windows is blocking Synk: the PC is locked.", notice.primary)
        }
    }

    @Test
    fun unknownInputBlockIsTreatedAsUacPrompt() {
        val off = requireNotNull(TrackpadScreen.blockedNotice(HostNotice(99, helperOn = false)))
        assertEquals("Windows is blocking Synk: a UAC prompt is up.", off.primary)

        val on = requireNotNull(TrackpadScreen.blockedNotice(HostNotice(-1, helperOn = true)))
        assertEquals("Windows is blocking Synk: a UAC prompt is up.", on.primary)
    }

    @Test
    fun ac7BlockedNoticesCoverValuesOneThroughFourAndUnknownNineWithoutMissingSettingTip() {
        val expected = mapOf(
            1 to "Windows is blocking Synk: an administrator window is in front.",
            2 to "Windows is blocking Synk: a UAC prompt is up.",
            3 to "Windows is blocking Synk: the PC is locked.",
            4 to "Remote input is turned off in Synk on the PC.",
            9 to "Windows is blocking Synk: a UAC prompt is up.",
        )
        for ((block, text) in expected) {
            val notice = requireNotNull(TrackpadScreen.blockedNotice(HostNotice.of(block, helperOn = false)))
            assertEquals("input_block=$block", text, notice.primary)
            assertFalse(notice.primary.contains("Control administrator windows"))
        }
    }

    @Test
    fun theNotepadTipShowsWhenNothingBlocksInput() {
        val tip = "Text garbled in Notepad? Open Synk on the PC to fix it."
        val blocked = HostNotice(2, helperOn = false)
        assertEquals(tip, TrackpadScreen.headerNotice(null, notepadTip = true)?.primary)
        assertEquals(TrackpadScreen.blockedNotice(blocked), TrackpadScreen.headerNotice(blocked, notepadTip = true))
        assertEquals(tip, TrackpadScreen.headerNotice(HostNotice(0, helperOn = true), notepadTip = true)?.primary)
        assertNull(TrackpadScreen.headerNotice(null, notepadTip = false))
    }

    @Test
    fun hintReserveShiftsBelowBlockedNoticeWhenShownAndRestoresWhenHidden() {
        assertEquals(TrackpadView.HINT_TOP_RESERVE_DP, TrackpadScreen.hintTopReserveDp(blockedVisible = false))
        assertEquals(156f, TrackpadScreen.hintTopReserveDp(blockedVisible = true))
    }
}
