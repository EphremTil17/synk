package aa.synk.ui

import org.junit.Assert.assertEquals
import org.junit.Test

class ReadoutTest {

    @Test
    fun spacesBesideANumberAreWidenedAndOthersAreNot() {
        val parts = listOf(word("Sending "), num("1.2"), word(" of "), num("3.2 GB"))
        val text = Readout.plain(parts)
        assertEquals("Sending 1.2 of 3.2 GB", text)
        // The space after "Sending", and both spaces around "of"; not the space inside "3.2 GB".
        assertEquals(listOf(7, 11, 14), Readout.widenedSpaces(parts))
        assertEquals(listOf(' ', ' ', ' '), Readout.widenedSpaces(parts).map { text[it] })
    }

    @Test
    fun aWordAloneOrBetweenWordsKeepsItsSpaces() {
        assertEquals(emptyList<Int>(), Readout.widenedSpaces(listOf(word("Phone storage is full"))))
        assertEquals(emptyList<Int>(), Readout.widenedSpaces(listOf(word("Received "), word("today"))))
    }

    @Test
    fun aSingleSpaceBetweenTwoNumbersIsWidenedOnce() {
        assertEquals(listOf(1), Readout.widenedSpaces(listOf(num("1"), word(" "), num("2"))))
    }

    @Test
    fun bothSpacesOfASeparatorAreWidenedWhateverSitsBesideIt() {
        val sent = listOf(word("Sent"), SEP, num("3.2 GB"))
        assertEquals("Sent · 3.2 GB", Readout.plain(sent))
        // A word and a number, two numbers, two words: the dot gets the same room on each side.
        assertEquals(listOf(4, 6), Readout.widenedSpaces(sent))
        assertEquals(listOf(9, 11, 16), Readout.widenedSpaces(listOf(num("41.6 MB/s"), SEP, num("51 s"), word(" left"))))
        assertEquals(listOf(6, 8), Readout.widenedSpaces(listOf(word("Pinned"), SEP, word("9b41e820f3c7"))))
    }

    @Test
    fun theLatencyPillSetsItsFiguresInMono() {
        val parts = Readout.latency(1_400, 3_210)
        assertEquals("1.4 / 3.2 ms", Readout.plain(parts))
        assertEquals(listOf("1.4", "3.2 ms"), parts.filter { it.mono }.map { it.text })
        assertEquals("-- / -- ms", Readout.plain(Readout.latency(0, 0)))
        assertEquals(listOf(num("12.5 ms")), Readout.rtt(12_480))
    }
}
