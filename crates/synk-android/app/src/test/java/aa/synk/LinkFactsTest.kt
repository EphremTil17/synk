package aa.synk

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test

// The service reads `{"type":"HostNotice","input_block":N,"helper_on":B}` with optInt/optBoolean and
// passes the values here (org.json is a stub in JVM tests).
class LinkFactsTest {

    @Test
    fun anEngineThatNeverSendsAHostNoticeLeavesItNull() {
        val link = LinkFacts("0.5.0")
        assertNull(link.hostNotice)
        assertFalse(link.onDisconnected())
        assertNull(link.hostNotice)
    }

    @Test
    fun aHostNoticeIsKeptAndOnlyAChangeIsAnnounced() {
        val link = LinkFacts("0.5.0")
        assertTrue(link.onHostNotice(1, helperOn = false))
        assertEquals(HostNotice(1, false), link.hostNotice)
        assertFalse(link.onHostNotice(1, helperOn = false))
        assertTrue(link.onHostNotice(3, helperOn = true))
        assertEquals(HostNotice(3, true), link.hostNotice)
        assertTrue(link.onHostNotice(0, helperOn = true))
        assertEquals(HostNotice(0, true), link.hostNotice)
    }

    @Test
    fun anUnknownBlockValueIsAUacPrompt() {
        val link = LinkFacts("0.5.0")
        link.onHostNotice(7, helperOn = false)
        assertEquals(HostNotice(2, false), link.hostNotice)
        link.onHostNotice(-1, helperOn = false)
        assertEquals(HostNotice(2, false), link.hostNotice)
    }

    @Test
    fun aDisconnectClearsIt() {
        val link = LinkFacts("0.5.0")
        link.onHostNotice(2, helperOn = true)
        assertTrue(link.onDisconnected())
        assertNull(link.hostNotice)
    }

    @Test
    fun versionsCompareNumberByNumber() {
        assertTrue(AppVersion.isNewer("0.5.1", "0.5.0"))
        assertFalse(AppVersion.isNewer("0.5.0", "0.5.1"))
        assertTrue(AppVersion.isNewer("0.10.0", "0.9.9"))
        assertFalse(AppVersion.isNewer("0.9.9", "0.10.0"))
        assertFalse(AppVersion.isNewer("0.5.0", "0.5.0"))
        assertFalse(AppVersion.isNewer("0.5", "0.5.0"))
        assertTrue(AppVersion.isNewer("0.5.0.1", "0.5.0"))
    }

    @Test
    fun garbageOrAnAbsentVersionIsNeverNewer() {
        for (garbage in listOf("", " ", "abc", "0.6.0-beta", "1..0", "-1.0.0", "v0.6.0")) {
            assertFalse(garbage, AppVersion.isNewer(garbage, "0.5.0"))
        }
        assertFalse(AppVersion.isNewer(null, "0.5.0"))
        assertFalse(AppVersion.isNewer("0.6.0", "garbage"))
    }

    @Test
    fun thePcsVersionComesWithConnectedAndClearsOnDisconnect() {
        val link = LinkFacts("0.5.0")
        // Today's engine sends no host_app_version: optString gives "".
        link.onConnected("")
        assertNull(link.hostAppVersion)
        assertFalse(link.pcIsNewer)

        link.onConnected("0.5.1")
        assertEquals("0.5.1", link.hostAppVersion)
        assertTrue(link.pcIsNewer)
        link.onDisconnected()
        assertNull(link.hostAppVersion)
        assertFalse(link.pcIsNewer)
    }
}
