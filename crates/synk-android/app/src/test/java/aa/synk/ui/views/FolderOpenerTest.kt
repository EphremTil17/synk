package aa.synk.ui.views

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test

class FolderOpenerTest {

    private val launched = ArrayList<String>()
    private val told = ArrayList<String>()

    private fun opener(handled: Boolean) = FolderOpener({
        launched += it
        handled
    }, { told += it })

    @Test
    fun aFolderOpensInTheFilesAppWhenAnAppTakesIt() {
        // P7: the folder's own document for a folder row, the containing one for Show in folder.
        val folder = "content://com.android.externalstorage.documents/document/primary%3ADownload%2FSynk%2FFolders%2FTrip"
        opener(handled = true).open(folder, "Download/Synk/Folders/Trip")
        assertEquals(listOf(folder), launched)
        assertTrue(told.isEmpty())
    }

    @Test
    fun withNoAppForItTheNoticeSaysWhereItWasSaved() {
        opener(handled = false).open("content://x/document/y", "Download/Synk/Folders/Trip")
        assertEquals(listOf("Saved in Download/Synk/Folders/Trip"), told)
    }

    @Test
    fun onlyAPickedFoldersDirectoryPassesOnSynksReadAccess() {
        assertTrue(FolderOpener.grants("content://com.android.externalstorage.documents/tree/primary%3ADocs/document/primary%3ADocs%2FFolders%2FTrip"))
        // Download/Synk's directories are not Synk's to grant; asking would fail the intent.
        assertFalse(FolderOpener.grants("content://com.android.externalstorage.documents/document/primary%3ADownload%2FSynk%2FFolders%2FTrip"))
    }

    @Test
    fun withNoFolderKnownTheNoticeSaysWhereItWasSavedWithoutTryingAnApp() {
        opener(handled = true).open(null, "Documents/Phone")
        assertTrue(launched.isEmpty())
        assertEquals(listOf("Saved in Documents/Phone"), told)
    }
}
