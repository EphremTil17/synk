package aa.synk.ui

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test

class LinkStatusTest {

    private fun delay(vararg values: Pair<String, Long>) = LinkStatus.delayUs(mapOf(*values)::get)

    @Test
    fun theDelayIsTheMedianTouchToWirePlusHalfTheSmallestRoundTrip() {
        assertEquals(4_000L + 1_500L, delay("touch_to_wire_p50_us" to 4_000L, "rtt_min_us" to 3_000L))
        assertEquals("5.5 ms delay", Readout.plain(LinkStatus.of(true, 5_500L).detail))
    }

    @Test
    fun anAbsentRoundTripGivesNoReadingEvenWithAMedian() {
        assertEquals(0L, delay("touch_to_wire_p50_us" to 4_000L))
        assertEquals("No reading yet", Readout.plain(LinkStatus.of(true, delay("touch_to_wire_p50_us" to 4_000L)).detail))
    }

    @Test
    fun aZeroPartGivesNoReading() {
        assertEquals(0L, delay("touch_to_wire_p50_us" to 0L, "rtt_min_us" to 3_000L))
        assertEquals(0L, delay("touch_to_wire_p50_us" to 4_000L, "rtt_min_us" to 0L))
    }

    @Test
    fun anAbsentMedianOrNoTelemetryGivesNoReading() {
        assertEquals(0L, delay("rtt_min_us" to 3_000L))
        assertEquals(0L, delay())
    }

    @Test
    fun connectedWithASampleShowsTheMedianDelay() {
        val s = LinkStatus.of(connected = true, delayUs = 4_820)
        assertTrue(s.connected)
        assertEquals("Connected", s.title)
        assertEquals("4.8 ms delay", Readout.plain(s.detail))
        assertEquals(listOf("4.8 ms"), s.detail.filter { it.mono }.map { it.text })
        assertEquals("Connected, 4.8 millisecond delay", s.description)
    }

    @Test
    fun connectedBeforeAnySampleSaysSo() {
        val s = LinkStatus.of(connected = true, delayUs = 0)
        assertEquals("Connected", s.title)
        assertEquals("No reading yet", Readout.plain(s.detail))
        assertEquals("Connected, no reading yet", s.description)
    }

    @Test
    fun notConnectedPointsToDevicesWhateverTheLastDelay() {
        val s = LinkStatus.of(connected = false, delayUs = 9_000)
        assertFalse(s.connected)
        assertEquals("Not connected", s.title)
        assertEquals("Open Devices", Readout.plain(s.detail))
        assertEquals("Not connected. Open Devices", s.description)
    }
}
