package aa.synk.ui

import aa.synk.files.Category
import aa.synk.files.DeleteOutcome
import aa.synk.files.DeletePlan
import aa.synk.files.Deleter
import aa.synk.files.Fate
import aa.synk.files.SaveStore
import aa.synk.files.TransferAction
import aa.synk.files.TransferHub
import aa.synk.files.TransferRow
import aa.synk.files.TransferState
import android.content.Intent
import android.net.Uri
import android.os.Handler
import android.os.Looper

/**
 * Debug builds only: a stand-in transfer hub filled with representative rows, so every state of
 * the Files tab can be screenshotted without a PC. Started with
 * `adb shell am start -n aa.wirebird.synk.debug/aa.synk.ui.MainActivity --es synk.demo busy` (or history, long, empty,
 * live; live keeps the running rows moving) and optionally `--es synk.demo.tab settings`.
 */
object Demo {
    private const val EXTRA = "synk.demo"
    private const val EXTRA_TAB = "synk.demo.tab"

    fun hub(intent: Intent): TransferHub? {
        val scenario = intent.getStringExtra(EXTRA) ?: return null
        val now = System.currentTimeMillis() / 1000
        val rows = when (scenario) {
            "empty" -> emptyList()
            "history" -> history(now, 60)
            "long" -> long(now)
            else -> busy(now) + history(now, 6)
        }
        return DemoHub(rows.toMutableList(), ticking = scenario == "live")
    }

    fun tab(intent: Intent): Tab? {
        if (intent.getStringExtra(EXTRA) == null) return null
        return Tab.entries.firstOrNull { it.name.equals(intent.getStringExtra(EXTRA_TAB), ignoreCase = true) } ?: Tab.FILES
    }

    private const val PEER = "Studio PC"
    private const val MB = 1024L * 1024
    private const val GB = 1024 * MB

    private fun row(
        id: String,
        name: String,
        category: Category,
        state: TransferState,
        outgoing: Boolean,
        total: Long,
        done: Long = if (state == TransferState.DONE) total else 0,
        files: Int = 1,
        speed: Long = 0,
        eta: Long? = null,
        reason: String? = null,
        uri: Uri? = null,
        location: String? = null,
        startedAt: Long,
        finishedAt: Long? = null,
    ) = TransferRow(id, outgoing, name, category, files, total, done, speed, eta, state, reason, uri, location, PEER, startedAt, finishedAt)

    // Where the engine puts a received item on the phone: files in Download/Synk itself, folders under Folders/.
    private fun locationOf(name: String, category: Category): String =
        if (category == Category.FOLDERS) "Download/Synk/Folders/$name" else "Download/Synk"

    private fun busy(now: Long): List<TransferRow> = listOf(
        row("a1", "Holiday 2026", Category.FOLDERS, TransferState.ACTIVE, true, 3_435_973_836, 1_288_490_188, 124, 43_620_000, 51, startedAt = now - 40),
        row("a2", "PXL_20261209_181502.mp4", Category.VIDEOS, TransferState.ACTIVE, false, 812 * MB, 233 * MB, speed = 19_190_000, eta = 32, startedAt = now - 15),
        row("a3", "Quarterly report final.pdf", Category.DOCUMENTS, TransferState.QUEUED, true, 9_600_000, reason = "Waiting for $PEER", startedAt = now - 10),
        row("a4", "Voice memo 14.m4a", Category.MUSIC, TransferState.PAUSED, false, 38 * MB, 21 * MB, startedAt = now - 300),
        row("a5", "Backups.zip", Category.COMPRESSED, TransferState.FAILED, false, 2 * GB, 640 * MB, reason = "Phone storage is full", startedAt = now - 900, finishedAt = now - 860),
        row("a6", "Synk-setup-0.3.0.msi", Category.PROGRAMS, TransferState.CANCELLED, false, 14 * MB, 3 * MB, reason = "Cancelled on the PC", startedAt = now - 1200, finishedAt = now - 1190),
        row(
            "a7", "Photos 2024", Category.FOLDERS, TransferState.DONE, false, 1_900 * MB, files = 19,
            uri = Uri.parse("content://com.android.externalstorage.documents/document/primary%3ADownload%2FSynk%2FFolders%2FPhotos%202024"),
            location = locationOf("Photos 2024", Category.FOLDERS),
            startedAt = now - 1500, finishedAt = now - 1400,
        ),
    )

    private val HISTORY = listOf(
        Triple("IMG_2026_%d.jpg", Category.PICTURES, 3 * MB),
        Triple("PXL_2026_%d.mp4", Category.VIDEOS, 40 * MB),
        Triple("Scan_%d.pdf", Category.DOCUMENTS, 77 * MB),
        Triple("Track_%d.flac", Category.MUSIC, 114 * MB),
        Triple("Archive_%d.zip", Category.COMPRESSED, 151 * MB),
        Triple("Notes_%d.obsidian", Category.OTHER, 225 * MB),
    )

    private fun history(now: Long, count: Int): List<TransferRow> = List(count) { i ->
        val (pattern, category, size) = HISTORY[i % HISTORY.size]
        val finished = now - 1800 - i * 1800L
        val name = pattern.format(1200 + i * 7)
        val failed = i % 9 == 5
        val received = i % 2 == 1 && !failed
        row(
            "h$i", name, category,
            if (failed) TransferState.FAILED else TransferState.DONE,
            outgoing = i % 2 == 0, total = size,
            reason = if (failed) "Connection lost" else null,
            uri = if (received) Uri.parse("content://media/external_primary/downloads/${900 + i}") else null,
            location = if (received) locationOf(name, category) else null,
            startedAt = finished - 30, finishedAt = finished,
        )
    }

    private fun long(now: Long): List<TransferRow> = listOf(
        row(
            "l1", "Family holiday photos and videos from the whole summer of 2026, sorted by day", Category.FOLDERS,
            TransferState.ACTIVE, true, 41 * GB, 12 * GB, 12_408, 104_857_600, 17_000, startedAt = now - 60,
        ),
        row(
            "l2",
            "A very long file name that a camera app would never pick but a person might, final (3).mov",
            Category.VIDEOS,
            TransferState.PAUSED,
            false,
            1023 * MB,
            1022 * MB,
            startedAt = now - 90,
        ),
        row(
            "l3", "Installer with an unusually long product name and version 10.24.1023.4096.exe", Category.PROGRAMS,
            TransferState.FAILED, false, 512 * MB,
            reason = "Phone storage is full: free 2.4 GB in Settings > Storage, then retry", startedAt = now - 300, finishedAt = now - 200,
        ),
        row(
            "l4",
            "Quarterly-report-with-a-name-that-has-no-spaces-at-all-anywhere-in-it.xlsx",
            Category.DOCUMENTS,
            TransferState.QUEUED,
            true,
            2_400_000,
            reason = "Waiting for Studio PC with a very long device name",
            startedAt = now - 20,
        ),
    )

    /** Acts on its own rows like the engine would, and with [ticking] moves running rows four times a second while watched. */
    private class DemoHub(private val list: MutableList<TransferRow>, private val ticking: Boolean) : TransferHub {
        private val main = Handler(Looper.getMainLooper())

        // The rows the last delete moved to the Trash, with where they were.
        private var trashed: List<Pair<Int, TransferRow>> = emptyList()
        private val tick = object : Runnable {
            override fun run() {
                list.toList().filter { it.state == TransferState.ACTIVE }.forEach { row ->
                    val done = (row.doneBytes + row.bytesPerSec / 4).coerceAtMost(row.totalBytes)
                    val finished = done == row.totalBytes
                    update(
                        row.copy(
                            doneBytes = done,
                            etaSecs = if (row.bytesPerSec > 0) (row.totalBytes - done) / row.bytesPerSec else null,
                            state = if (finished) TransferState.DONE else row.state,
                            bytesPerSec = if (finished) 0 else row.bytesPerSec,
                            finishedAt = if (finished) System.currentTimeMillis() / 1000 else null,
                            location = if (finished && !row.outgoing) locationOf(row.name, row.category) else null,
                        ),
                    )
                }
                main.postDelayed(this, 250)
            }
        }

        override fun rows(): List<TransferRow> = list.toList()

        override var listener: ((TransferRow?) -> Unit)? = null
            set(value) {
                field = value
                main.removeCallbacks(tick)
                if (ticking && value != null) main.postDelayed(tick, 250)
            }

        // The newest received rows are new.
        override var viewedAt = System.currentTimeMillis() / 1000 - 4_000
            private set

        override fun markViewed() {
            viewedAt = System.currentTimeMillis() / 1000
        }

        override fun sendDocuments(uris: List<Uri>) = Unit

        override fun sendFolder(tree: Uri) = Unit

        override fun act(id: String, action: TransferAction) {
            val row = list.firstOrNull { it.id == id } ?: return
            when (action) {
                TransferAction.PAUSE -> update(row.copy(state = TransferState.PAUSED, bytesPerSec = 0, etaSecs = null))
                TransferAction.RESUME, TransferAction.RETRY ->
                    update(row.copy(state = TransferState.ACTIVE, bytesPerSec = 20 * MB, reason = null, finishedAt = null))
                TransferAction.CANCEL -> update(row.copy(state = TransferState.CANCELLED, bytesPerSec = 0, etaSecs = null))
                TransferAction.REMOVE -> {
                    list.remove(row)
                    listener?.invoke(null)
                }
            }
        }

        override fun remove(ids: Collection<String>) {
            list.removeAll(finished(ids))
            listener?.invoke(null)
        }

        override fun planDelete(ids: Collection<String>): DeletePlan = Deleter.plan(finished(ids).map { it.outgoing to fate(it) })

        override fun delete(ids: Collection<String>, done: (DeleteOutcome) -> Unit) {
            val gone = finished(ids)
            trashed = gone.filter { fate(it) == Fate.TRASH }.map { list.indexOf(it) to it }
            list.removeAll(gone)
            listener?.invoke(null)
            done(DeleteOutcome(trashed.size, gone.count { fate(it) == Fate.ERASE }, emptyList()))
        }

        override fun undoTrash(done: (Boolean) -> Unit) {
            trashed.forEach { (at, row) -> list.add(at.coerceAtMost(list.size), row) }
            trashed = emptyList()
            listener?.invoke(null)
            done(true)
        }

        override fun containingFolder(id: String): Uri? = null

        private fun finished(ids: Collection<String>) = list.filter { it.id in ids && it.state != TransferState.ACTIVE && it.state != TransferState.PAUSED && it.state != TransferState.QUEUED }

        private fun fate(row: TransferRow): Fate {
            val uri = row.uri?.toString()
            return when {
                row.outgoing || row.state != TransferState.DONE || uri == null -> Fate.LIST
                SaveStore.inDownloads(uri) -> Fate.TRASH
                else -> Fate.ERASE
            }
        }

        override var saveTree: Uri? = null

        override var receiveFiles: Boolean = true

        private fun update(row: TransferRow) {
            val i = list.indexOfFirst { it.id == row.id }
            if (i < 0) return
            list[i] = row
            listener?.invoke(row)
        }
    }
}
