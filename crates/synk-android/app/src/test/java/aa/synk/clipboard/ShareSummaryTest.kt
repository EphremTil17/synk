package aa.synk.clipboard

import aa.synk.service.Outbound.Outcome
import org.junit.Assert.assertEquals
import org.junit.Test

class ShareSummaryTest {

    @Test
    fun oneRefusalAmongThirtyFilesIsASingleSummary() {
        val outcomes = List(27) { Outcome.SENT } + List(3) { Outcome.REJECTED }
        assertEquals("Couldn't send 3 of 30 files", ShareSummary.message(outcomes, "a.txt", false))
    }

    @Test
    fun tooLargeFilesAreCountedInTheSummary() {
        val outcomes = List(8) { Outcome.SENT } + Outcome.TOO_LARGE + Outcome.REJECTED
        assertEquals("Couldn't send 2 of 10 files (1 too large)", ShareSummary.message(outcomes, "a.txt", false))
    }

    @Test
    fun allQueuedFilesGiveOneConfirmation() {
        assertEquals("Sending 12 files to PC", ShareSummary.message(List(12) { Outcome.SENT }, "a", false))
    }

    @Test
    fun filesWaitingForTheConnectionAreNotFailures() {
        assertEquals(
            "Connecting to the PC to send 3 files",
            ShareSummary.message(List(3) { Outcome.PENDING }, "a", false),
        )
    }

    @Test
    fun aSingleItemKeepsItsSpecificMessage() {
        assertEquals("Sending photo.jpg to PC", ShareSummary.message(listOf(Outcome.SENT), "photo.jpg", false))
        assertEquals("Sending image to PC clipboard", ShareSummary.message(listOf(Outcome.SENT), "photo.jpg", true))
        assertEquals("photo.jpg is too large to send", ShareSummary.message(listOf(Outcome.TOO_LARGE), "photo.jpg", false))
        assertEquals("Couldn't send photo.jpg", ShareSummary.message(listOf(Outcome.REJECTED), "photo.jpg", false))
        assertEquals("Not connected to your PC", ShareSummary.message(listOf(Outcome.NO_PC), "photo.jpg", false))
    }

    @Test
    fun aShareWithNoConnectionSaysSoInsteadOfCountingFailures() {
        assertEquals("Not connected to your PC", ShareSummary.message(List(5) { Outcome.NO_PC }, "a", false))
    }

    @Test
    fun textMessagesCoverEveryOutcome() {
        assertEquals("Text copied to PC", ShareSummary.text(Outcome.SENT, "Text copied to PC"))
        assertEquals("Connecting to the PC to send it", ShareSummary.text(Outcome.PENDING, "x"))
        assertEquals("Not connected to your PC", ShareSummary.text(Outcome.NO_PC, "x"))
        assertEquals("Couldn't send to PC", ShareSummary.text(Outcome.REJECTED, "x"))
        assertEquals("Couldn't send to PC", ShareSummary.text(Outcome.TOO_LARGE, "x"))
    }
}
