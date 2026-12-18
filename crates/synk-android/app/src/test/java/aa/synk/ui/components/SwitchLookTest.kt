package aa.synk.ui.components

import org.junit.Assert.assertEquals
import org.junit.Test

class SwitchLookTest {

    @Test
    fun withAPcTheSwitchShowsItsValue() {
        assertEquals(SwitchLook.ON, SwitchLook.of(on = true, connected = true))
        assertEquals(SwitchLook.OFF, SwitchLook.of(on = false, connected = true))
    }

    @Test
    fun withoutAPcBothValuesAreGreyed() {
        assertEquals(SwitchLook.DISABLED, SwitchLook.of(on = true, connected = false))
        assertEquals(SwitchLook.DISABLED, SwitchLook.of(on = false, connected = false))
    }
}
