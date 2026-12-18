package aa.synk.ui

import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test

class CrashPromptTest {

    @Test
    fun hiddenWithoutAPendingReportEvenWhenUnlocked() {
        assertFalse(CrashPrompt.shouldShow(hasPendingReport = false, sessionUnlocked = true))
        assertFalse(CrashPrompt.shouldShow(hasPendingReport = false, sessionUnlocked = false))
    }

    @Test
    fun hiddenWhileLockedEvenWithAPendingReport() {
        assertFalse(CrashPrompt.shouldShow(hasPendingReport = true, sessionUnlocked = false))
    }

    @Test
    fun shownWhenUnlockedWithAPendingReport() {
        assertTrue(CrashPrompt.shouldShow(hasPendingReport = true, sessionUnlocked = true))
    }
}
