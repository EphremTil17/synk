package aa.synk.clipboard

import aa.synk.service.Outbound
import aa.synk.service.Outbound.Outcome
import org.junit.Assert.assertEquals
import org.junit.Test

class ShareSummaryTest {

    @Test
    fun filesThatCouldNotBeReadAreCountedInOneSummary() {
        assertEquals("Couldn't read 3 of 30 files", ShareSummary.files(30, 27, "a.txt", connected = true))
        assertEquals("Could not read the shared item", ShareSummary.files(1, 0, "", connected = true))
    }

    @Test
    fun filesWaitingForThePcAreNotFailures() {
        assertEquals("Sending 12 files to PC", ShareSummary.files(12, 12, "a", connected = true))
        assertEquals("3 files will be sent when your PC connects", ShareSummary.files(3, 3, "a", connected = false))
        assertEquals("Sending photo.jpg to PC", ShareSummary.files(1, 1, "photo.jpg", connected = true))
        assertEquals("photo.jpg will be sent when your PC connects", ShareSummary.files(1, 1, "photo.jpg", connected = false))
    }

    @Test
    fun textMessagesCoverEveryOutcome() {
        assertEquals("Text sent to PC", ShareSummary.text(Outcome.SENT, "Text sent to PC"))
        assertEquals("Connecting to the PC to send it", ShareSummary.text(Outcome.PENDING, "x"))
        assertEquals("Not connected to your PC", ShareSummary.text(Outcome.NO_PC, "x"))
        assertEquals("Couldn't send to PC", ShareSummary.text(Outcome.REJECTED, "x"))
        assertEquals("Couldn't send to PC", ShareSummary.text(Outcome.TOO_LARGE, "x"))
    }

    @Test
    fun ac10Truth13ClipboardToastSaysSentWithoutClaimingPcKeptIt() {
        assertEquals("Sent", ShareSummary.SENT_TEXT)
        assertEquals("Sent", ShareSummary.text(Outcome.SENT))
        assertEquals("Sent", Outbound.queuedSummary(total = 1, failed = 0))
        assertEquals("Couldn't send 1 of 2 to the PC", Outbound.queuedSummary(total = 2, failed = 1))
    }
}
