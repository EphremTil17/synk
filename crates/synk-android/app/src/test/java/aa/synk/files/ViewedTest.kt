package aa.synk.files

import aa.synk.ChoicesTest
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test

class ViewedTest {

    private val prefs = ChoicesTest.MemoryPrefs()
    private var now = 1_000L

    private fun viewed() = Viewed(prefs) { now }

    private fun row(finishedAt: Long?, outgoing: Boolean = false, state: TransferState = TransferState.DONE) = TransferRow(
        id = "t-1",
        outgoing = outgoing,
        name = "photo.jpg",
        category = Category.PICTURES,
        files = 1,
        totalBytes = 1L,
        doneBytes = 1L,
        bytesPerSec = 0L,
        etaSecs = null,
        state = state,
        reason = null,
        uri = null,
        location = null,
        peer = "Studio PC",
        startedAt = 1L,
        finishedAt = finishedAt,
    )

    @Test
    fun theFilterListsBothDirectionsOrOne() {
        val sent = row(finishedAt = 1L, outgoing = true)
        val received = row(finishedAt = null, state = TransferState.ACTIVE)
        fun listed(filter: TransferFilter) = listOf(sent, received).filter(filter::lists)
        assertEquals(listOf(sent, received), listed(TransferFilter.ALL))
        assertEquals(listOf(sent), listed(TransferFilter.SENT))
        assertEquals(listOf(received), listed(TransferFilter.RECEIVED))
    }

    @Test
    fun anExistingListCountsAsViewedAndWhatComesAfterIsNew() {
        val viewed = viewed()
        assertFalse(row(finishedAt = 999L).isNew(viewed.at))
        assertFalse(row(finishedAt = 1_000L).isNew(viewed.at))
        assertTrue(row(finishedAt = 1_001L).isNew(viewed.at))
    }

    @Test
    fun aRestartKeepsWhatWasNotViewed() {
        viewed()
        now = 5_000L
        assertTrue(row(finishedAt = 2_000L).isNew(viewed().at))
    }

    @Test
    fun lookingClearsWhatWasNewAlsoAfterARestart() {
        viewed().run {
            now = 3_000L
            mark()
        }
        assertEquals(3_000L, viewed().at)
        assertFalse(row(finishedAt = 2_000L).isNew(viewed().at))
    }

    // The hub as FilesVisit sees it: the stored time.
    private inner class Hub(private val viewed: Viewed) : TransferHub by NoTransfers {
        var rows = emptyList<TransferRow>()

        override fun rows() = rows

        override val viewedAt get() = viewed.at

        override fun markViewed() = viewed.mark()
    }

    @Test
    fun dotsStayWhileFilesStaysSelectedAndGoWhenItIsOpenedAgain() {
        val hub = Hub(viewed())
        val old = row(finishedAt = 1_500L)
        now = 2_000L
        val visit = FilesVisit(hub, TransferFilter.ALL)
        visit.onScreen = true
        assertTrue(visit.isNew(old))
        assertFalse("viewed for the tab bar", old.isNew(hub.viewedAt))

        visit.onScreen = false
        now = 2_100L
        visit.onScreen = true
        assertTrue("back from opening another file", visit.isNew(old))
        assertEquals("each look moves the stored time", 2_100L, hub.viewedAt)
        assertFalse("opened again", FilesVisit(hub, TransferFilter.ALL).isNew(old))
    }

    @Test
    fun aFileThatFinishesWhileFilesShowsIsNewForThisVisitOnly() {
        val hub = Hub(viewed())
        val visit = FilesVisit(hub, TransferFilter.ALL)
        visit.onScreen = true
        now = 2_000L
        val arrived = row(finishedAt = now)
        visit.rowFinished()
        assertTrue(visit.isNew(arrived))
        assertFalse(FilesVisit(hub, TransferFilter.ALL).isNew(arrived))
    }

    @Test
    fun aFileThatFinishesWhileFilesIsSelectedButHiddenIsNotViewed() {
        val hub = Hub(viewed())
        val visit = FilesVisit(hub, TransferFilter.ALL)
        visit.onScreen = true
        visit.onScreen = false
        now = 2_000L
        visit.rowFinished()
        assertTrue(row(finishedAt = now).isNew(hub.viewedAt))
    }

    @Test
    fun aReceivedFileIsNotViewedWhileOnlySentRowsAreListed() {
        val hub = Hub(viewed())
        val arrived = row(finishedAt = 1_500L)
        now = 2_000L
        val visit = FilesVisit(hub, TransferFilter.SENT)
        visit.onScreen = true
        visit.rowFinished()
        assertTrue("opened on Sent", arrived.isNew(hub.viewedAt))

        visit.filter = TransferFilter.ALL
        assertFalse("listed now", arrived.isNew(hub.viewedAt))
        assertTrue("with its dot", visit.isNew(arrived))
    }

    @Test
    fun aNotificationTappedWithFilesSelectedStartsANewVisit() {
        val hub = Hub(viewed())
        val visit = FilesVisit(hub, TransferFilter.ALL)
        val old = row(finishedAt = 1_500L)
        now = 1_600L
        visit.onScreen = true
        visit.onScreen = false
        val arrived = row(finishedAt = 2_000L)
        hub.rows = listOf(arrived, old)
        now = 2_100L
        visit.restart()
        visit.onScreen = true
        assertFalse(visit.isNew(old))
        assertTrue(visit.isNew(arrived))

        visit.onScreen = false
        visit.restart()
        visit.onScreen = true
        assertTrue("a second tap, or one on a running transfer, brings nothing newer", visit.isNew(arrived))
    }

    @Test
    fun aRowFromBeforeTheClockWasSetBackDoesNotStayNew() {
        now = System.currentTimeMillis() / 1000
        val viewed = viewed()
        assertFalse(row(finishedAt = now + 3_600L).isNew(viewed.at))
    }

    @Test
    fun onlyReceivedAndDoneRowsAreNew() {
        assertFalse(row(finishedAt = 2_000L, outgoing = true).isNew(1_000L))
        for (state in TransferState.entries - TransferState.DONE) {
            assertFalse("$state", row(finishedAt = 2_000L, state = state).isNew(1_000L))
        }
        assertFalse(row(finishedAt = null).isNew(1_000L))
    }
}
