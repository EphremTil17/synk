package aa.synk.ui.views

import aa.synk.files.Category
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
        // Done rows carry no buttons: a tap opens, a long press removes.
        assertTrue(TransferFormat.actions(TransferState.DONE).isEmpty())
    }

    @Test
    fun onlyAFinishedReceivedRowOpensOnTap() {
        assertEquals(TransferFormat.Tap.OPEN, TransferFormat.tap(row(TransferState.DONE, outgoing = false)))
        assertEquals(TransferFormat.Tap.LOCATE, TransferFormat.tap(row(TransferState.DONE, outgoing = false, category = Category.FOLDERS)))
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
    fun aReceivedFileOffersItsPlaceOnlyOnceTheEngineGivesIt() {
        assertTrue(TransferFormat.locatable(row(TransferState.DONE, outgoing = false, category = Category.FOLDERS)))
        assertTrue(TransferFormat.locatable(row(TransferState.DONE, outgoing = false, location = "Download/Synk/Videos/a.mp4")))
        assertFalse(TransferFormat.locatable(row(TransferState.DONE, outgoing = false)))
        assertFalse(TransferFormat.locatable(row(TransferState.DONE, outgoing = true, location = "x")))
        assertFalse(TransferFormat.locatable(row(TransferState.FAILED, outgoing = false, location = "x")))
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
