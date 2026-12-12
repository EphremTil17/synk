package aa.synk.ui.views

import aa.synk.files.Category
import aa.synk.files.DeleteOutcome
import aa.synk.files.DeletePlan
import aa.synk.files.TransferAction
import aa.synk.files.TransferRow
import aa.synk.files.TransferState
import aa.synk.ui.Readout
import aa.synk.ui.components.SynkTheme
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test
import java.time.ZoneId
import java.time.ZonedDateTime
import java.util.Locale

class TransferFormatTest {

    private fun row(
        state: TransferState,
        outgoing: Boolean = true,
        total: Long = 3_435_973_836,
        done: Long = 1_288_490_188,
        speed: Long = 43_620_000,
        eta: Long? = 51,
        reason: String? = null,
        category: Category = Category.VIDEOS,
        files: Int = 1,
        location: String? = null,
    ) = TransferRow("t", outgoing, "Holiday 2026", category, files, total, done, speed, eta, state, reason, null, location, "PC", 100, 200)

    private fun text(parts: List<aa.synk.ui.Part>) = Readout.plain(parts)

    @Test
    fun sizesUseOneDecimalBelowTenAndWholeNumbersAbove() {
        assertEquals("0 B", TransferFormat.bytes(0))
        assertEquals("1023 B", TransferFormat.bytes(1023))
        assertEquals("1.0 KB", TransferFormat.bytes(1024))
        assertEquals("9.6 MB", TransferFormat.bytes(10_066_330))
        assertEquals("233 MB", TransferFormat.bytes(233L * 1024 * 1024))
        assertEquals("3.2 GB", TransferFormat.bytes(3_435_973_836))
        assertEquals("2.0 TB", TransferFormat.bytes(2L shl 40))
    }

    @Test
    fun speedIsMegabytesPerSecondWithOneDecimal() {
        assertEquals("41.6 MB/s", TransferFormat.rate(43_620_000))
        assertEquals("2.0 MB/s", TransferFormat.rate(2L * 1024 * 1024))
        assertEquals("0.0 MB/s", TransferFormat.rate(0))
    }

    @Test
    fun timeLeftReadsInSecondsMinutesOrHours() {
        assertNull(TransferFormat.eta(null))
        assertEquals("1 s", TransferFormat.eta(0))
        assertEquals("51 s", TransferFormat.eta(51))
        assertEquals("2 min", TransferFormat.eta(100))
        assertEquals("1 h", TransferFormat.eta(3599))
        assertEquals("1 h 12 min", TransferFormat.eta(4320))
        assertEquals("4 h 43 min", TransferFormat.eta(17_000))
    }

    @Test
    fun aRunningRowShowsProgressInTheTotalsUnitAndSpeedAndTimeLeft() {
        val active = row(TransferState.ACTIVE)
        assertEquals("Sending 1.2 of 3.2 GB", text(TransferFormat.status(active)))
        assertEquals("41.6 MB/s · 51 s left", text(TransferFormat.trailing(active) { "" }))
        assertEquals("Receiving 233 of 812 MB", text(TransferFormat.status(row(TransferState.ACTIVE, false, 812L shl 20, 233L shl 20))))
        assertEquals("41.6 MB/s", text(TransferFormat.trailing(row(TransferState.ACTIVE, eta = null)) { "" }))
    }

    @Test
    fun everyStateHasItsOwnReadout() {
        assertEquals("Waiting for PC", text(TransferFormat.status(row(TransferState.QUEUED, reason = "Waiting for PC"))))
        assertEquals("3.2 GB", text(TransferFormat.trailing(row(TransferState.QUEUED)) { "" }))
        assertEquals("Paused at 1.2 of 3.2 GB", text(TransferFormat.status(row(TransferState.PAUSED))))
        assertEquals("", text(TransferFormat.trailing(row(TransferState.PAUSED)) { "" }))
        assertEquals("Received · 3.2 GB", text(TransferFormat.status(row(TransferState.DONE, outgoing = false))))
        assertEquals("Sent · 3.2 GB", text(TransferFormat.status(row(TransferState.DONE))))
        assertEquals("Phone storage is full", text(TransferFormat.status(row(TransferState.FAILED, reason = "Phone storage is full"))))
        assertEquals("Failed", text(TransferFormat.status(row(TransferState.FAILED))))
        assertEquals("Cancelled", text(TransferFormat.status(row(TransferState.CANCELLED))))
        // Finished rows show when they finished.
        assertEquals("at 200", text(TransferFormat.trailing(row(TransferState.DONE)) { "at $it" }))
    }

    @Test
    fun theDotInAMetadataLineHasTheSameRoomOnBothSides() {
        val lines = listOf(
            TransferFormat.status(row(TransferState.DONE)),
            TransferFormat.status(row(TransferState.DONE, outgoing = false)),
            TransferFormat.trailing(row(TransferState.ACTIVE)) { "" },
        )
        for (parts in lines) {
            val dot = Readout.plain(parts).indexOf('·')
            assertEquals(listOf(dot - 1, dot + 1), Readout.widenedSpaces(parts).filter { it in dot - 1..dot + 1 })
        }
    }

    @Test
    fun numbersAreMonoAndWordsAreNot() {
        val parts = TransferFormat.status(row(TransferState.ACTIVE)) + TransferFormat.trailing(row(TransferState.ACTIVE)) { "" }
        assertEquals(listOf("1.2", "3.2 GB", "41.6 MB/s", "51 s"), parts.filter { it.mono }.map { it.text })
        assertTrue(parts.filterNot { it.mono }.none { part -> part.text.any { it.isDigit() } })
        // An engine reason stays words even when it holds digits.
        assertFalse(TransferFormat.status(row(TransferState.QUEUED, reason = "Waiting for Pixel 10")).single().mono)
    }

    @Test
    fun aFolderShowsItsFileCount() {
        assertEquals("124 files", text(TransferFormat.count(124)))
        assertEquals("12,408 files", text(TransferFormat.count(12_408)))
        assertTrue(TransferFormat.count(1).isEmpty())
    }

    @Test
    fun eachStateOffersTheContractsActions() {
        assertEquals(listOf(TransferAction.CANCEL), TransferFormat.actions(TransferState.QUEUED))
        assertEquals(listOf(TransferAction.PAUSE, TransferAction.CANCEL), TransferFormat.actions(TransferState.ACTIVE))
        assertEquals(listOf(TransferAction.RESUME, TransferAction.CANCEL), TransferFormat.actions(TransferState.PAUSED))
        assertEquals(listOf(TransferAction.RETRY, TransferAction.REMOVE), TransferFormat.actions(TransferState.FAILED))
        assertEquals(listOf(TransferAction.RETRY, TransferAction.REMOVE), TransferFormat.actions(TransferState.CANCELLED))
        // Done rows carry no buttons: a tap opens, a long press selects.
        assertTrue(TransferFormat.actions(TransferState.DONE).isEmpty())
    }

    @Test
    fun onlyAFinishedReceivedRowOpensOnTapAndAFolderOpensInTheFilesApp() {
        assertEquals(TransferFormat.Tap.OPEN, TransferFormat.tap(row(TransferState.DONE, outgoing = false)))
        assertEquals(TransferFormat.Tap.BROWSE, TransferFormat.tap(row(TransferState.DONE, outgoing = false, category = Category.FOLDERS)))
        assertEquals(TransferFormat.Tap.NONE, TransferFormat.tap(row(TransferState.DONE, outgoing = true)))
        assertEquals(TransferFormat.Tap.NONE, TransferFormat.tap(row(TransferState.ACTIVE, outgoing = false)))
        assertEquals(TransferFormat.Tap.NONE, TransferFormat.tap(row(TransferState.FAILED, outgoing = false)))
    }

    @Test
    fun barShowsWhileRunningOrPausedAndStaysInRange() {
        assertTrue(TransferFormat.showsBar(TransferState.ACTIVE))
        assertTrue(TransferFormat.showsBar(TransferState.PAUSED))
        assertFalse(TransferFormat.showsBar(TransferState.QUEUED))
        assertEquals(0.375f, TransferFormat.fraction(row(TransferState.ACTIVE)), 0.001f)
        assertEquals(0f, TransferFormat.fraction(row(TransferState.ACTIVE, total = 0, done = 0)), 0f)
        assertEquals(1f, TransferFormat.fraction(row(TransferState.ACTIVE, total = 10, done = 20)), 0f)
    }

    @Test
    fun inProgressHoldsQueuedActiveAndPaused() {
        assertEquals(
            setOf(TransferState.QUEUED, TransferState.ACTIVE, TransferState.PAUSED),
            TransferState.entries.filter { TransferFormat.inProgress(it) }.toSet(),
        )
    }

    @Test
    fun clockShowsATimeTodayAndADateBefore() {
        val zone = ZoneId.of("Europe/Berlin")
        val now = ZonedDateTime.of(2026, 12, 10, 22, 0, 0, 0, zone).toEpochSecond()
        val evening = ZonedDateTime.of(2026, 12, 10, 21, 25, 0, 0, zone).toEpochSecond()
        assertEquals("9:25 PM", TransferFormat.clock(evening, now, zone, is24h = false, locale = Locale.US))
        assertEquals("21:25", TransferFormat.clock(evening, now, zone, is24h = true, locale = Locale.US))
        assertEquals("Dec 9", TransferFormat.clock(evening - 86_400, now, zone, is24h = false, locale = Locale.US))
        assertEquals("Dec 10, 2025", TransferFormat.clock(evening - 365 * 86_400L, now, zone, is24h = false, locale = Locale.US))
    }

    @Test
    fun aReceivedItemSaysWhereTheEngineSavedIt() {
        val folder = row(TransferState.DONE, outgoing = false, category = Category.FOLDERS, location = "Camera/Folders/Holiday 2026")
        assertEquals("Camera/Folders/Holiday 2026", TransferFormat.savedIn(folder, "Download/Synk"))
        // Without the engine's location, a folder is under the save root's Folders.
        val bare = row(TransferState.DONE, outgoing = false, category = Category.FOLDERS)
        assertEquals("Download/Synk/Folders/Holiday 2026", TransferFormat.savedIn(bare, "Download/Synk"))
    }

    @Test
    fun onlyDoneFailedAndCancelledRowsCanBeSelected() {
        // P6: a paused row counts as in progress; it is cancelled first.
        assertEquals(
            setOf(TransferState.DONE, TransferState.FAILED, TransferState.CANCELLED),
            TransferState.entries.filter { TransferFormat.selectable(it) }.toSet(),
        )
    }

    @Test
    fun showInFolderIsForOneReceivedItemThatWasSaved() {
        assertTrue(TransferFormat.showsFolder(row(TransferState.DONE, outgoing = false)))
        assertTrue(TransferFormat.showsFolder(row(TransferState.DONE, outgoing = false, category = Category.FOLDERS)))
        assertFalse(TransferFormat.showsFolder(row(TransferState.DONE, outgoing = true)))
        assertFalse(TransferFormat.showsFolder(row(TransferState.FAILED, outgoing = false)))
    }

    @Test
    fun theBarNamesTheDeleteByWhereTheItemsAre() {
        assertEquals("Move to Trash", TransferFormat.deleteLabel(DeletePlan(3, 0, 2, 0)))
        assertEquals("Delete permanently", TransferFormat.deleteLabel(DeletePlan(0, 2, 0, 1)))
        assertEquals("Delete", TransferFormat.deleteLabel(DeletePlan(1, 1, 0, 0)))
        // Sent rows only: Remove from list is the only action.
        assertNull(TransferFormat.deleteLabel(DeletePlan(0, 0, 2, 0)))
        // A failed or cancelled received row that saved nothing: Delete discards what it kept.
        assertEquals("Delete", TransferFormat.deleteLabel(DeletePlan(0, 0, 0, 1)))
        assertEquals("Delete", TransferFormat.deleteLabel(DeletePlan(0, 0, 1, 1)))
        assertEquals("Move to Trash", TransferFormat.deleteLabel(DeletePlan(2, 0, 0, 1)))
        // Only items saved by an older Synk: Delete is offered, and says what stays.
        assertEquals("Delete", TransferFormat.deleteLabel(DeletePlan(0, 0, 0, 0, older = 1)))
        assertEquals("1 item saved by an older Synk will stay in place", text(TransferFormat.planLine(DeletePlan(0, 0, 0, 0, older = 1))))
    }

    @Test
    fun aMixedSelectionSaysWhatHappensToEachBeforeAnythingDoes() {
        // P2: 3 received and 2 sent.
        assertEquals("Move 3 items to Trash; 2 sent items will only leave the list", text(TransferFormat.planLine(DeletePlan(3, 0, 2, 0))))
        assertEquals("Move 1 item to Trash", text(TransferFormat.planLine(DeletePlan(1, 0, 0, 0))))
        assertEquals("Delete 2 items for good", text(TransferFormat.planLine(DeletePlan(0, 2, 0, 0))))
        assertEquals("1 sent item will only leave the list", text(TransferFormat.planLine(DeletePlan(0, 0, 1, 0))))
        // Failed or cancelled received rows that saved nothing leave too (Delete drops what they kept).
        assertEquals(
            "Move 1 item to Trash; delete 1 item for good; 1 sent item will only leave the list; 2 items with nothing saved will leave the list",
            text(TransferFormat.planLine(DeletePlan(1, 1, 1, 2))),
        )
        // Counts are numbers, in mono.
        assertTrue(TransferFormat.planLine(DeletePlan(3, 0, 2, 0)).filter { it.mono }.map { it.text } == listOf("3", "2"))
    }

    @Test
    fun deletingForGoodWarnsThatThereIsNoTrash() {
        // P4: a picked folder.
        assertEquals(
            "2 items will be deleted for good: the folder they are in has no Trash, so this cannot be undone.",
            text(TransferFormat.eraseWarning(DeletePlan(0, 2, 0, 0))),
        )
        assertEquals(
            "1 item will be deleted for good: the folder it is in has no Trash, so this cannot be undone. " +
                "2 in Download/Synk will move to the Trash. 1 sent item will only leave the list.",
            text(TransferFormat.eraseWarning(DeletePlan(2, 1, 1, 0))),
        )
    }

    @Test
    fun theNoticeCountsWhatWentAndNamesWhatCouldNot() {
        assertEquals("Moved 3 items to Trash", text(TransferFormat.deletedNotice(DeleteOutcome(3, 0, emptyList()))!!))
        assertEquals("Moved 1 item to Trash", text(TransferFormat.deletedNotice(DeleteOutcome(1, 0, emptyList()))!!))
        assertEquals("Deleted 2 items", text(TransferFormat.deletedNotice(DeleteOutcome(0, 2, emptyList()))!!))
        assertEquals("Moved 2 to Trash, deleted 1", text(TransferFormat.deletedNotice(DeleteOutcome(2, 1, emptyList()))!!))
        assertEquals("Moved 1 item to Trash; could not delete a.jpg", text(TransferFormat.deletedNotice(DeleteOutcome(1, 0, listOf("a.jpg")))!!))
        assertEquals("Could not delete a.jpg", text(TransferFormat.deletedNotice(DeleteOutcome(0, 0, listOf("a.jpg")))!!))
        assertEquals("2 could not be deleted", text(TransferFormat.deletedNotice(DeleteOutcome(0, 0, listOf("a", "b")))!!))
        // P5 and sent rows: rows that only left the list need no notice.
        assertNull(TransferFormat.deletedNotice(DeleteOutcome(0, 0, emptyList())))
        // Storage that does not answer is not "gone": its rows stay, and the notice says why.
        assertEquals("The storage of a.jpg is not available", text(TransferFormat.deletedNotice(DeleteOutcome(0, 0, emptyList(), listOf("a.jpg")))!!))
        assertEquals(
            "Moved 1 item to Trash; the storage of 2 items is not available",
            text(TransferFormat.deletedNotice(DeleteOutcome(1, 0, emptyList(), listOf("a", "b")))!!),
        )
        // R5: Synk gave the folder's access back; Remove from list still works.
        assertEquals(
            "Synk no longer has access to the folder of a.jpg",
            text(TransferFormat.deletedNotice(DeleteOutcome(0, 0, emptyList(), noAccess = listOf("a.jpg")))!!),
        )
        // A picked folder's file saved by 0.3.0: left in place, its row stays.
        assertEquals(
            "An older Synk saved a.pdf, so it was left in place; delete it in Files",
            text(TransferFormat.deletedNotice(DeleteOutcome(0, 0, emptyList(), older = listOf("a.pdf")))!!),
        )
        assertEquals(
            "Moved 1 item to Trash; an older Synk saved 2 items, so they were left in place; delete them in Files",
            text(TransferFormat.deletedNotice(DeleteOutcome(1, 0, emptyList(), older = listOf("a", "b")))!!),
        )
        // R4: a row from before 0.4.0 whose files Synk could not tell were its own.
        assertEquals(
            "Moved 1 item to Trash; the files of Trip were left in place",
            text(TransferFormat.deletedNotice(DeleteOutcome(1, 0, emptyList(), leftBehind = listOf("Trip")))!!),
        )
    }

    @Test
    fun theCountIsANumberThenWords() {
        assertEquals("12 selected", text(TransferFormat.selectedCount(12)))
        assertTrue(TransferFormat.selectedCount(12).first().mono)
    }

    @Test
    fun theRowKeepsTheOwnersSpacingAndType() {
        // Inside a transfer is clearly tighter than between transfers: about 2.5 : 1 or more.
        for (inside in listOf(FilesLayout.NAME_TO_BAR_DP, FilesLayout.BAR_TO_META_DP, FilesLayout.NAME_TO_META_DP)) {
            assertTrue(FilesLayout.ROW_GAP_DP.toFloat() / inside >= 2.5f)
        }
        assertEquals(3, FilesLayout.BAR_DP)
        assertEquals(11f, FilesLayout.META_SP, 0f)
        // Rows carry their own edge gap, the same as the rest of the app's screen padding.
        assertEquals(SynkTheme.SCREEN_PAD_DP, FilesLayout.EDGE_DP)
    }
}
