package aa.synk.files

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNotSame
import org.junit.Assert.assertNull
import org.junit.Assert.assertSame
import org.junit.Assert.assertTrue
import org.junit.Test
import java.util.concurrent.ConcurrentLinkedQueue
import java.util.concurrent.CountDownLatch
import java.util.concurrent.Executors
import java.util.concurrent.TimeUnit
import java.util.concurrent.atomic.AtomicReference

class TransferBookTest {

    private class FakeEngine : TransferEngine {
        var connected = false
        val sent = ArrayList<SendItem>()
        val stops = ArrayList<String>()

        override fun send(item: SendItem): Boolean {
            if (!connected) return false
            sent += item
            return true
        }

        override fun stop(transferId: Long, incoming: Boolean, keep: Boolean) {
            stops += "stop $transferId in=$incoming keep=$keep"
        }

        override fun stopGroup(groupKey: String, incoming: Boolean, keep: Boolean) {
            stops += "group $groupKey in=$incoming keep=$keep"
        }

        val asks = ArrayList<String>()

        override fun ask(key: String, wholeGroup: Boolean, action: String): Boolean {
            if (!connected) return false
            asks += "$action $key group=$wholeGroup"
            return true
        }

        override fun unavailable(key: String, wholeGroup: Boolean, reason: String) {
            asks += "unavailable $key group=$wholeGroup: $reason"
        }

        val finished = ArrayList<String>()

        override fun finishGroup(groupKey: String) {
            finished += groupKey
        }
    }

    private val engine = FakeEngine()
    private var now = 1_000_000L
    private val changes = ArrayList<String?>()
    private var waits = 0
    private val dropped = ArrayList<String>()
    private val book = TransferBook(engine, { now }, 100L, { changes += it?.id }, { waits++ }, { jobs -> dropped += jobs.map { it.id } })

    private fun connect() {
        engine.connected = true
        book.onConnected("Desk")
    }

    private fun file(name: String, size: Long = 1000, transient: Boolean = false) =
        Entry(name, "content://docs/$name", size, 5L, false, "key-$name", transient)

    private fun row(id: String) = book.rows().first { it.id == id }

    @Test
    fun aQueuedSendWaitsWithoutExpiringAndStartsWhenConnected() {
        val job = book.addSend("a.pdf", Category.DOCUMENTS, "", listOf(file("a.pdf")))
        assertEquals(1, waits)
        assertEquals(TransferState.QUEUED, row(job.id).state)
        assertEquals("Waiting for your PC", row(job.id).reason)

        now += 3 * 24 * 3600 * 1000L
        assertEquals(TransferState.QUEUED, row(job.id).state)
        assertTrue(engine.sent.isEmpty())
        assertTrue(book.hasWaiting())

        connect()
        assertEquals(listOf("a.pdf"), engine.sent.map { it.name })
        assertEquals(100L, engine.sent[0].transferId)
        assertEquals("key-a.pdf", engine.sent[0].fileKey)
        assertNull(row(job.id).reason)
        book.onStatus(false, 100L, "active", "", false, "")
        assertEquals(TransferState.ACTIVE, row(job.id).state)
        assertFalse(book.hasWaiting())
        book.onProgress(false, 100L, 400L, 2_000L)
        assertEquals(400L, row(job.id).doneBytes)
        assertEquals(2_000L, row(job.id).bytesPerSec)
        assertEquals(1L, row(job.id).etaSecs)
        book.onStatus(false, 100L, "done", "", true, "")
        assertEquals(TransferState.DONE, row(job.id).state)
        assertEquals(1000L, row(job.id).doneBytes)
        assertEquals(0L, row(job.id).bytesPerSec)
    }

    @Test
    fun rowsAreNewestFirstAndAtMost200WithTheOldestFinishedDroppedFirst() {
        connect()
        val first = book.addSend("first", Category.OTHER, "", listOf(file("first")))
        repeat(TransferBook.MAX_ROWS - 1) { i ->
            book.addSend("f$i", Category.OTHER, "", listOf(file("f$i")))
            book.onStatus(false, engine.sent.last().transferId, "done", "", true, "")
        }
        assertEquals(TransferBook.MAX_ROWS, book.rows().size)
        book.addSend("newest", Category.OTHER, "", listOf(file("newest")))
        val rows = book.rows()
        assertEquals(TransferBook.MAX_ROWS, rows.size)
        assertEquals("newest", rows.first().name)
        assertTrue("an unfinished row is kept", rows.any { it.id == first.id })
        assertFalse("the oldest finished row went", rows.any { it.name == "f0" })
    }

    @Test
    fun aDroppedLinkRequeuesTheSendAndTheNextConnectionResumesItWithTheSameKey() {
        connect()
        val job = book.addSend("v.mp4", Category.VIDEOS, "", listOf(file("v.mp4", 10_000)))
        book.onProgress(false, 100L, 6_000L, 1L)
        book.onStatus(false, 100L, "failed", "disconnected", false, "")
        book.onDisconnected()
        engine.connected = false
        assertEquals(TransferState.QUEUED, row(job.id).state)
        assertEquals("Waiting for Desk", row(job.id).reason)
        assertEquals(6_000L, row(job.id).doneBytes)

        connect()
        assertEquals(2, engine.sent.size)
        assertEquals(engine.sent[0].fileKey, engine.sent[1].fileKey)
        assertTrue(engine.sent[1].transferId != engine.sent[0].transferId)
    }

    @Test
    fun aSharedImageAsksForThePcClipboardOnEveryAttemptAndAPickedOneNever() {
        connect()
        val shared = book.addSend("s.jpg", Category.PICTURES, "", listOf(Entry("s.jpg", "content://p/s", 900, 5L, false, "ks", toClipboard = true)))
        val picked = book.addSend("p.jpg", Category.PICTURES, "", listOf(file("p.jpg")))
        assertEquals(listOf("s.jpg" to true, "p.jpg" to false), engine.sent.map { it.name to it.toClipboard })
        book.act(shared.id, TransferAction.PAUSE)
        book.act(shared.id, TransferAction.RESUME)
        book.onStatus(false, engine.sent.last().transferId, "failed", "i/o error", true, "")
        book.act(shared.id, TransferAction.RETRY)
        book.act(picked.id, TransferAction.PAUSE)
        book.act(picked.id, TransferAction.RESUME)
        assertEquals(
            listOf("s.jpg" to true, "p.jpg" to false, "s.jpg" to true, "s.jpg" to true, "p.jpg" to false),
            engine.sent.map { it.name to it.toClipboard },
        )
    }

    @Test
    fun pauseResumeCancelAndRetryBecomeEngineCallsAndStates() {
        connect()
        val job = book.addSend("v.mp4", Category.VIDEOS, "", listOf(file("v.mp4")))
        book.onStatus(false, 100L, "active", "", false, "")
        book.act(job.id, TransferAction.PAUSE)
        assertEquals(listOf("stop 100 in=false keep=true"), engine.stops)
        assertEquals(TransferState.PAUSED, row(job.id).state)
        // The engine's last progress for it still counts; its own report of the pause changes nothing.
        assertTrue(book.onProgress(false, 100L, 700L, 5L))
        assertEquals(700L, row(job.id).doneBytes)
        assertEquals(0L, row(job.id).bytesPerSec)
        assertNull(book.onStatus(false, 100L, "paused", "", false, ""))
        assertFalse("nothing after it", book.onProgress(false, 100L, 800L, 5L))

        book.act(job.id, TransferAction.RESUME)
        assertEquals(101L, engine.sent.last().transferId)
        book.onStatus(false, 101L, "failed", "size over limit", true, "")
        assertEquals(TransferState.FAILED, row(job.id).state)
        assertEquals("Size over limit", row(job.id).reason)
        book.act(job.id, TransferAction.RETRY)
        assertEquals(102L, engine.sent.last().transferId)

        book.act(job.id, TransferAction.CANCEL)
        assertEquals("stop 102 in=false keep=false", engine.stops.last())
        assertEquals(TransferState.CANCELLED, row(job.id).state)
        // A cancelled send kept what it reads from, so it can be retried.
        book.act(job.id, TransferAction.RETRY)
        assertEquals(103L, engine.sent.last().transferId)
        assertEquals(TransferState.QUEUED, row(job.id).state)
        book.onStatus(false, 103L, "failed", "size over limit", true, "")

        book.act(job.id, TransferAction.REMOVE)
        assertTrue(book.rows().isEmpty())
        assertNull(changes.last())
    }

    @Test
    fun aFolderIsOneRowThatSendsItsDirectoriesAndFilesAsOneGroup() {
        connect()
        val entries = listOf(
            Entry("sub", "content://d/sub", 0, 1L, true, "k0"),
            file("a.txt", 100),
            Entry("sub/b.txt", "content://d/b", 300, 1L, false, "k2"),
        )
        val job = book.addSend("Trip", Category.FOLDERS, "group1", entries, source = "content://tree")
        assertEquals(2, row(job.id).files)
        assertEquals(400L, row(job.id).totalBytes)
        assertEquals(listOf("sub", "a.txt", "sub/b.txt"), engine.sent.map { it.name })
        assertTrue(engine.sent.all { it.groupKey == "group1" && it.groupFolder == "Trip" && it.groupFiles == 2L && it.groupBytes == 400L })

        book.onStatus(false, 100L, "done", "", true, "")
        book.onStatus(false, 101L, "done", "", true, "")
        assertEquals(TransferState.QUEUED, row(job.id).state)
        book.onProgress(false, 102L, 150L, 0L)
        assertEquals(TransferState.ACTIVE, row(job.id).state)
        assertEquals(250L, row(job.id).doneBytes)

        book.act(job.id, TransferAction.PAUSE)
        assertEquals(listOf("group group1 in=false keep=true"), engine.stops)
        book.act(job.id, TransferAction.RESUME)
        assertEquals("only the unfinished file goes again", "sub/b.txt", engine.sent.last().name)
        book.onStatus(false, engine.sent.last().transferId, "failed", "could not read the file", false, "")
        assertEquals(TransferState.FAILED, row(job.id).state)
        assertEquals("1 of 2 failed: Could not read the file", row(job.id).reason)
    }

    @Test
    fun incomingFilesAndFoldersBuildRowsFromEngineEvents() {
        connect()
        book.onIncoming(7L, "fk", false, "x.jpg", "x.jpg", Category.PICTURES, 2_000L, 0L, "", "", 0L, 0L)
        val single = book.rows().first()
        assertFalse(single.outgoing)
        assertEquals("Desk", single.peer)
        assertEquals(TransferState.ACTIVE, single.state)
        book.onProgress(true, 7L, 1_000L, 500L)
        assertEquals(1_000L, row(single.id).doneBytes)
        book.onStatus(true, 7L, "done", "", false, "content://media/1")
        assertEquals(TransferState.DONE, row(single.id).state)
        assertEquals("content://media/1", row(single.id).uri)
        assertEquals("the phone does not sort files by category", "", book.job(single.id)!!.place)
        assertEquals("Download/Synk", TransferBook.locationOf("Download/Synk", book.job(single.id)!!.place))

        book.onIncoming(8L, "d1", true, "empty", "Folders/Trip (2)/empty", Category.FOLDERS, 0L, 0L, "g", "Trip (2)", 2L, 30L)
        book.onIncoming(9L, "f1", false, "a", "Folders/Trip (2)/a", Category.FOLDERS, 10L, 0L, "g", "Trip (2)", 2L, 30L)
        val folder = book.rows().first()
        assertEquals("Trip (2)", folder.name)
        assertEquals(2, folder.files)
        book.onStatus(true, 8L, "done", "", false, "")
        book.onStatus(true, 9L, "done", "", false, "content://media/2")
        assertEquals("one of two files is in", TransferState.ACTIVE, row(folder.id).state)
        book.onIncoming(10L, "f2", false, "b", "Folders/Trip (2)/b", Category.FOLDERS, 20L, 0L, "g", "Trip (2)", 2L, 30L)
        book.onStatus(true, 10L, "done", "", false, "content://media/3")
        assertEquals(TransferState.DONE, row(folder.id).state)
        assertEquals("a finished folder's name is freed", listOf("g"), engine.finished)
        assertEquals(30L, row(folder.id).doneBytes)
        assertEquals("Folders/Trip (2)", book.job(folder.id)!!.place)
        assertEquals("Phone/Folders/Trip (2)", TransferBook.locationOf("Phone", book.job(folder.id)!!.place))
        assertEquals(2, book.rows().size)
    }

    /**
     * The PC picks transfer ids anywhere in an unsigned 64-bit range; the engine hands those above
     * `Long.MAX_VALUE` over as negative Longs (the same bits). A folder of them, its offers running
     * 15 ahead of its verdicts as the engine pipelines them, finishes; a paused file's id goes back
     * unchanged.
     */
    @Test
    fun incomingTransfersWithNegativeIdsFinishAndPauseLikeAnyOther() {
        connect()
        val first = Long.MIN_VALUE + 1
        val files = 20
        for (i in 0 until files) {
            book.onIncoming(first + i, "f$i", false, "p$i.jpg", "Folders/Shots (2)/p$i.jpg", Category.FOLDERS, 10L, 0L, "g", "Shots (2)", files.toLong(), 10L * files)
            if (i >= 15) book.onStatus(true, first + i - 15, "done", "", false, "content://media/$i")
        }
        for (i in files - 15 until files) book.onStatus(true, first + i, "done", "", false, "")
        val folder = book.rows().first()
        assertEquals(TransferState.DONE, folder.state)
        assertEquals(10L * files, folder.doneBytes)

        book.onIncoming(-5L, "big", false, "big.bin", "big.bin", Category.OTHER, 1_000L, 0L, "", "", 0L, 0L)
        book.act(book.rows().first().id, TransferAction.PAUSE)
        assertEquals("stop -5 in=true keep=true", engine.stops.last())
    }

    @Test
    fun anIncomingFileTheLinkDroppedResumesInTheSameRowWhenThePcSendsItAgain() {
        connect()
        book.onIncoming(7L, "fk", false, "v.mp4", "v.mp4", Category.VIDEOS, 64L, 0L, "", "", 0L, 0L)
        val id = book.rows().first().id
        book.onStatus(true, 7L, "failed", "disconnected", false, "")
        assertEquals(TransferState.FAILED, row(id).state)
        assertEquals("Disconnected", row(id).reason)

        book.onIncoming(8L, "fk", false, "v.mp4", "v.mp4", Category.VIDEOS, 64L, 16L, "", "", 0L, 0L)
        assertEquals(1, book.rows().size)
        assertEquals(TransferState.ACTIVE, row(id).state)
        assertEquals(16L, row(id).doneBytes)

        book.act(id, TransferAction.PAUSE)
        assertEquals("stop 8 in=true keep=true", engine.stops.last())
        assertEquals(TransferState.PAUSED, row(id).state)
        assertNull(row(id).reason)
    }

    @Test
    fun incomingRowsResumeRetryAndCancelByAskingThePc() {
        connect()
        book.onIncoming(7L, "fk", false, "v.mp4", "v.mp4", Category.VIDEOS, 64L, 0L, "", "", 0L, 0L)
        val id = book.rows().first().id
        book.act(id, TransferAction.PAUSE)
        book.act(id, TransferAction.RESUME)
        assertEquals("resume fk group=false", engine.asks.last())
        assertEquals(TransferState.QUEUED, row(id).state)
        assertEquals(TransferBook.ASKED, row(id).reason)
        book.onIncoming(8L, "fk", false, "v.mp4", "v.mp4", Category.VIDEOS, 64L, 24L, "", "", 0L, 0L)
        assertEquals(TransferState.ACTIVE, row(id).state)

        book.onStatus(true, 8L, "failed", "disconnected", false, "")
        book.act(id, TransferAction.RETRY)
        assertEquals("retry fk group=false", engine.asks.last())
        book.onUnavailable("fk", false, "Synk on the PC no longer has this file")
        assertEquals(TransferState.FAILED, row(id).state)
        assertEquals("Synk on the PC no longer has this file", row(id).reason)

        // A folder that is not open is cancelled by asking, which deletes what the phone kept.
        book.onIncoming(9L, "f1", false, "a", "Folders/Trip/a", Category.FOLDERS, 10L, 0L, "g", "Trip", 2L, 30L)
        val folder = book.rows().first().id
        book.act(folder, TransferAction.PAUSE)
        assertEquals("group g in=true keep=true", engine.stops.last())
        book.act(folder, TransferAction.CANCEL)
        assertEquals("cancel g group=true", engine.asks.last())
        assertEquals(TransferState.CANCELLED, row(folder).state)
        assertEquals(listOf("g"), engine.finished)
    }

    @Test
    fun anAskWhileOfflineGoesOutOnceConnected() {
        connect()
        book.onIncoming(7L, "fk", false, "v.mp4", "v.mp4", Category.VIDEOS, 64L, 0L, "", "", 0L, 0L)
        val id = book.rows().first().id
        book.act(id, TransferAction.PAUSE)
        engine.connected = false
        book.onDisconnected()
        book.act(id, TransferAction.RESUME)
        assertTrue(engine.asks.isEmpty())
        assertEquals("Waiting for Desk", row(id).reason)
        connect()
        assertEquals(listOf("resume fk group=false"), engine.asks)
        assertEquals(TransferBook.ASKED, row(id).reason)
    }

    @Test
    fun thePcAskingAboutASendResendsItEndsItOrSaysItIsGone() {
        connect()
        val job = book.addSend("a.pdf", Category.DOCUMENTS, "", listOf(file("a.pdf")))
        book.onStatus(false, 100L, "paused", "", true, "")
        assertEquals(TransferState.PAUSED, row(job.id).state)

        book.onAsked("key-a.pdf", false, "resume")
        assertEquals(101L, engine.sent.last().transferId)
        assertEquals("key-a.pdf", engine.sent.last().fileKey)
        book.onAsked("key-a.pdf", false, "cancel")
        assertEquals(TransferState.CANCELLED, row(job.id).state)
        assertEquals(TransferBook.CANCELLED_ON_PC, row(job.id).reason)
        assertTrue("the engine already stopped it", engine.stops.isEmpty())

        book.onAsked("nope", true, "retry")
        assertEquals("unavailable nope group=true: ${TransferBook.GONE}", engine.asks.last())
        book.onAsked("key-a.pdf", false, "retry")
        assertEquals("a send cancelled on the PC can be asked for again", 102L, engine.sent.last().transferId)

        book.addSend("b.pdf", Category.DOCUMENTS, "", listOf(file("b.pdf")))
        book.onStatus(false, engine.sent.last().transferId, "done", "", true, "")
        book.onAsked("key-b.pdf", false, "retry")
        assertEquals("unavailable key-b.pdf group=false: ${TransferBook.ALREADY_SENT}", engine.asks.last())
    }

    @Test
    fun aRefusalByThePcFailsTheRowWithItsReasonCleaned() {
        connect()
        val job = book.addSend("a.zip", Category.COMPRESSED, "", listOf(file("a.zip")))
        book.onStatus(false, 100L, "failed", "configuration error: receiving files is turned off", true, "")
        assertEquals("Receiving files is turned off", row(job.id).reason)
    }

    @Test
    fun afterARestartSendsWaitAgainButOnesOnlyThatProcessCouldReadFail() {
        connect()
        val kept = book.addSend("a", Category.OTHER, "", listOf(file("a")))
        val shared = book.addSend("b", Category.OTHER, "", listOf(file("b", transient = true)))
        val pausedShare = book.addSend("p", Category.OTHER, "", listOf(file("p", transient = true)))
        book.act(pausedShare.id, TransferAction.PAUSE)
        book.onIncoming(50L, "in", false, "c", "c", Category.OTHER, 9L, 0L, "", "", 0L, 0L)
        val text = JobStore.encode(book.jobs(), book.nextRowNumber())

        val again = TransferBook(FakeEngine(), { now }, 1L, {}, {})
        val (jobs, next) = JobStore.decode(text)
        again.restore(jobs, next)
        val rows = again.rows().associateBy { it.name }
        assertEquals(TransferState.QUEUED, rows.getValue("a").state)
        assertEquals(TransferState.FAILED, rows.getValue("b").state)
        assertEquals(TransferBook.SHARE_GONE, rows.getValue("b").reason)
        assertEquals("a paused share is gone too", TransferState.FAILED, rows.getValue("p").state)
        assertEquals(TransferBook.SHARE_GONE, rows.getValue("p").reason)
        assertEquals(TransferState.FAILED, rows.getValue("c").state)
        assertEquals(kept.id, rows.getValue("a").id)
        assertEquals(shared.id, rows.getValue("b").id)
        val newer = again.addSend("d", Category.OTHER, "", listOf(file("d")))
        assertTrue("row ids stay unique", again.rows().count { it.id == newer.id } == 1)
    }

    @Test
    fun aSendLetsGoOfItsSourceOnceDoneOrDroppedFromTheListButNotWhenCancelled() {
        connect()
        val done = book.addSend("a", Category.OTHER, "", listOf(file("a")))
        val cancelled = book.addSend("b", Category.OTHER, "", listOf(file("b")))
        val failed = book.addSend("c", Category.OTHER, "", listOf(file("c")))
        assertFalse(book.released(done))
        book.onStatus(false, 100L, "done", "", true, "")
        assertTrue("a finished send needs its file no more", book.released(done))
        book.act(cancelled.id, TransferAction.CANCEL)
        assertFalse("a cancelled send can be retried", book.released(cancelled))
        book.onStatus(false, 102L, "failed", "could not read the file", false, "")
        assertFalse("a failed send can be retried", book.released(failed))
        book.act(cancelled.id, TransferAction.RETRY)
        assertEquals("key-b", engine.sent.last().fileKey)
        book.act(cancelled.id, TransferAction.CANCEL)

        book.act(done.id, TransferAction.REMOVE)
        assertEquals(listOf(done.id), dropped)
        book.remove(book.rows().map { it.id })
        assertEquals(listOf(done.id, failed.id, cancelled.id), dropped)
    }

    @Test
    fun removingManyRowsTakesOnlyFinishedOnesAndHandsThemBack() {
        connect()
        val done = book.addSend("a", Category.OTHER, "", listOf(file("a")))
        val running = book.addSend("b", Category.OTHER, "", listOf(file("b")))
        val failed = book.addSend("c", Category.OTHER, "", listOf(file("c")))
        book.onStatus(false, 100L, "done", "", true, "")
        book.onStatus(false, 102L, "failed", "could not read the file", false, "")
        changes.clear()
        val removed = book.remove(listOf(done.id, running.id, failed.id, "t-404"))
        assertEquals(listOf(failed.id, done.id), removed.map { it.id })
        assertEquals("one change for the lot", listOf<String?>(null), changes)
        assertEquals(listOf(failed.id, done.id), dropped)
        assertEquals(listOf(running.id), book.rows().map { it.id })
        assertTrue("nothing left the list", book.remove(listOf(running.id)).isEmpty())
    }

    @Test
    fun undoneRowsGoBackWhereTheyWereAmongRowsAddedSince() {
        connect()
        val jobs = (1..4).map { book.addSend("f$it", Category.OTHER, "", listOf(file("f$it"))) }
        jobs.forEach { book.onStatus(false, engine.sent.first { s -> s.name == it.name }.transferId, "done", "", true, "") }
        val removed = book.remove(listOf(jobs[0].id, jobs[2].id))
        val later = book.addSend("later", Category.OTHER, "", listOf(file("later")))
        book.putBack(removed)
        assertEquals(listOf(later.id, jobs[3].id, jobs[2].id, jobs[1].id, jobs[0].id), book.rows().map { it.id })
        book.putBack(removed)
        assertEquals("a row already back is not doubled", 5, book.rows().size)
    }

    @Test
    fun aSavedFileRecordsWhereAndWhatItWasAndAFolderMemberKeepsItsPathInTheFolder() {
        connect()
        book.onIncoming(7L, "fk", false, "x.jpg", "x.jpg", Category.PICTURES, 3L, 0L, "", "", 0L, 0L)
        book.onStatus(true, 7L, "done", "", false, "content://tree/document/x", "3:111")
        val single = book.jobs().first().entries.single()
        assertEquals("content://tree/document/x", single.saved)
        assertEquals("3:111", single.stamp)

        book.onIncoming(8L, "f1", false, "b.txt", "Folders/Trip (2)/sub/b.txt", Category.FOLDERS, 3L, 0L, "g", "Trip (2)", 1L, 3L)
        book.onIncoming(9L, "d0", true, "Trip (2)", "Folders/Trip (2)", Category.FOLDERS, 0L, 0L, "g", "Trip (2)", 1L, 3L)
        book.onStatus(true, 8L, "done", "", false, "content://media/5")
        val folder = book.jobs().first()
        assertEquals("the folder itself has no path in it", listOf("sub/b.txt", ""), folder.entries.map { it.name })
        assertEquals("content://media/5", folder.entries[0].saved)
        assertNull(folder.entries[0].stamp)
        assertNull("a member's own URI is not the folder's", folder.uri)
    }

    @Test
    fun aNewerSaveAtAnOlderRowsPathOrFolderMarksThatRowReplaced() {
        connect()
        val doc = "content://com.android.externalstorage.documents/tree/primary%3ADocs/document/primary%3ADocs%2Fa.pdf"
        book.onIncoming(1L, "ka", false, "a.pdf", "a.pdf", Category.DOCUMENTS, 3L, 0L, "", "", 0L, 0L)
        book.onStatus(true, 1L, "done", "", false, doc, "3:111")
        val older = book.jobs().first()
        // A Download/Synk entry: its ID is never reused, so it replaces nothing.
        book.onIncoming(2L, "kb", false, "a.pdf", "a.pdf", Category.DOCUMENTS, 3L, 0L, "", "", 0L, 0L)
        book.onStatus(true, 2L, "done", "", false, "content://media/external_primary/downloads/7", "")
        assertFalse(older.replaced)
        book.onIncoming(3L, "kc", false, "a.pdf", "a.pdf", Category.DOCUMENTS, 3L, 0L, "", "", 0L, 0L)
        changes.clear()
        book.onStatus(true, 3L, "done", "", false, doc, "3:111")
        assertTrue("the same document saved again", older.replaced)
        assertTrue("and the change is heard, so it is saved", older.id in changes)
        assertFalse(book.jobs().first().replaced)

        // Folders: a new one in the same folder of Download/Synk replaces the old; one in a picked folder does not.
        book.onIncoming(4L, "f1", false, "x", "Folders/Trip/x", Category.FOLDERS, 3L, 0L, "g1", "Trip", 1L, 3L)
        book.onStatus(true, 4L, "done", "", false, "content://media/external_primary/downloads/8", "")
        val trip = book.jobs().first().apply { uri = "content://com.android.externalstorage.documents/document/primary%3ADownload%2FSynk%2FFolders%2FTrip" }
        book.onIncoming(5L, "f2", false, "y", "Folders/Trip/y", Category.FOLDERS, 3L, 0L, "g2", "Trip", 1L, 3L)
        book.onStatus(true, 5L, "done", "", false, "content://com.android.externalstorage.documents/tree/primary%3ADocs/document/primary%3ADocs%2FFolders%2FTrip%2Fy", "3:1")
        assertFalse("another save root", trip.replaced)
        book.onIncoming(6L, "f3", false, "z", "Folders/Trip/z", Category.FOLDERS, 3L, 0L, "g3", "Trip", 1L, 3L)
        book.onStatus(true, 6L, "done", "", false, "content://media/external_primary/downloads/9", "")
        assertTrue(trip.replaced)
    }

    @Test
    fun anAlreadyReceivedAnswerKeepsTheRecordedStamp() {
        connect()
        val doc = "content://com.android.externalstorage.documents/tree/t/document/t%2Fa.pdf"
        book.onIncoming(1L, "ka", false, "a.pdf", "a.pdf", Category.DOCUMENTS, 3L, 0L, "", "", 0L, 0L)
        book.onStatus(true, 1L, "done", "", false, doc, "3:111")
        // Offered again after its result was lost: the engine answers with the same file and no new publish.
        book.onIncoming(2L, "ka", false, "a.pdf", "a.pdf", Category.DOCUMENTS, 3L, 3L, "", "", 0L, 0L)
        book.onStatus(true, 2L, "done", "", false, doc, "")
        val entry = book.jobs().single().entries.single()
        assertEquals(doc, entry.saved)
        assertEquals("3:111", entry.stamp)
        assertFalse("its own file replaces nothing of it", book.jobs().single().replaced)
    }

    @Test
    fun rowsBroughtBackIntoAFullListStayAndOthersMakeRoom() {
        connect()
        repeat(TransferBook.MAX_ROWS) { i ->
            book.addSend("f$i", Category.OTHER, "", listOf(file("f$i")))
            book.onStatus(false, engine.sent.last().transferId, "done", "", true, "")
        }
        val oldest = book.jobs().takeLast(2)
        val removed = book.remove(oldest.map { it.id })
        repeat(2) { i ->
            book.addSend("g$i", Category.OTHER, "", listOf(file("g$i")))
            book.onStatus(false, engine.sent.last().transferId, "done", "", true, "")
        }
        book.putBack(removed)
        assertEquals(TransferBook.MAX_ROWS, book.rows().size)
        assertTrue(book.rows().map { it.id }.containsAll(removed.map { it.id }))
    }

    @Test
    fun aReceivedFolderKeepsItsDirectoryWhileItsFilesAndDirectoriesCome() {
        connect()
        book.onIncoming(9L, "f1", false, "a", "Folders/Trip/a", Category.FOLDERS, 10L, 0L, "g", "Trip", 2L, 30L)
        val folder = book.jobs().first()
        book.onStatus(true, 9L, "done", "", false, "content://media/2")
        assertEquals("a member's own URI is not the folder's", null, folder.uri)
        folder.uri = "content://com.android.externalstorage.documents/document/primary%3ADownload%2FSynk%2FFolders%2FTrip"
        book.onIncoming(10L, "f2", false, "b", "Folders/Trip/b", Category.FOLDERS, 20L, 0L, "g", "Trip", 2L, 30L)
        book.onIncoming(11L, "d1", true, "empty", "Folders/Trip/empty", Category.FOLDERS, 0L, 0L, "g", "Trip", 2L, 30L)
        book.onStatus(true, 11L, "done", "", false, "")
        book.onStatus(true, 10L, "done", "", false, "content://media/3")
        assertEquals(TransferState.DONE, folder.state)
        assertEquals("content://com.android.externalstorage.documents/document/primary%3ADownload%2FSynk%2FFolders%2FTrip", folder.uri)
    }

    @Test
    fun rowsTrimmedPastTheLimitAreHandedBackToLetGoOfWhatTheyHeld() {
        connect()
        repeat(TransferBook.MAX_ROWS) { i ->
            book.addSend("f$i", Category.OTHER, "", listOf(file("f$i")))
            book.onStatus(false, engine.sent.last().transferId, "done", "", true, "")
        }
        val oldest = book.jobs().last().id
        assertTrue(dropped.isEmpty())
        book.addSend("newest", Category.OTHER, "", listOf(file("newest")))
        assertEquals(listOf(oldest), dropped)
    }

    @Test
    fun anOfflineAskSurvivesARestartAndGoesOutOnceConnected() {
        connect()
        book.onIncoming(7L, "fk", false, "v.mp4", "v.mp4", Category.VIDEOS, 64L, 0L, "", "", 0L, 0L)
        val id = book.rows().first().id
        book.act(id, TransferAction.PAUSE)
        engine.connected = false
        book.onDisconnected()
        book.act(id, TransferAction.RESUME)
        val text = JobStore.encode(book.jobs(), book.nextRowNumber())

        val engine2 = FakeEngine()
        val again = TransferBook(engine2, { now }, 1L, {}, {})
        val (jobs, next) = JobStore.decode(text)
        again.restore(jobs, next)
        assertEquals(TransferState.QUEUED, again.rows().single().state)
        assertEquals("Waiting for your PC", again.rows().single().reason)
        engine2.connected = true
        again.onConnected("Desk")
        assertEquals(listOf("resume fk group=false"), engine2.asks)
        assertEquals(TransferBook.ASKED, again.rows().single().reason)
    }

    @Test
    fun aFolderWhoseFilesAreRefusedFailsOnceWhenTheLastIsInAndCountsAllItsFiles() {
        connect()
        val states = ArrayList<TransferState>()
        book.onIncoming(1L, "a", false, "a", "Folders/F/a", Category.FOLDERS, 10L, 0L, "g", "F", 3L, 30L)
        val id = book.rows().first().id
        book.onStatus(true, 1L, "failed", "Phone storage is full", false, "")
        states += row(id).state
        book.onIncoming(2L, "b", false, "b", "Folders/F/b", Category.FOLDERS, 10L, 0L, "g", "F", 3L, 30L)
        book.onStatus(true, 2L, "done", "", false, "content://media/2")
        states += row(id).state
        book.onIncoming(3L, "c", false, "c", "Folders/F/c", Category.FOLDERS, 10L, 0L, "g", "F", 3L, 30L)
        states += row(id).state
        book.onStatus(true, 3L, "failed", "Phone storage is full", false, "")
        states += row(id).state
        assertEquals(listOf(TransferState.ACTIVE, TransferState.ACTIVE, TransferState.ACTIVE, TransferState.FAILED), states)
        assertEquals("2 of 3 failed: Phone storage is full", row(id).reason)

        // Its directories come after its files: they leave the finished row as it is.
        book.onIncoming(4L, "d", true, "", "Folders/F", Category.FOLDERS, 0L, 0L, "g", "F", 3L, 30L)
        assertEquals(TransferState.FAILED, row(id).state)
        book.onStatus(true, 4L, "done", "", false, "")
        assertEquals(TransferState.FAILED, row(id).state)
        assertEquals("2 of 3 failed: Phone storage is full", row(id).reason)
    }

    @Test
    fun anIncomingFolderBetweenTwoFilesFailsWhenTheLinkDrops() {
        connect()
        book.onIncoming(1L, "a", false, "a", "Folders/F/a", Category.FOLDERS, 10L, 0L, "g", "F", 2L, 20L)
        val id = book.rows().first().id
        book.onStatus(true, 1L, "done", "", false, "content://media/1")
        assertEquals(TransferState.ACTIVE, row(id).state)
        engine.connected = false
        book.onDisconnected()
        assertEquals(TransferState.FAILED, row(id).state)
        assertEquals("Disconnected", row(id).reason)

        // And one whose open file the drop failed, too, though more were to come.
        connect()
        book.onIncoming(2L, "x", false, "x", "Folders/G/x", Category.FOLDERS, 10L, 0L, "h", "G", 2L, 20L)
        val other = book.rows().first().id
        book.onStatus(true, 2L, "failed", "disconnected", false, "")
        assertEquals(TransferState.FAILED, row(other).state)
    }

    @Test
    fun transfersCountAsActiveOnlyWhileTheyRunSoTheLocksFollowThem() {
        connect()
        assertFalse(book.hasActive())
        val job = book.addSend("a", Category.OTHER, "", listOf(file("a")))
        book.onStatus(false, 100L, "active", "", false, "")
        assertTrue(book.hasActive())
        book.onStatus(false, 100L, "done", "", true, "")
        assertFalse(book.hasActive())
        book.onIncoming(7L, "fk", false, "x", "x", Category.OTHER, 9L, 0L, "", "", 0L, 0L)
        assertTrue("receiving counts too", book.hasActive())
        book.act(book.rows().first().id, TransferAction.PAUSE)
        assertFalse(book.hasActive())
        assertEquals(TransferState.DONE, row(job.id).state)
    }

    @Test
    fun aFolderRowShowsTheSpeedOfTheWholeFolderNotOfItsLatestFile() {
        connect()
        book.onIncoming(1L, "a", false, "a", "Folders/F/a", Category.FOLDERS, 10_000L, 0L, "g", "F", 2L, 20_000L)
        val id = book.rows().first().id
        book.onProgress(true, 1L, 0L, 999_999L)
        now += 1_000
        book.onProgress(true, 1L, 2_000L, 999_999L)
        assertEquals(2_000L, row(id).bytesPerSec)
    }

    @Test
    fun whenTheEngineStopsReceivingFailsAndSendingWaits() {
        connect()
        val send = book.addSend("a", Category.OTHER, "", listOf(file("a")))
        book.onStatus(false, 100L, "active", "", false, "")
        book.onIncoming(7L, "fk", false, "x", "x", Category.OTHER, 9L, 0L, "", "", 0L, 0L)
        val receive = book.rows().first().id
        book.onEngineStopped()
        assertEquals(TransferState.QUEUED, row(send.id).state)
        assertEquals(TransferState.FAILED, row(receive).state)
        assertEquals(TransferBook.INTERRUPTED, row(receive).reason)
        assertNull("its events never come", book.onStatus(true, 7L, "done", "", false, ""))
    }

    @Test
    fun aFolderOfTwentyThousandFilesCostsTheSameForEachEvent() {
        connect()
        val files = 20_000
        val started = System.nanoTime()
        for (i in 1..files) {
            val id = i.toLong()
            book.onIncoming(id, "k$i", false, "f$i", "Folders/Big/f$i", Category.FOLDERS, 100L, 0L, "g", "Big", files.toLong(), 100L * files)
            book.onProgress(true, id, 50L, 0L)
            book.view(book.jobs().first())
            book.onStatus(true, id, "done", "", false, "content://media/$i")
            book.view(book.jobs().first())
        }
        val tookMs = (System.nanoTime() - started) / 1_000_000
        assertEquals(TransferState.DONE, book.rows().single().state)
        assertEquals(100L * files, book.rows().single().doneBytes)
        // Work per event that grows with the folder took over 5 s here; linear work takes well under 1 s.
        assertTrue("took $tookMs ms", tookMs < 1_000)
    }

    @Test
    fun aFileOfferedAgainAfterALostResultKeepsItsOneDoneRow() {
        connect()
        book.onIncoming(7L, "fk", false, "v.mp4", "v.mp4", Category.VIDEOS, 64L, 0L, "", "", 0L, 0L)
        val id = book.rows().first().id
        book.onStatus(true, 7L, "done", "", false, "content://media/1")
        val finishedAt = row(id).finishedAt

        // The engine answers it as already received: all its bytes held, then done.
        now += 60_000
        book.onIncoming(8L, "fk", false, "v.mp4", "v.mp4", Category.VIDEOS, 64L, 64L, "", "", 0L, 0L)
        assertEquals(TransferState.DONE, row(id).state)
        book.onStatus(true, 8L, "done", "", false, "content://media/1")
        assertEquals(listOf(id), book.rows().map { it.id })
        assertEquals(TransferState.DONE, row(id).state)
        assertEquals(finishedAt, row(id).finishedAt)
        assertEquals(64L, row(id).doneBytes)

        // A member of a finished folder, likewise.
        book.onIncoming(9L, "a", false, "a", "Folders/F/a", Category.FOLDERS, 10L, 0L, "g", "F", 1L, 10L)
        val folder = book.rows().first().id
        book.onStatus(true, 9L, "done", "", false, "content://media/2")
        book.onIncoming(10L, "a", false, "a", "Folders/F/a", Category.FOLDERS, 10L, 10L, "g", "F", 1L, 10L)
        assertEquals(TransferState.DONE, row(folder).state)
        book.onStatus(true, 10L, "done", "", false, "content://media/2")
        assertEquals(TransferState.DONE, row(folder).state)
        assertEquals(2, book.rows().size)
    }

    @Test
    fun ac11FinishingAFolderGroupRunsFinishGroupOffMainThreadAndUpdatesUiOnCompletion() {
        val mainThread = Thread.currentThread()

        // Positive control: a synchronous TransferEngine runs finishGroup on the caller thread.
        val syncThread = AtomicReference<Thread>()
        val syncBook = TransferBook(
            engine = object : TransferEngine by FakeEngine() {
                override fun finishGroup(groupKey: String) {
                    syncThread.set(Thread.currentThread())
                }
            },
            nowMs = { now },
            firstTransferId = 1L,
            onChange = {},
            onWaiting = {},
        )
        syncBook.onConnected("Desk")
        syncBook.onIncoming(1L, "k1", false, "a", "Folders/Sync/a", Category.FOLDERS, 10L, 0L, "g-sync", "Sync", 1L, 10L)
        syncBook.onStatus(true, 1L, "done", "", false, "content://media/1")
        assertSame("positive control must observe caller thread", mainThread, syncThread.get())

        val diskStarted = CountDownLatch(1)
        val allowDiskFinish = CountDownLatch(1)
        val mainPosted = CountDownLatch(1)
        val diskThread = AtomicReference<Thread>()
        val finishedKeys = ConcurrentLinkedQueue<String>()
        val mainQueue = ConcurrentLinkedQueue<Runnable>()
        val uiUpdated = ArrayList<String>()

        val slowDiskEngine = object : TransferEngine by FakeEngine() {
            override fun finishGroup(groupKey: String) {
                diskThread.set(Thread.currentThread())
                finishedKeys += groupKey
                diskStarted.countDown()
                check(allowDiskFinish.await(5, TimeUnit.SECONDS)) { "timed out waiting for test latch" }
            }
        }
        val asyncEngine = SynkTransferHub.AsyncFinishEngine(
            delegate = slowDiskEngine,
            onMain = { task ->
                mainQueue.add(task)
                mainPosted.countDown()
            },
            onGroupFinished = { key -> uiUpdated += key },
        )
        val asyncBook = TransferBook(asyncEngine, { now }, 1L, {}, {})
        asyncBook.onConnected("Desk")
        asyncBook.onIncoming(2L, "k2", false, "b", "Folders/Async/b", Category.FOLDERS, 10L, 0L, "g-done", "Async", 1L, 10L)

        // Main thread returns immediately while disk fsync is still blocked.
        asyncBook.onStatus(true, 2L, "done", "", false, "content://media/2")
        assertTrue("finishGroup must start on background thread", diskStarted.await(5, TimeUnit.SECONDS))
        assertNotSame("finishGroup must not run on the main thread", mainThread, diskThread.get())
        assertTrue("UI completion callback must wait until disk finishes", uiUpdated.isEmpty())

        allowDiskFinish.countDown()
        assertTrue("UI update must be posted on completion", mainPosted.await(5, TimeUnit.SECONDS))
        while (true) {
            val task = mainQueue.poll() ?: break
            task.run()
        }
        assertEquals(listOf("g-done"), finishedKeys.toList())
        assertEquals(listOf("g-done"), uiUpdated)

        // Cancelling an incoming folder also runs finishGroup off the main thread.
        val cancelStarted = CountDownLatch(1)
        val cancelMainPosted = CountDownLatch(1)
        val cancelThread = AtomicReference<Thread>()
        val cancelEngine = SynkTransferHub.AsyncFinishEngine(
            delegate = object : TransferEngine by FakeEngine() {
                override fun finishGroup(groupKey: String) {
                    cancelThread.set(Thread.currentThread())
                    finishedKeys += groupKey
                    cancelStarted.countDown()
                }
            },
            onMain = { task ->
                mainQueue.add(task)
                cancelMainPosted.countDown()
            },
            onGroupFinished = { key -> uiUpdated += key },
        )
        val cancelBook = TransferBook(cancelEngine, { now }, 1L, {}, {})
        cancelBook.onConnected("Desk")
        cancelBook.onIncoming(3L, "k3", false, "c", "Folders/Cancel/c", Category.FOLDERS, 10L, 0L, "g-cancel", "Cancel", 2L, 20L)
        val cancelRowId = cancelBook.rows().single().id
        cancelBook.act(cancelRowId, TransferAction.CANCEL)
        assertTrue(cancelStarted.await(5, TimeUnit.SECONDS))
        assertNotSame("cancelled finishGroup must not run on main thread", mainThread, cancelThread.get())
        assertTrue(cancelMainPosted.await(5, TimeUnit.SECONDS))
        while (true) {
            val task = mainQueue.poll() ?: break
            task.run()
        }
        assertEquals(listOf("g-done", "g-cancel"), finishedKeys.toList())
        assertEquals(listOf("g-done", "g-cancel"), uiUpdated)
    }

    @Test
    fun ac19AFolderFinishIsNotQueuedBehindALongWalkOnTheHubsIoThread() {
        val io = Executors.newSingleThreadExecutor()
        val walkRunning = CountDownLatch(1)
        val endWalk = CountDownLatch(1)
        try {
            // A long folder walk holds the hub's io thread.
            io.execute {
                walkRunning.countDown()
                endWalk.await(10, TimeUnit.SECONDS)
            }
            assertTrue(walkRunning.await(5, TimeUnit.SECONDS))

            val finished = CountDownLatch(1)
            val engine = SynkTransferHub.AsyncFinishEngine(
                delegate = object : TransferEngine by FakeEngine() {
                    override fun finishGroup(groupKey: String) = finished.countDown()
                },
                onMain = { it.run() },
                onGroupFinished = {},
            )
            engine.finishGroup("g-1")
            assertTrue("the folder's finish waited for the walk on io", finished.await(2, TimeUnit.SECONDS))
        } finally {
            endWalk.countDown()
            io.shutdownNow()
        }
    }
}
