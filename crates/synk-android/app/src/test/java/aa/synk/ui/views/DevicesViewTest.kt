package aa.synk.ui.views

import org.junit.Assert.assertEquals
import org.junit.Assert.assertNull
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
}
