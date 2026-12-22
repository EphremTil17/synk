package aa.synk.files

/** What the book needs from the native engine. */
interface TransferEngine {
    /** Queue one file or directory; false when not connected. */
    fun send(item: SendItem): Boolean

    fun stop(transferId: Long, incoming: Boolean, keep: Boolean)

    fun stopGroup(groupKey: String, incoming: Boolean, keep: Boolean)

    /**
     * Ask the PC, the sender of an incoming row, to `resume`, `retry` or `cancel` the file [key] (the
     * folder [key] when [wholeGroup]); a cancel deletes what this phone kept at once. False when
     * not connected.
     */
    fun ask(key: String, wholeGroup: Boolean, action: String): Boolean

    /** Tell the PC this phone no longer has the file or folder [key] it asked about. */
    fun unavailable(key: String, wholeGroup: Boolean, reason: String)

    /**
     * The incoming folder [groupKey] is done or cancelled: its name is free for a new folder, and
     * its directories arriving late still land in it.
     */
    fun finishGroup(groupKey: String)
}

/** One file or directory as the engine sends it. Group fields are empty or 0 for a single file. */
data class SendItem(
    val transferId: Long,
    val directory: Boolean,
    /** A single image shared to Synk from another app: the PC also puts it on its clipboard. */
    val toClipboard: Boolean,
    val fileKey: String,
    val name: String,
    val uri: String,
    val size: Long,
    val mtimeMs: Long,
    val groupKey: String,
    val groupFolder: String,
    val groupFiles: Long,
    val groupBytes: Long,
)

/** One file or directory of a job; once in a job it changes only through [Job.update]. */
class Entry(
    /** The file name, or for a folder member its `/`-separated path inside the folder. */
    val name: String,
    /** Where an outgoing file is read from; empty for incoming ones. */
    val uri: String,
    val size: Long,
    val mtimeMs: Long,
    val directory: Boolean,
    /** The same for every attempt, so a retry resumes. */
    val fileKey: String,
    /** Readable only while this process lives (a share whose grant could not be kept). */
    val transient: Boolean = false,
    /** A single image shared to Synk from another app: every attempt asks the PC to also put it on its clipboard. */
    val toClipboard: Boolean = false,
) {
    var done = false
    var failed: String? = null

    /** Where an incoming file was saved once done: its own URI, which deleting goes by. */
    var saved: String? = null

    /** A picked folder's saved document as it was then, "size:last modified"; null otherwise. */
    var stamp: String? = null

    /** Verified bytes; the size once done. */
    var progress = 0L

    /** The engine's id while in flight, else 0. Not saved. */
    var transferId = 0L
}

/**
 * One row: a single file, or a folder with all its files. It keeps running tallies of its
 * entries, so an event about one file costs the same for a folder of 10,000 as for one file.
 */
class Job(
    val id: String,
    val outgoing: Boolean,
    var name: String,
    var category: Category,
    /** The folder transfer's key; empty for a single file. */
    val groupKey: String,
    var files: Int,
    var totalBytes: Long,
    var peer: String,
    val startedAt: Long,
) {
    private val list = ArrayList<Entry>()
    private val byKey = HashMap<String, Entry>()

    val entries: List<Entry> get() = list

    private var doneSum = 0L

    /** Files (not directories) done, and failed. */
    internal var filesDone = 0
        private set
    internal var filesFailed = 0
        private set

    /** Entries failed; neither done nor failed; handed to the engine and not ended yet. */
    internal var failedCount = 0
        private set
    internal var waitingCount = 0
        private set
    internal var flyingCount = 0
        private set

    var state = TransferState.QUEUED
    var reason: String? = null

    /** Where a received file was saved; for a folder, its directory's document (set by the hub). */
    var uri: String? = null

    /** Shown when there is no [reason], such as where a received file ended up instead. */
    var note: String? = null

    /** A received row's directory under the save root ("Pictures", "Folders/Trip"); empty for the root. */
    var place: String = ""

    /** Where a received row was saved, as people read it; set once done. */
    var location: String? = null

    /** The picked folder a folder send reads from (its grant is released with the row); else empty. */
    var source: String = ""
    var finishedAt: Long? = null

    internal var bytesPerSec = 0L
    internal val meter = RateMeter()

    /** An incoming row's request for the PC, waiting for a connection (saved); null when none. */
    var pendingAsk: String? = null

    /**
     * A newer save took a received row's place (its picked folder document, whose ID is its path,
     * or its folder): what is there now is not this row's, and deleting never touches it (saved).
     */
    var replaced = false

    val folder: Boolean get() = groupKey.isNotEmpty()

    val finished: Boolean
        get() = state == TransferState.DONE || state == TransferState.FAILED || state == TransferState.CANCELLED

    fun add(entry: Entry) {
        list.add(entry)
        byKey[entry.fileKey] = entry
        tally(entry, 1)
    }

    fun entry(fileKey: String): Entry? = byKey[fileKey]

    /** Change [entry], one of this job's, keeping the tallies right. */
    fun update(entry: Entry, change: Entry.() -> Unit) {
        tally(entry, -1)
        entry.change()
        tally(entry, 1)
    }

    fun doneBytes(): Long = doneSum

    internal fun inFlight(): List<Entry> = list.filter { it.transferId != 0L }

    private fun tally(entry: Entry, sign: Int) {
        if (!entry.directory) {
            doneSum += sign * if (entry.done) entry.size else entry.progress
            if (entry.done) filesDone += sign
            if (entry.failed != null) filesFailed += sign
        }
        if (entry.failed != null) failedCount += sign
        if (!entry.done && entry.failed == null) waitingCount += sign
        if (entry.transferId != 0L) flyingCount += sign
    }
}

/** A row as the Files tab shows it; [TransferRow] with the URI as text. */
data class RowView(
    val id: String,
    val outgoing: Boolean,
    val name: String,
    val category: Category,
    val files: Int,
    val totalBytes: Long,
    val doneBytes: Long,
    val bytesPerSec: Long,
    val etaSecs: Long?,
    val state: TransferState,
    val reason: String?,
    val uri: String?,
    val location: String?,
    val peer: String,
    val startedAt: Long,
    val finishedAt: Long?,
)

/**
 * Every transfer in both directions, newest first, and what they need from the engine: sends wait
 * (without expiring) until a PC is connected, go out in the order they were added, come back to
 * the queue when the link drops and resume when it returns. Engine events update the rows; the
 * user's actions become engine calls.
 *
 * Main thread only. [nowMs] is the wall clock in milliseconds; [onChange] hears every changed row,
 * or null when rows were removed; [onWaiting] is called when a send waits for a connection;
 * [onDropped] hears the rows that left the list (removed, cleared, or the oldest beyond
 * [MAX_ROWS]), so what they held can be let go.
 */
class TransferBook(
    private val engine: TransferEngine,
    private val nowMs: () -> Long,
    firstTransferId: Long,
    private val onChange: (Job?) -> Unit,
    private val onWaiting: () -> Unit,
    private val onDropped: (List<Job>) -> Unit = {},
) {
    private val jobs = ArrayList<Job>()
    private val inFlight = HashMap<Pair<Boolean, Long>, Pair<Job, Entry>>()

    // Transfers this phone paused, until the engine reports them ended: the engine's last
    // progress, with the bytes that really went, still counts.
    private val pausing = HashMap<Pair<Boolean, Long>, Pair<Job, Entry>>()
    private var nextTransferId = firstTransferId
    private var nextRow = 1L

    /** The connected PC, or null. */
    var peer: String? = null
        private set

    /** The PC to wait for when none is connected. */
    var lastPeer: String = "your PC"

    fun jobs(): List<Job> = jobs

    fun job(id: String): Job? = jobs.firstOrNull { it.id == id }

    /** The next row number, saved with the jobs so ids stay unique. */
    fun nextRowNumber(): Long = nextRow

    /**
     * Take back saved jobs after a restart. A send whose share could only be read by the process
     * that received it fails, paused or not; other sends that were under way wait again, and so
     * does a request for the PC; receiving that was under way failed (the PC sends it again).
     */
    fun restore(saved: List<Job>, nextRowNumber: Long) {
        jobs.clear()
        jobs.addAll(saved)
        nextRow = maxOf(nextRow, nextRowNumber)
        for (job in jobs) {
            if (job.state == TransferState.DONE || job.state == TransferState.CANCELLED) continue
            when {
                job.outgoing && job.entries.any { it.transient && !it.done } ->
                    if (job.state == TransferState.FAILED) job.reason = SHARE_GONE else fail(job, SHARE_GONE)
                job.state == TransferState.PAUSED || job.state == TransferState.FAILED -> Unit
                job.outgoing || job.pendingAsk != null -> wait(job)
                else -> fail(job, INTERRUPTED)
            }
        }
    }

    fun rows(): List<RowView> = jobs.map(::view)

    fun hasActive(): Boolean = jobs.any { it.state == TransferState.ACTIVE }

    /** Whether a send or an ask to the PC waits for a connection ([onConnected] sends it). */
    fun hasWaiting(): Boolean = jobs.any { if (it.outgoing) it.state == TransferState.QUEUED else it.pendingAsk != null }

    /**
     * Whether [job] no longer needs what it reads from: a send that is done, or whose shared file
     * is gone. Its grant, held share and cached copy can be let go. A cancelled send keeps them,
     * so it can be retried; they go with its row.
     */
    fun released(job: Job): Boolean = job.outgoing && (job.state == TransferState.DONE || job.reason == SHARE_GONE)

    fun view(job: Job): RowView {
        val done = job.doneBytes()
        val active = job.state == TransferState.ACTIVE
        val rate = if (active) job.bytesPerSec else 0L
        return RowView(
            id = job.id,
            outgoing = job.outgoing,
            name = job.name,
            category = job.category,
            files = job.files,
            totalBytes = job.totalBytes,
            doneBytes = done,
            bytesPerSec = rate,
            etaSecs = if (rate > 0) (job.totalBytes - done).coerceAtLeast(0L).let { (it + rate - 1) / rate } else null,
            state = job.state,
            reason = job.reason ?: job.note,
            uri = job.uri,
            location = job.location,
            peer = job.peer,
            startedAt = job.startedAt,
            finishedAt = job.finishedAt,
        )
    }

    /**
     * Add a send of one file, or of a folder read from [source] when [groupKey] is set, and start
     * it when connected.
     */
    fun addSend(name: String, category: Category, groupKey: String, entries: List<Entry>, source: String = ""): Job {
        val job = Job(
            id = newRowId(),
            outgoing = true,
            name = name,
            category = category,
            groupKey = groupKey,
            files = entries.count { !it.directory },
            totalBytes = entries.filter { !it.directory }.sumOf { it.size },
            peer = peer ?: lastPeer,
            startedAt = nowMs() / 1000,
        )
        entries.forEach(job::add)
        job.source = source
        jobs.add(0, job)
        trim()
        wait(job)
        onChange(job)
        if (peer != null) submit(job) else onWaiting()
        return job
    }

    fun onConnected(name: String) {
        peer = name
        lastPeer = name
        jobs.asReversed()
            .filter { it.outgoing && it.state == TransferState.QUEUED }
            .forEach { job ->
                job.peer = name
                job.reason = null
                onChange(job)
                submit(job)
            }
        jobs.filter { !it.outgoing && it.pendingAsk != null }.forEach { job ->
            val action = job.pendingAsk ?: return@forEach
            if (engine.ask(askKey(job), job.folder, action)) {
                job.pendingAsk = null
                if (job.state == TransferState.QUEUED) job.reason = ASKED
                onChange(job)
            }
        }
    }

    /**
     * The PC, receiving, asks about something this phone sends: send it again for `resume` or
     * `retry`, end it for `cancel` (the engine already stopped what it held), or answer that it is
     * not here any more.
     */
    fun onAsked(key: String, wholeGroup: Boolean, action: String) {
        val job = jobs.firstOrNull { job ->
            job.outgoing && if (wholeGroup) job.groupKey == key else job.entry(key) != null
        }
        val gone = when {
            job == null -> GONE
            action != "cancel" && job.reason == SHARE_GONE -> SHARE_GONE
            action != "cancel" && job.state == TransferState.DONE -> ALREADY_SENT
            else -> null
        }
        if (job == null || gone != null) {
            engine.unavailable(key, wholeGroup, gone ?: GONE)
            return
        }
        if (action == "cancel") {
            job.inFlight().forEach { forget(job, true, it) }
            job.state = TransferState.CANCELLED
            job.reason = CANCELLED_ON_PC
            job.bytesPerSec = 0L
            job.finishedAt = nowMs() / 1000
        } else if (job.inFlight().isEmpty()) {
            restart(job)
        }
        onChange(job)
    }

    /** The PC could not do what this phone asked about an incoming row, and says why. */
    fun onUnavailable(key: String, wholeGroup: Boolean, reason: String) {
        val job = jobs.firstOrNull { job ->
            !job.outgoing && if (wholeGroup) job.groupKey == key else !job.folder && job.entry(key) != null
        } ?: return
        if (job.state != TransferState.CANCELLED) fail(job, describe(reason))
        onChange(job)
    }

    /**
     * The link is gone: what was being sent waits for it to return, and an incoming folder with
     * nothing open (between two files) fails, as its open files do when the engine reports them.
     */
    fun onDisconnected() {
        peer = null
        pausing.clear()
        requeueAll()
        for (job in jobs.filter { !it.outgoing && it.state == TransferState.ACTIVE && it.flyingCount == 0 }) {
            settle(job)
            onChange(job)
        }
    }

    /** The engine stopped (the service ended): its events for what was in flight never come. */
    fun onEngineStopped() {
        peer = null
        pausing.clear()
        requeueAll()
        for (job in jobs.filter { !it.outgoing && it.state == TransferState.ACTIVE }) {
            for (entry in job.inFlight()) forget(job, false, entry)
            fail(job, INTERRUPTED)
            onChange(job)
        }
    }

    private fun requeueAll() {
        for (job in jobs.filter { it.outgoing && (it.state == TransferState.ACTIVE || it.state == TransferState.QUEUED) }) {
            for (entry in job.inFlight()) forget(job, true, entry)
            wait(job)
            onChange(job)
        }
    }

    /**
     * The PC offered a file or directory (accepted, or refused with a status next). A directory
     * arriving after a folder's files ended (directories come after their contents) leaves the
     * finished row as it is, and so does a file the engine answers as already received (offered
     * again after its result was lost; it comes with all its bytes held): one row, no second
     * "Received".
     */
    fun onIncoming(
        transferId: Long,
        fileKey: String,
        directory: Boolean,
        name: String,
        path: String,
        category: Category,
        size: Long,
        resumableBytes: Long,
        groupKey: String,
        groupFolder: String,
        groupFiles: Long,
        groupBytes: Long,
    ) {
        val received = !directory && resumableBytes == size
        val job = jobs.firstOrNull { job ->
            !job.outgoing && !(job.state == TransferState.DONE && !job.folder && !received) &&
                if (groupKey.isNotEmpty()) job.groupKey == groupKey else !job.folder && job.entry(fileKey) != null
        } ?: Job(
            id = newRowId(),
            outgoing = false,
            name = if (groupKey.isEmpty()) name else groupFolder,
            category = if (groupKey.isEmpty()) category else Category.FOLDERS,
            groupKey = groupKey,
            files = if (groupKey.isEmpty()) 1 else groupFiles.toInt(),
            totalBytes = if (groupKey.isEmpty()) size else groupBytes,
            peer = peer ?: lastPeer,
            startedAt = nowMs() / 1000,
        ).also {
            jobs.add(0, it)
            trim()
        }
        // A folder member keeps its path inside the folder, so deleting knows its directories.
        val entryName = if (groupKey.isEmpty()) name else path.removePrefix("Folders/$groupFolder").removePrefix("/")
        val entry = job.entry(fileKey) ?: Entry(entryName, "", size, 0L, directory, fileKey).also(job::add)
        job.update(entry) {
            done = false
            failed = null
            progress = resumableBytes
            this.transferId = transferId
        }
        inFlight[false to transferId] = job to entry
        if (job.finished && (directory || (received && job.state == TransferState.DONE))) return
        job.place = if (job.folder) "Folders/$groupFolder" else path.substringBeforeLast('/', "")
        job.state = TransferState.ACTIVE
        job.reason = null
        job.note = null
        job.finishedAt = null
        // A folder's directory stays where it is while its files come.
        if (!job.folder) job.uri = null
        job.location = null
        onChange(job)
    }

    /** Returns whether the transfer is one of the book's. */
    fun onProgress(incoming: Boolean, transferId: Long, bytes: Long, bytesPerSec: Long): Boolean {
        pausing[!incoming to transferId]?.let { (job, entry) ->
            job.update(entry) { progress = bytes }
            onChange(job)
            return true
        }
        val (job, entry) = inFlight[!incoming to transferId] ?: return false
        job.update(entry) { progress = bytes }
        if (job.state == TransferState.QUEUED) job.state = TransferState.ACTIVE
        if (job.folder) {
            job.meter.update(job.doneBytes(), nowMs())
            job.bytesPerSec = job.meter.bytesPerSec()
        } else {
            job.bytesPerSec = bytesPerSec
        }
        onChange(job)
        return true
    }

    /**
     * A transfer started or ended. [state] is `active`, `paused`, `done`, `failed` or `cancelled`;
     * [uri] is where a received file went, and [stamp] what a picked folder's document was then.
     * Returns its row, or null when it is not the book's.
     */
    fun onStatus(incoming: Boolean, transferId: Long, state: String, reason: String, byPeer: Boolean, uri: String, stamp: String = ""): Job? {
        val key = !incoming to transferId
        // The engine's own report of a pause made here changes nothing more.
        if (pausing.remove(key) != null) return null
        val (job, entry) = inFlight[key] ?: return null
        if (state == "active") {
            if (job.state == TransferState.QUEUED) {
                job.state = TransferState.ACTIVE
                onChange(job)
            }
            return job
        }
        inFlight.remove(key)
        job.update(entry) { this.transferId = 0L }
        when (state) {
            "done" -> {
                job.update(entry) {
                    done = true
                    progress = size
                    if (uri.isNotEmpty()) {
                        // An "already received" answer names the same file with no new stamp: keep the recorded one.
                        if (saved != uri || stamp.isNotEmpty()) this.stamp = stamp.ifEmpty { null }
                        saved = uri
                    }
                }
                if (uri.isNotEmpty() && !job.folder) job.uri = uri
                if (uri.isNotEmpty() && !job.outgoing) supersede(job, uri)
            }
            "failed" -> if (job.outgoing && !byPeer && reason == DISCONNECTED) {
                wait(job)
            } else {
                job.update(entry) { failed = describe(reason) }
            }
            "paused" -> if (byPeer) halt(job, TransferState.PAUSED, PAUSED_ON_PC, keep = true)
            "cancelled" -> if (byPeer) halt(job, TransferState.CANCELLED, CANCELLED_ON_PC, keep = false)
        }
        settle(job, linkDropped = reason == DISCONNECTED)
        onChange(job)
        return job
    }

    fun act(id: String, action: TransferAction) {
        val job = job(id) ?: return
        when (action) {
            TransferAction.PAUSE -> if (job.state == TransferState.ACTIVE || (job.outgoing && job.state == TransferState.QUEUED)) {
                halt(job, TransferState.PAUSED, null, keep = true)
            }
            TransferAction.CANCEL -> when {
                job.outgoing || job.inFlight().isNotEmpty() -> if (!job.finished) halt(job, TransferState.CANCELLED, null, keep = false)
                // Nothing of it is open: ask the PC, which also deletes what this phone kept.
                job.state != TransferState.CANCELLED && job.state != TransferState.DONE -> {
                    askPc(job, "cancel")
                    halt(job, TransferState.CANCELLED, null, keep = false)
                }
            }
            TransferAction.RESUME -> if (job.state == TransferState.PAUSED) {
                if (job.outgoing) restart(job) else askPc(job, "resume")
            }
            TransferAction.RETRY -> if (job.state == TransferState.FAILED || job.state == TransferState.CANCELLED) {
                if (job.outgoing) restart(job) else askPc(job, "retry")
            }
            TransferAction.REMOVE -> {
                remove(listOf(id))
                return
            }
        }
        onChange(job)
    }

    /** Removes done, failed and cancelled rows. */
    fun clearFinished() {
        drop(jobs.filter { it.finished })
    }

    /** Removes the finished rows among [ids] and returns them. */
    fun remove(ids: Collection<String>): List<Job> {
        val wanted = ids.toSet()
        return jobs.filter { it.finished && it.id in wanted }.also(::drop)
    }

    /**
     * Puts rows that left the list (a delete that was undone) back where they were: the list is
     * newest first, and row numbers count up. A full list makes room by dropping other rows.
     */
    fun putBack(back: List<Job>) {
        for (job in back) {
            if (job(job.id) != null) continue
            val number = rowNumber(job.id)
            val at = jobs.indexOfFirst { rowNumber(it.id) < number }
            jobs.add(if (at < 0) jobs.size else at, job)
            onChange(job)
        }
        trim(keep = back.toSet())
    }

    /**
     * [saver] just saved a file at [uri]: a picked folder's document ID is its path, so another
     * single-file row whose file was there now names [saver]'s file, and a folder that lands in
     * another folder row's folder (same save root) was free only because that one was gone.
     * Either is marked [Job.replaced]. Download/Synk entries have IDs never reused, so only a
     * folder can take another's place there.
     */
    private fun supersede(saver: Job, uri: String) {
        for (other in jobs) {
            if (other === saver || other.outgoing || other.replaced) continue
            val took = if (saver.folder) {
                other.folder && other.place == saver.place && SaveStore.sameRoot(other.uri, uri)
            } else {
                !other.folder && (other.uri == uri || other.entries.any { it.saved == uri })
            }
            if (took) {
                other.replaced = true
                onChange(other)
            }
        }
    }

    private fun drop(gone: List<Job>) {
        if (gone.isEmpty()) return
        jobs.removeAll(gone.toSet())
        onChange(null)
        onDropped(gone)
    }

    /** Ask the PC about incoming [job] now, or once connected; it waits for the PC's new offer. */
    private fun askPc(job: Job, action: String) {
        val sent = peer != null && engine.ask(askKey(job), job.folder, action)
        job.pendingAsk = if (sent) null else action
        if (action == "cancel") return
        wait(job)
        if (sent) job.reason = ASKED
    }

    private fun askKey(job: Job): String = if (job.folder) job.groupKey else job.entries.first().fileKey

    private fun restart(job: Job) {
        // Its shared file is gone: only sharing it again can send it.
        if (released(job)) return
        val cancelled = job.state == TransferState.CANCELLED
        for (entry in job.entries) {
            job.update(entry) {
                failed = null
                if (!done && cancelled) progress = 0L
            }
        }
        job.finishedAt = null
        wait(job)
        if (peer != null) submit(job) else onWaiting()
    }

    /** Stop everything in flight for [job] and put it in [state]. */
    private fun halt(job: Job, state: TransferState, reason: String?, keep: Boolean) {
        val flying = job.inFlight()
        if (flying.isNotEmpty()) {
            if (job.folder) {
                engine.stopGroup(job.groupKey, !job.outgoing, keep)
            } else {
                flying.forEach { engine.stop(it.transferId, !job.outgoing, keep) }
            }
            flying.forEach {
                if (keep) pausing[job.outgoing to it.transferId] = job to it
                forget(job, job.outgoing, it)
            }
        }
        job.state = state
        job.reason = reason
        job.bytesPerSec = 0L
        job.meter.reset()
        if (state == TransferState.CANCELLED) {
            job.finishedAt = nowMs() / 1000
            if (!job.outgoing && job.folder) engine.finishGroup(job.groupKey)
        }
    }

    private fun forget(job: Job, outgoing: Boolean, entry: Entry) {
        inFlight.remove(outgoing to entry.transferId)
        job.update(entry) { transferId = 0L }
    }

    /** Hand [job]'s waiting entries to the engine, in order. */
    private fun submit(job: Job) {
        for (entry in job.entries) {
            if (entry.done || entry.failed != null || entry.transferId != 0L) continue
            val id = nextTransferId++
            val item = SendItem(
                transferId = id,
                directory = entry.directory,
                toClipboard = entry.toClipboard,
                fileKey = entry.fileKey,
                name = entry.name,
                uri = entry.uri,
                size = entry.size,
                mtimeMs = entry.mtimeMs,
                groupKey = job.groupKey,
                groupFolder = if (job.folder) job.name else "",
                groupFiles = if (job.folder) job.files.toLong() else 0L,
                groupBytes = if (job.folder) job.totalBytes else 0L,
            )
            job.update(entry) { transferId = id }
            inFlight[true to id] = job to entry
            if (!engine.send(item)) {
                forget(job, true, entry)
                return
            }
        }
        settle(job)
    }

    /**
     * Settle [job]'s state once nothing of it is in flight any more. An incoming folder stays
     * active while more of its files are to come over a live link, also after one was refused,
     * so it fails once, when the last one is in or the link is gone.
     */
    private fun settle(job: Job, linkDropped: Boolean = false) {
        if (job.state == TransferState.PAUSED || job.state == TransferState.CANCELLED) return
        if (job.flyingCount > 0) return
        val missing = !job.outgoing && job.folder && job.filesDone + job.filesFailed < job.files
        when {
            job.waitingCount > 0 && job.outgoing -> wait(job)
            job.waitingCount > 0 -> Unit
            missing && peer != null && !linkDropped -> Unit
            job.failedCount > 0 -> {
                val first = job.entries.first { it.failed != null }.failed
                fail(job, if (job.folder && job.filesFailed > 0) "${job.filesFailed} of ${job.files} failed: $first" else first)
            }
            missing -> fail(job, describe(DISCONNECTED))
            job.state == TransferState.DONE -> Unit
            else -> {
                job.state = TransferState.DONE
                job.reason = null
                job.bytesPerSec = 0L
                job.finishedAt = nowMs() / 1000
                if (!job.outgoing && job.folder) engine.finishGroup(job.groupKey)
            }
        }
    }

    private fun wait(job: Job) {
        job.state = TransferState.QUEUED
        job.reason = if (peer == null) "Waiting for $lastPeer" else null
        job.bytesPerSec = 0L
        job.meter.reset()
    }

    private fun fail(job: Job, reason: String?) {
        job.state = TransferState.FAILED
        job.reason = reason
        job.bytesPerSec = 0L
        job.finishedAt = nowMs() / 1000
    }

    private fun newRowId(): String = "t-${nextRow++}"

    /** Keep at most [MAX_ROWS], dropping the oldest finished rows first, but none of [keep]. */
    private fun trim(keep: Set<Job> = emptySet()) {
        val dropped = ArrayList<Job>()
        while (jobs.size > MAX_ROWS) {
            val oldest = jobs.lastOrNull { it.finished && it !in keep } ?: break
            jobs.remove(oldest)
            dropped += oldest
        }
        if (dropped.isNotEmpty()) onDropped(dropped)
    }

    companion object {
        const val MAX_ROWS = 200
        const val DISCONNECTED = "disconnected"
        const val SHARE_GONE = "The shared file is no longer available. Share it again."
        const val INTERRUPTED = "Interrupted"
        const val PAUSED_ON_PC = "Paused on the PC"
        const val CANCELLED_ON_PC = "Cancelled on the PC"
        const val ASKED = "Asked the PC to send it again"
        const val GONE = "This phone no longer has it"
        const val ALREADY_SENT = "It was already sent"

        /** A row's number: ids count up, newest highest. */
        fun rowNumber(id: String): Long = id.substringAfter('-').toLongOrNull() ?: 0L

        /** A received row's location as people read it: [root] and the row's [place] under it. */
        fun locationOf(root: String, place: String): String = listOf(root, place).filter { it.isNotEmpty() }.joinToString("/")

        /** The engine's reason as the row shows it. */
        fun describe(reason: String): String = when {
            reason == DISCONNECTED -> "Disconnected"
            reason.isBlank() -> "Failed"
            else -> reason.substringAfter("configuration error: ").replaceFirstChar { it.uppercase() }
        }
    }
}
