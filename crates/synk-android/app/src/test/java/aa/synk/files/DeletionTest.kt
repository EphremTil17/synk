package aa.synk.files

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test

class DeletionTest {

    /**
     * Download/Synk's MediaStore entries and directories, the Trash, and a picked folder's documents
     * (by URI, with their stamp and path in the folder) and directories.
     */
    private class FakeBin : Bin {
        val media = LinkedHashMap<String, Media>()
        val trash = HashSet<String>()
        val dirs = HashSet<String>()
        val documents = LinkedHashMap<String, Pair<String, String>>()
        val documentDirs = HashSet<String>()
        val calls = ArrayList<String>()
        var mounted = true
        var pickedReachable = true
        var pickedGranted = true
        var mediaStoreAnswers = true
        var refuse: (String) -> Boolean = { false }
        var vanishOnTrash: String? = null
        var pruneThrows = false

        fun addMedia(id: Int, path: String, size: Long = 3, added: Long = 1_000) {
            media[uri(id)] = Media(uri(id), path, size, added)
        }

        override fun access(saved: String): Access = when {
            SaveStore.inDownloads(saved) -> if (mounted) Access.OK else Access.UNAVAILABLE
            !pickedGranted -> Access.NO_ACCESS
            pickedReachable -> Access.OK
            else -> Access.UNAVAILABLE
        }

        override fun present(items: List<String>): Set<String> {
            if (!mediaStoreAnswers) throw IllegalStateException("no answer")
            return items.filter { it in media && it !in trash }.toSet()
        }

        override fun mediaIn(dir: String): List<Media> {
            if (!mediaStoreAnswers) throw IllegalStateException("no answer")
            return media.values.filter { it.path.startsWith("$dir/") && it.uri !in trash }
        }

        override fun setTrashed(item: String, trashed: Boolean) {
            calls += "${if (trashed) "trash" else "untrash"} $item"
            if (trashed && item == vanishOnTrash) {
                media.remove(item)
                throw SecurityException("gone")
            }
            if (refuse(item) || item !in media) throw SecurityException("refused")
            if (trashed) trash += item else trash -= item
        }

        override fun inTrash(items: List<String>): Set<String> = items.filter { it in trash }.toSet()

        override fun stampOf(uri: String): String? = documents[uri]?.first

        override fun erase(uri: String): Boolean {
            calls += "erase $uri"
            if ("locked" in uri) throw SecurityException("grant gone")
            return documents.remove(uri) != null
        }

        override fun prune(root: String?, dirs: List<String>): Pruned {
            if (pruneThrows) throw IllegalStateException("prune")
            calls += "prune ${dirs.sorted()}"
            val picked = root != null && !SaveStore.inDownloads(root)
            val existing = if (picked) documentDirs else this.dirs
            val held = if (picked) documents.values.map { it.second } else media.values.map { it.path }
            val removed = ArrayList<String>()
            val absent = ArrayList<String>()
            for (d in dirs.sortedByDescending { it.count { c -> c == '/' } }) {
                when {
                    d !in existing -> absent += d
                    held.none { it.startsWith("$d/") } && existing.none { it.startsWith("$d/") } -> {
                        existing -= d
                        removed += d
                    }
                }
            }
            return Pruned(removed, absent)
        }

        override fun restore(dirs: List<String>) {
            calls += "restore ${dirs.sorted()}"
            this.dirs += dirs
        }

        companion object {
            fun uri(id: Int) = "content://media/external_primary/downloads/$id"
        }
    }

    private val bin = FakeBin()
    private val deleter = Deleter(bin)
    private val tree = "content://com.android.externalstorage.documents/tree/primary%3ADocs"
    private val synkFolder = "content://com.android.externalstorage.documents/document/primary%3ADownload%2FSynk%2FFolders%2FTrip"

    private fun doc(path: String) = "$tree/document/primary%3ADocs%2F${path.replace("/", "%2F")}"

    private fun media(id: Int) = FakeBin.uri(id)

    /** A received row: a single file saved at [saved], or with [members] (path in folder to saved URI) a folder at Folders/<name>. */
    private fun received(
        id: String,
        saved: String? = null,
        stamp: String? = null,
        state: TransferState = TransferState.DONE,
        members: List<Triple<String, String?, String?>>? = null,
        dirs: List<String> = emptyList(),
        folderUri: String? = synkFolder,
        place: String = "Folders/Trip",
    ): Job {
        val folder = members != null
        return Job(id, false, if (folder) "Trip" else "$id.jpg", Category.PICTURES, if (folder) "group-$id" else "", members?.size ?: 1, 3, "Desk", 1_000).apply {
            this.state = state
            finishedAt = 1_100
            if (folder) {
                this.place = place
                uri = folderUri
                members.forEachIndexed { i, (path, savedAt, stampAt) ->
                    add(
                        Entry(path, "", 3, 0, false, "k$id-$i").also { entry ->
                            entry.done = savedAt != null
                            entry.saved = savedAt
                            entry.stamp = stampAt
                        },
                    )
                }
                dirs.forEach { add(Entry(it, "", 0, 0, true, "d$id-$it").also { entry -> entry.done = true }) }
            } else {
                uri = saved
                add(
                    Entry("$id.jpg", "", 3, 0, false, "key-$id").also { entry ->
                        entry.done = saved != null
                        entry.saved = saved
                        entry.stamp = stamp
                    },
                )
            }
        }
    }

    private fun sent(id: String, state: TransferState = TransferState.DONE) = Job(id, true, "$id.txt", Category.OTHER, "", 1, 3, "Desk", 0).apply {
        this.state = state
        add(Entry("$id.txt", "content://docs/$id", 3, 0, false, "key-$id"))
    }

    private fun delete(vararg jobs: Job, newer: (String) -> Boolean = { false }) = deleter.delete(jobs.map { Deleter.target(it, newer) })

    @Test
    fun aReceivedFileInDownloadsGoesToTheTrashAndComesBackWithItsRow() {
        // P1.
        bin.addMedia(1, "photo.jpg")
        val deleted = delete(received("photo", saved = media(1)))
        assertEquals(listOf("photo"), deleted.left)
        assertEquals(listOf(media(1)), deleted.trashed.single().items)
        assertTrue(media(1) in bin.trash)

        assertEquals(listOf("photo"), deleter.untrash(deleted.trashed).back.map { it.id })
        assertFalse(media(1) in bin.trash)
    }

    @Test
    fun sentRowsOnlyLeaveTheListAndTheirFilesAreNeverTouched() {
        // P2: 3 received and 2 sent.
        (1..3).forEach { bin.addMedia(it, "in$it.jpg") }
        val jobs = (1..3).map { received("in$it", saved = media(it)) } + listOf(sent("out1"), sent("out2", TransferState.CANCELLED))
        val deleted = deleter.delete(jobs.map { Deleter.target(it) { false } })
        assertEquals(listOf("in1", "in2", "in3", "out1", "out2"), deleted.left)
        assertEquals(listOf("in1", "in2", "in3"), deleted.trashed.map { it.id })
        assertTrue("nothing reached the sent rows' files", bin.calls.none { "docs" in it })
    }

    @Test
    fun aFolderTrashesOnlyTheFilesItSavedAndRemovesOnlyItsOwnEmptyDirectories() {
        // P3: a file at the top, one in sub/, one in sub/deeper/, and an empty directory it received.
        bin.addMedia(1, "Folders/Trip/a.txt")
        bin.addMedia(2, "Folders/Trip/sub/b.txt")
        bin.addMedia(3, "Folders/Trip/sub/deeper/c.txt")
        // Not the row's: an entry another folder transfer saved under the same path since.
        bin.addMedia(9, "Folders/Trip/other.txt", added = 5_000)
        bin.dirs += listOf("Folders/Trip", "Folders/Trip/sub", "Folders/Trip/sub/deeper", "Folders/Trip/empty", "Folders/Trip/mine-not")
        val trip = received(
            "trip",
            members = listOf(Triple("a.txt", media(1), null), Triple("sub/b.txt", media(2), null), Triple("sub/deeper/c.txt", media(3), null)),
            dirs = listOf("empty"),
        )
        val deleted = delete(trip)
        val trashed = deleted.trashed.single()
        assertEquals(listOf(media(1), media(2), media(3)), trashed.items)
        assertFalse("another row's file is untouched", media(9) in bin.trash)
        assertEquals("one request per entry", 3, bin.calls.count { it.startsWith("trash") })
        // Its received empty directory went; those holding trashed files stay for Restore; another's is never pruned.
        assertEquals(listOf("Folders/Trip/empty"), trashed.pruned)
        assertEquals(setOf("Folders/Trip", "Folders/Trip/sub", "Folders/Trip/sub/deeper"), trashed.remaining.toSet())
        assertTrue("Folders/Trip/mine-not" in bin.dirs)
        assertFalse(bin.calls.single { it.startsWith("prune") }.contains("mine-not"))
    }

    @Test
    fun aFolderWhoseFilesAreGoneLeavesANewerFolderAtItsPathAlone() {
        // B1: the old Trip was deleted outside Synk and a new Trip landed in the same directory.
        bin.addMedia(7, "Folders/Trip/a.txt", added = 9_000)
        bin.dirs += listOf("Folders/Trip", "Folders/Trip/empty")
        val stale = received("old", members = listOf(Triple("a.txt", media(1), null)), dirs = listOf("empty"))
        val deleted = delete(stale)
        assertEquals(listOf("old"), deleted.left)
        assertTrue(deleted.trashed.isEmpty())
        assertTrue("nothing trashed", bin.trash.isEmpty())
        assertTrue("nothing pruned", bin.calls.none { it.startsWith("prune") })
        assertTrue("the newer folder's empty directory stays", "Folders/Trip/empty" in bin.dirs)
    }

    @Test
    fun aFolderSavedBeforeIdsWereRecordedIsFoundByNameSizeAndWhenItWasAdded() {
        bin.addMedia(1, "Folders/Trip/sub/b.txt", size = 3, added = 1_050)
        // Same name, but added after the row finished: a newer file.
        bin.addMedia(2, "Folders/Trip/a.txt", size = 3, added = 4_000)
        // Same name and time, another size.
        bin.addMedia(3, "Folders/Trip/c.txt", size = 99, added = 1_050)
        bin.dirs += listOf("Folders/Trip", "Folders/Trip/sub")
        // Rows of 0.3.0 kept only file names and no saved URIs.
        val old = received("old", members = listOf(Triple("b.txt", null, null), Triple("a.txt", null, null), Triple("c.txt", null, null))).apply {
            entries.forEach { it.done = true }
        }
        val deleted = delete(old)
        assertEquals(listOf(media(1)), deleted.trashed.single().items)
        assertEquals(setOf(media(1)), bin.trash)
    }

    @Test
    fun aPickedFoldersFileIsDeletedForGoodOnlyWhileItIsTheFileTheRowSaved() {
        // P4, and B1 for a picked folder, where a document's ID is its path.
        bin.documents[doc("a.jpg")] = "3:111" to "a.jpg"
        val same = received("a", saved = doc("a.jpg"), stamp = "3:111")
        val deleted = delete(same)
        assertEquals(1, deleted.erased)
        assertFalse(doc("a.jpg") in bin.documents)

        // Deleted in Files, then a new a.jpg saved at the same path: other modified time.
        bin.documents[doc("b.jpg")] = "3:999" to "b.jpg"
        val stale = delete(received("b", saved = doc("b.jpg"), stamp = "3:111"))
        assertEquals("the row leaves", listOf("b"), stale.left)
        assertEquals(0, stale.erased)
        assertTrue("the newer file stays", doc("b.jpg") in bin.documents)
    }

    @Test
    fun aDocumentANewerRowSavedAtTheSamePathIsNeverAnOlderRowsToDelete() {
        bin.documents[doc("a.jpg")] = "3:111" to "a.jpg"
        val older = received("t-1", saved = doc("a.jpg"), stamp = "3:111")
        val deleted = delete(older) { it == doc("a.jpg") }
        assertEquals(listOf("t-1"), deleted.left)
        assertEquals(0, deleted.erased)
        assertTrue(doc("a.jpg") in bin.documents)
    }

    @Test
    fun aPickedFoldersFileSavedWithoutAStampIsNeverErasedAndItsRowStays() {
        // Saved by 0.3.0: a file of that name and size may be any file the owner put there since.
        bin.documents[doc("a.jpg")] = "3:111" to "a.jpg"
        val old = received("a", saved = doc("a.jpg"))
        assertEquals(Fate.KEEP, Deleter.fate(old))
        val deleted = delete(old)
        assertEquals(0, deleted.erased)
        assertTrue(doc("a.jpg") in bin.documents)
        assertTrue("only Remove from list takes it off", deleted.left.isEmpty())
        assertEquals(listOf("a.jpg"), deleted.older)
        assertTrue(bin.calls.none { it.startsWith("erase") })
    }

    @Test
    fun aDoneFolderFromBeforeIdsWithNoLocationWasInAPickedFolderAndStays() {
        // N1: not looked for in Download/Synk (it was not saved there), and not offered as Move to Trash.
        bin.addMedia(1, "Folders/Trip/a.txt", added = 1_050)
        val old = received("old", members = listOf(Triple("a.txt", null, null)), folderUri = null).apply { entries.forEach { it.done = true } }
        assertEquals(Fate.KEEP, Deleter.fate(old))
        val deleted = delete(old)
        assertEquals(listOf("Trip"), deleted.older)
        assertTrue(bin.trash.isEmpty())
    }

    @Test
    fun aPickedFoldersFolderErasesItsOwnCheckedFilesAndNeverTheDirectoryWhole() {
        bin.documents[doc("Folders/Trip/a.txt")] = "3:1" to "Folders/Trip/a.txt"
        bin.documents[doc("Folders/Trip/sub/b.txt")] = "3:2" to "Folders/Trip/sub/b.txt"
        // A newer file at a member's path, and a file the row never saved.
        bin.documents[doc("Folders/Trip/sub/c.txt")] = "3:9" to "Folders/Trip/sub/c.txt"
        bin.documents[doc("Folders/Trip/notes.txt")] = "5:5" to "Folders/Trip/notes.txt"
        bin.documentDirs += listOf("Folders/Trip", "Folders/Trip/sub", "Folders/Trip/empty")
        val trip = received(
            "trip",
            members = listOf(
                Triple("a.txt", doc("Folders/Trip/a.txt"), "3:1"),
                Triple("sub/b.txt", doc("Folders/Trip/sub/b.txt"), "3:2"),
                Triple("sub/c.txt", doc("Folders/Trip/sub/c.txt"), "3:3"),
            ),
            dirs = listOf("empty"),
            folderUri = "$tree/document/primary%3ADocs%2FFolders%2FTrip",
        )
        val deleted = delete(trip)
        assertEquals(1, deleted.erased)
        assertEquals(setOf(doc("Folders/Trip/sub/c.txt"), doc("Folders/Trip/notes.txt")), bin.documents.keys)
        assertTrue("never the directory itself", bin.calls.none { it == "erase $tree/document/primary%3ADocs%2FFolders%2FTrip" })
        // Its empty directory went; the ones still holding files stay.
        assertEquals(setOf("Folders/Trip", "Folders/Trip/sub"), bin.documentDirs)
    }

    @Test
    fun anItemAlreadyGoneOnlyLeavesTheList() {
        // P5: deleted in Files beforehand, already in the Trash, or a picked folder's document gone.
        bin.addMedia(2, "two.jpg")
        bin.trash += media(2)
        val deleted = delete(received("gone", saved = media(1)), received("trashed", saved = media(2)), received("doc", saved = doc("gone.jpg"), stamp = "3:1"))
        assertEquals(listOf("gone", "trashed", "doc"), deleted.left)
        assertTrue(deleted.trashed.isEmpty())
        assertEquals(0, deleted.erased)
        assertTrue(deleted.failed.isEmpty() && deleted.unavailable.isEmpty())
        assertTrue(bin.calls.none { it.startsWith("trash") || it.startsWith("erase") })
    }

    @Test
    fun storageThatDoesNotAnswerIsNotGoneAndItsRowsStay() {
        // M3: a picked folder's volume missing, Download/Synk's volume unmounted, MediaStore not answering.
        bin.documents[doc("a.jpg")] = "3:1" to "a.jpg"
        bin.pickedReachable = false
        val picked = delete(received("a", saved = doc("a.jpg"), stamp = "3:1"))
        assertEquals(listOf("a.jpg"), picked.unavailable)
        assertTrue(picked.left.isEmpty())
        assertTrue(doc("a.jpg") in bin.documents)

        bin.addMedia(1, "b.jpg")
        bin.mounted = false
        assertEquals(listOf("b.jpg"), delete(received("b", saved = media(1))).unavailable)
        bin.mounted = true
        bin.mediaStoreAnswers = false
        val unanswered = delete(received("b", saved = media(1)))
        assertEquals("a failed presence query keeps the row", listOf("b.jpg"), unanswered.unavailable)
        assertTrue(unanswered.left.isEmpty())
        assertTrue(bin.trash.isEmpty())
    }

    @Test
    fun aFailedOrCancelledRowTrashesWhatItSavedAndNamesItsPartialToDiscard() {
        // M1/M2: a failed folder saved one file before failing; a cancelled file saved nothing.
        bin.addMedia(1, "Folders/Trip/a.txt")
        bin.dirs += "Folders/Trip"
        val folder = received("f", state = TransferState.FAILED, members = listOf(Triple("a.txt", media(1), null), Triple("b.txt", null, null)))
        val file = received("c", state = TransferState.CANCELLED)
        val targets = listOf(folder, file).map { Deleter.target(it) { false } }
        assertEquals(listOf(Fate.TRASH, Fate.LIST), targets.map { it.fate })
        val deleted = deleter.delete(targets)
        assertEquals(listOf("f", "c"), deleted.left)
        assertEquals(setOf(media(1)), bin.trash)
        assertEquals(listOf(Triple("f", "group-f", true), Triple("c", "key-c", false)), Deleter.discards(targets, deleted) { true })
        // The PC sent the cancelled file again meanwhile: its partial is in use, not discarded.
        assertEquals(listOf(Triple("f", "group-f", true)), Deleter.discards(targets, deleted) { it != "c" })
    }

    @Test
    fun aTrashThatFailsPutsBackWhatWentAndAnEntryGoneMeanwhileIsSkipped() {
        (1..3).forEach { bin.addMedia(it, "Folders/Trip/$it.txt") }
        bin.refuse = { it == media(3) }
        val trip = received("trip", members = (1..3).map { Triple("$it.txt", media(it), null) })
        val failed = delete(trip)
        assertEquals(listOf("Trip"), failed.failed)
        assertTrue(failed.left.isEmpty())
        assertTrue("the first two came back", bin.trash.isEmpty())

        bin.refuse = { false }
        bin.vanishOnTrash = media(2)
        val skipped = delete(trip)
        assertEquals(listOf("trip"), skipped.left)
        assertEquals("Undo is never asked for the entry that vanished", listOf(media(1), media(3)), skipped.trashed.single().items)
    }

    @Test
    fun aDirectoryThatCannotBePrunedDoesNotFailTheDelete() {
        bin.addMedia(1, "Folders/Trip/a.txt")
        bin.pruneThrows = true
        val deleted = delete(received("trip", members = listOf(Triple("a.txt", media(1), null))))
        assertEquals(listOf("trip"), deleted.left)
        assertTrue(deleted.failed.isEmpty())
    }

    @Test
    fun undoBringsBackRowsWhoseFilesAllCameBackWithTheirEmptyDirectories() {
        bin.addMedia(1, "Folders/Trip/a.txt")
        bin.addMedia(2, "b.jpg")
        bin.dirs += listOf("Folders/Trip", "Folders/Trip/empty")
        val deleted = delete(
            received("trip", members = listOf(Triple("a.txt", media(1), null)), dirs = listOf("empty")),
            received("b", saved = media(2)),
        )
        assertFalse("Folders/Trip/empty" in bin.dirs)
        // b's file cannot come back out of the Trash.
        bin.refuse = { it == media(2) }
        val untrashed = deleter.untrash(deleted.trashed)
        assertEquals(listOf("trip"), untrashed.back.map { it.id })
        assertFalse(untrashed.complete)
        assertTrue("its received empty directory is back", "Folders/Trip/empty" in bin.dirs)
        assertTrue(media(2) in bin.trash)
    }

    @Test
    fun aFolderPartlyBroughtBackReturnsWithItsRowSoItsFilesStayFindable() {
        // R2: 2 of its 3 files come back; the row returns, and the one still in the Trash reads as gone to it.
        (1..3).forEach { bin.addMedia(it, "Folders/Trip/$it.txt") }
        val deleted = delete(received("trip", members = (1..3).map { Triple("$it.txt", media(it), null) }))
        bin.refuse = { it == media(3) }
        val untrashed = deleter.untrash(deleted.trashed)
        assertEquals(listOf("trip"), untrashed.back.map { it.id })
        assertFalse(untrashed.complete)
        assertEquals(setOf(media(3)), bin.trash)
    }

    @Test
    fun aLaterSweepRemovesTrashedFoldersDirectoriesOnceTheirTrashIsEmptied() {
        bin.addMedia(1, "Folders/Trip/sub/a.txt")
        bin.dirs += listOf("Folders/Trip", "Folders/Trip/sub")
        val dirs = listOf("Folders/Trip", "Folders/Trip/sub")
        assertTrue(deleter.sweep(dirs).isEmpty())
        // Android empties its Trash after 30 days: the trashed file is gone, its directories hold nothing.
        bin.media.clear()
        assertEquals(setOf("Folders/Trip", "Folders/Trip/sub"), deleter.sweep(dirs).toSet())
        assertTrue(bin.dirs.isEmpty())
    }

    @Test
    fun eachRowsFateFollowsWhereItsFilesWereSaved() {
        assertEquals(Fate.TRASH, Deleter.fate(received("a", saved = media(1))))
        assertEquals(Fate.ERASE, Deleter.fate(received("b", saved = doc("b.jpg"), stamp = "3:1")))
        assertEquals("saved without a stamp", Fate.KEEP, Deleter.fate(received("b", saved = doc("b.jpg"))))
        assertEquals(Fate.LIST, Deleter.fate(sent("c")))
        assertEquals(Fate.LIST, Deleter.fate(received("d", state = TransferState.FAILED)))
        assertEquals(Fate.LIST, Deleter.fate(received("e", members = listOf(Triple("a.txt", null, null)), state = TransferState.CANCELLED)))
        // A folder row never reaches beyond its own folder under Folders/: no legacy search, no directories.
        for (place in listOf("", "Folders", "Folders/", "Folders/a/b", "Folders/..", "Pictures/Trip")) {
            val bad = received("f", members = listOf(Triple("a.txt", null, null)), place = place).apply { entries.forEach { it.done = true } }
            val target = Deleter.target(bad) { false }
            assertEquals(place, Fate.LIST, target.fate)
            assertTrue(place, target.dirs.isEmpty())
        }
    }

    @Test
    fun aFolderRowsDirectoriesAreItsOwnAndNothingAbove() {
        val trip = received("t", members = listOf(Triple("sub/deeper/c.txt", media(1), null), Triple("a.txt", media(2), null)), dirs = listOf("empty/inner", ""))
        assertEquals(
            setOf("Folders/Trip", "Folders/Trip/sub", "Folders/Trip/sub/deeper", "Folders/Trip/empty", "Folders/Trip/empty/inner"),
            Deleter.target(trip) { false }.dirs.toSet(),
        )
        assertEquals(listOf("Folders/Trip/sub", "Folders/Trip"), Deleter.ancestors("Folders/Trip/sub/b.txt", "Folders/Trip"))
        assertTrue(Deleter.ancestors("Folders/Other/b.txt", "Folders/Trip").isEmpty())
    }

    @Test
    fun thePlanCountsEachKind() {
        val plan = Deleter.plan(listOf(false to Fate.TRASH, false to Fate.TRASH, false to Fate.ERASE, true to Fate.LIST, false to Fate.LIST, false to Fate.KEEP))
        assertEquals(DeletePlan(trash = 2, erase = 1, sent = 1, unsaved = 1, older = 1), plan)
    }

    @Test
    fun aRowReplacedByANewerSaveIsNeverTouchedEvenWithTheNewerRowGone() {
        // R1: A's file was deleted in Files, the PC sent the same file again to the same path (row B,
        // same size, same sender's modified time), and B was removed from the list.
        val engine = object : TransferEngine {
            override fun send(item: SendItem) = false
            override fun stop(transferId: Long, incoming: Boolean, keep: Boolean) = Unit
            override fun stopGroup(groupKey: String, incoming: Boolean, keep: Boolean) = Unit
            override fun ask(key: String, wholeGroup: Boolean, action: String) = false
            override fun unavailable(key: String, wholeGroup: Boolean, reason: String) = Unit
            override fun finishGroup(groupKey: String) = Unit
        }
        val book = TransferBook(engine, { 1_000_000L }, 1L, {}, {})
        val report = doc("report.pdf")
        book.onIncoming(1L, "ka", false, "report.pdf", "report.pdf", Category.DOCUMENTS, 3L, 0L, "", "", 0L, 0L)
        book.onStatus(true, 1L, "done", "", false, report, "3:111")
        val a = book.jobs().single()
        book.onIncoming(2L, "kb", false, "report.pdf", "report.pdf", Category.DOCUMENTS, 3L, 0L, "", "", 0L, 0L)
        book.onStatus(true, 2L, "done", "", false, report, "3:111")
        val b = book.jobs().first { it !== a }
        book.remove(listOf(b.id))
        bin.documents[report] = "3:111" to "report.pdf"

        val target = Deleter.target(a) { false }
        assertEquals(Fate.LIST, target.fate)
        val deleted = deleter.delete(listOf(target))
        assertEquals("the stale row leaves", listOf(a.id), deleted.left)
        assertEquals(0, deleted.erased)
        assertTrue("B's file stays", report in bin.documents)
        assertTrue(bin.calls.none { it.startsWith("erase") })
    }

    @Test
    fun aRowThePcStartedSendingAgainIsLeftAsItIs() {
        // R3: a failed folder the PC resumed while the delete ran: its saved files and row stay.
        bin.addMedia(1, "Folders/Trip/a.txt")
        val target = Deleter.target(received("f", state = TransferState.FAILED, members = listOf(Triple("a.txt", media(1), null)))) { false }
        val deleted = deleter.delete(listOf(target)) { it == "f" }
        assertTrue(deleted.left.isEmpty())
        assertTrue(bin.trash.isEmpty())
        assertTrue(deleted.failed.isEmpty())
        assertTrue(Deleter.discards(listOf(target), deleted) { true }.isEmpty())
    }

    @Test
    fun aFailedFolderFromBeforeIdsTrashesWhatItCanFindAndSaysTheRestWasLeft() {
        // R4: a 0.3.0 folder row that failed kept no location; two members were saved, one is found.
        bin.addMedia(1, "Folders/Trip/a.txt", size = 3, added = 1_050)
        val old = received(
            "old",
            state = TransferState.FAILED,
            members = listOf(Triple("a.txt", null, null), Triple("b.txt", null, null), Triple("c.txt", null, null)),
            folderUri = null,
        ).apply { entries.take(2).forEach { it.done = true } }
        val deleted = delete(old)
        assertEquals(listOf("old"), deleted.left)
        assertEquals(setOf(media(1)), bin.trash)
        assertEquals(listOf("Trip"), deleted.leftBehind)

        // Nothing of it found at all (it was in a picked folder): the row leaves, and the notice says so.
        val elsewhere = received("x", state = TransferState.FAILED, members = listOf(Triple("z.txt", null, null)), folderUri = null).apply {
            entries.forEach { it.done = true }
        }
        val none = delete(elsewhere)
        assertEquals(listOf("x"), none.left)
        assertEquals(listOf("Trip"), none.leftBehind)
    }

    @Test
    fun aPickedFolderSynkGaveBackStaysWithNoAccessRatherThanUnavailable() {
        // R5: Save to changed and the old folder's grant was released.
        bin.documents[doc("a.jpg")] = "3:1" to "a.jpg"
        bin.pickedGranted = false
        val deleted = delete(received("a", saved = doc("a.jpg"), stamp = "3:1"))
        assertEquals(listOf("a.jpg"), deleted.noAccess)
        assertTrue(deleted.unavailable.isEmpty())
        assertTrue(deleted.left.isEmpty())
        assertTrue(doc("a.jpg") in bin.documents)
    }

    @Test
    fun aSecondDeleteWhileOneRunsIsIgnored() {
        val gate = OneAtATime()
        assertTrue(gate.take())
        assertFalse("a double tap", gate.take())
        gate.release()
        assertTrue(gate.take())
    }
}
