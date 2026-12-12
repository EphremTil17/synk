package aa.synk.files

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test

class SaveStoreTest {

    @Test
    fun aPartialIsFoundInThePickedFolderItWasCreatedThroughAndNoOther() {
        val tree = "content://com.android.externalstorage.documents/tree/primary%3ASynk"
        assertTrue(SaveStore.inTree("$tree/document/primary%3ASynk%2F.synk-1.part", tree))
        assertFalse(SaveStore.inTree("${tree}2/document/primary%3ASynk2%2F.synk-1.part", tree))
        assertFalse(SaveStore.inTree("content://media/external_primary/downloads/12", tree))
    }

    @Test
    fun anItemIsInDownloadsWhenMediaStoreHasItOrItIsAFoldersDirectoryThere() {
        assertTrue(SaveStore.inDownloads("content://media/external_primary/downloads/12"))
        assertTrue(SaveStore.inDownloads("content://com.android.externalstorage.documents/document/primary%3ADownload%2FSynk%2FFolders%2FTrip"))
        // A picked folder's documents are reached through its tree, even one on the same storage.
        assertFalse(SaveStore.inDownloads("content://com.android.externalstorage.documents/tree/primary%3ASynk/document/primary%3ASynk%2Fa.jpg"))
        assertFalse(SaveStore.inDownloads("content://com.other.provider/document/1"))
    }

    @Test
    fun downloadsDirectoriesAreExternalStorageDocuments() {
        assertEquals("primary:Download/Synk", SaveStore.downloadsDocId(""))
        assertEquals("primary:Download/Synk/Folders/Trip (2)", SaveStore.downloadsDocId("Folders/Trip (2)"))
    }

    @Test
    fun aSecondCopyOfAFileIsNumberedTwoLikeAFolder() {
        assertEquals("a.jpg", SaveStore.freeName(setOf("b.jpg"), "a.jpg"))
        assertEquals("a (2).jpg", SaveStore.freeName(setOf("a.jpg"), "a.jpg"))
        assertEquals("a (3).jpg", SaveStore.freeName(setOf("a.jpg", "a (2).jpg"), "a.jpg"))
        assertEquals("notes (2)", SaveStore.freeName(setOf("notes"), "notes"))
        assertEquals("a.tar (2).gz", SaveStore.freeName(setOf("a.tar.gz"), "a.tar.gz"))
    }

    @Test
    fun namesDifferingOnlyInCaseAreTheSameName() {
        assertEquals("photo (2).jpg", SaveStore.freeName(setOf("Photo.JPG"), "photo.jpg"))
        assertEquals("a (3).jpg", SaveStore.freeName(setOf("a.jpg", "A (2).JPG"), "a.jpg"))
    }

    @Test
    fun aFolderMemberKeepsItsNameWithoutReadingTheNamesAroundIt() {
        var reads = 0
        val taken = {
            reads++
            setOf("a.jpg")
        }
        assertEquals("a.jpg", SaveStore.saveName("Folders/Trip/a.jpg", taken))
        assertEquals("a.jpg", SaveStore.saveName("Folders/Trip (2)/sub/a.jpg", taken))
        assertEquals(0, reads)
        assertEquals("a (2).jpg", SaveStore.saveName("a.jpg", taken))
        assertEquals(1, reads)
    }
}
