package aa.synk.service

import aa.synk.files.Category
import aa.synk.files.RowView
import aa.synk.files.TransferState
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test

class TransferNotifierTest {

    private fun row(
        outgoing: Boolean,
        state: TransferState,
        name: String = "Payslip-March.pdf",
        reason: String? = null,
        uri: String? = "content://downloads/42",
        category: Category = Category.OTHER,
        files: Int = 1,
    ) = RowView(
        id = "t-1",
        outgoing = outgoing,
        name = name,
        category = category,
        files = files,
        totalBytes = 1024L,
        doneBytes = 512L,
        bytesPerSec = 0L,
        etaSecs = null,
        state = state,
        reason = reason,
        uri = uri,
        location = null,
        peer = "Studio PC",
        startedAt = 1L,
        finishedAt = if (state == TransferState.ACTIVE) null else 2L,
    )

    @Test
    fun onlyTransferProgressIsClearedAtStartNotResultsNorTheServiceNotification() {
        assertTrue(TransferNotifier.isProgress(2000))
        assertTrue(TransferNotifier.isProgress(2999))
        assertFalse("a result stays", TransferNotifier.isProgress(3000))
        assertFalse("the service's own", TransferNotifier.isProgress(SynkForegroundService.NOTIF_ID))
    }

    @Test
    fun onlyResultsAreClearedOnceTheUserLooks() {
        assertTrue(TransferNotifier.isResult(3000))
        assertTrue(TransferNotifier.isResult(3999))
        assertFalse("progress stays", TransferNotifier.isResult(2999))
        assertFalse("the service's own", TransferNotifier.isResult(SynkForegroundService.NOTIF_ID))
    }

    @Test
    fun onlyAReceivedFileThatWasSavedHasTheOpenButton() {
        fun button(row: RowView, appLock: Boolean = false) = TransferNotifier.resultContent(row, appLock).openButton
        val received = row(outgoing = false, state = TransferState.DONE)
        assertTrue(button(received))
        assertFalse("app lock", button(received, appLock = true))
        assertFalse("nowhere to open", button(received.copy(uri = null)))
        assertFalse("a folder", button(received.copy(category = Category.FOLDERS)))
        assertFalse("sent", button(received.copy(outgoing = true)))
        assertFalse("failed", button(received.copy(state = TransferState.FAILED)))
        assertFalse("in progress", TransferNotifier.progressContent(received.copy(state = TransferState.ACTIVE), 42, appLock = false).openButton)
    }

    @Test
    fun ac13AppLockOnNamesNoFileInAnyNotificationAndAppLockOffDoes() {
        val secret = "secret-plan"
        fun all(appLock: Boolean, category: Category, files: Int): List<TransferNotifier.Companion.Content> {
            val name = if (category == Category.FOLDERS) secret else "$secret.pdf"
            return listOf(false, true).map {
                TransferNotifier.progressContent(row(it, TransferState.ACTIVE, name, category = category, files = files), 42, appLock)
            } + listOf(
                row(outgoing = false, state = TransferState.DONE, name = name, reason = "Saved as $name", category = category, files = files),
                row(outgoing = true, state = TransferState.DONE, name = name, category = category, files = files),
                row(outgoing = false, state = TransferState.FAILED, name = name, reason = "disk full for $name", category = category, files = files),
                row(outgoing = true, state = TransferState.FAILED, name = name, category = category, files = files),
            ).map { TransferNotifier.resultContent(it, appLock) }
        }
        for ((category, files) in listOf(Category.DOCUMENTS to 1, Category.FOLDERS to 3)) {
            val locked = all(appLock = true, category, files)
            for (content in locked) {
                assertFalse("title names the file: ${content.title}", content.title.contains(secret))
                assertFalse("text names the file: ${content.text}", content.text.orEmpty().contains(secret))
                assertFalse("a received file opens without Synk's lock", content.openButton)
            }
            assertTrue(all(appLock = false, category, files).all { it.title.contains(secret) || it.text.orEmpty().contains(secret) })
        }
        val label = { appLock: Boolean, outgoing: Boolean, state: TransferState, category: Category, files: Int ->
            val r = row(outgoing, state, "$secret.pdf", category = category, files = files)
            if (state == TransferState.ACTIVE) TransferNotifier.progressContent(r, 42, appLock) else TransferNotifier.resultContent(r, appLock)
        }
        assertEquals("Receiving 3 files", label(true, false, TransferState.ACTIVE, Category.DOCUMENTS, 3).title)
        assertEquals("Sent 1 folder", label(true, true, TransferState.DONE, Category.FOLDERS, 3).title)
        assertEquals("Received 1 file", label(true, false, TransferState.DONE, Category.DOCUMENTS, 1).title)
    }
}
