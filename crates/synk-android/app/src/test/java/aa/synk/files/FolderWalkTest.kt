package aa.synk.files

import org.junit.Assert.assertEquals
import org.junit.Test

class FolderWalkTest {

    @Test
    fun filesGoFirstThenEachDirectoryAfterItsContentsAndTheFolderLast() {
        val walked = listOf(
            FolderWalk.Item("", "root", 0, 1, directory = true),
            FolderWalk.Item("a", "a", 0, 1, directory = true),
            FolderWalk.Item("x.txt", "x", 3, 1, directory = false),
            FolderWalk.Item("a/b", "b", 0, 1, directory = true),
            FolderWalk.Item("a/y.txt", "y", 3, 1, directory = false),
            FolderWalk.Item("a/b/z.txt", "z", 3, 1, directory = false),
        )
        assertEquals(
            listOf("x.txt", "a/y.txt", "a/b/z.txt", "a/b", "a", ""),
            FolderWalk.sendOrder(walked).map { it.relPath },
        )
    }
}
