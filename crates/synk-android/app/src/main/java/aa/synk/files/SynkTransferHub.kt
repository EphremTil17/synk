package aa.synk.files

import aa.synk.SynkApp
import aa.synk.nativebridge.SynkNative
import aa.synk.service.SynkForegroundService
import aa.synk.service.TransferNotifier
import android.content.Intent
import android.net.Uri
import android.os.Handler
import android.os.Looper
import android.os.ParcelFileDescriptor
import android.provider.DocumentsContract
import android.provider.DocumentsContract.Document
import android.provider.OpenableColumns
import org.json.JSONObject
import java.io.File
import java.io.FileOutputStream
import java.security.SecureRandom
import java.util.concurrent.ConcurrentHashMap
import java.util.concurrent.Executors

/**
 * The transfer list behind the Files tab, the share sheet and the notifications: a [TransferBook]
 * fed by engine events (from the foreground service), saved in app storage, with the Android
 * parts around it: reading picked documents and folders, keeping their grants, the save folder,
 * notifications and the transfer locks.
 *
 * Deleting goes through a [Deleter] on a thread of its own, one delete at a time, judging each
 * row by what it recorded when it saved its files (a newer row's file at the same path is never
 * its). The last delete's trashed rows are kept for an undo, and the directories trashed folders
 * leave are saved: they hold the trashed files until Android empties its Trash after 30 days, and
 * every start removes those left with nothing at all.
 *
 * Grants are kept only while something needs them, because Android keeps at most 512 per app and
 * drops the oldest beyond that: a send's grant, held share and cached copy go once the send is
 * done or its shared file is gone, or its row leaves the list; the Save to folder's grant stays, and an
 * old Save to folder's stays until no partial waiting to resume is in it.
 *
 * Main thread, like [TransferHub]; provider I/O runs on a single background thread.
 */
class SynkTransferHub(private val app: SynkApp) : TransferHub {

    /** A shared item, opened by the share activity while its grant was alive. */
    class Share(val uri: Uri, val name: String, val pfd: ParcelFileDescriptor, val mime: String)

    val store = SaveStore(app.contentResolver)
    private val deleter = Deleter(store)
    private val deletes = Executors.newSingleThreadExecutor()
    private val oneDelete = OneAtATime()

    // The rows a running delete works on, and those of them the PC started sending again since.
    private var deleting: Set<String> = emptySet()
    private val revived: MutableSet<String> = ConcurrentHashMap.newKeySet()

    override var listener: ((TransferRow?) -> Unit)? = null

    private val main = Handler(Looper.getMainLooper())
    private val io = Executors.newSingleThreadExecutor()
    private val random = SecureRandom()
    private val saved = File(app.filesDir, "transfers.txt")
    private val spool = File(app.cacheDir, "shares")
    private val notifier = TransferNotifier(app) { app.relockOnScreenOff }
    private val viewed = Viewed(app.prefs) { System.currentTimeMillis() / 1000 }

    private val book = TransferBook(
        engine = AsyncFinishEngine(NativeEngine, { main.post(it) }, ::onGroupFinished),
        nowMs = System::currentTimeMillis,
        firstTransferId = (random.nextLong() ushr 2).coerceAtLeast(1L),
        onChange = ::changed,
        onWaiting = ::connectForSend,
        onDropped = ::dropped,
    )

    // Rows whose sources were let go in this process.
    private val letGo = HashSet<String>()

    // Old Save to folders, kept until no partial waiting to resume is in them.
    private val retired = app.prefs.getStringSet(PREF_RETIRED_TREES, null).orEmpty().toMutableSet()

    // Download/Synk directories of folders moved to the Trash, still holding trashed files.
    private val trashedDirs = app.prefs.getStringSet(PREF_TRASHED_DIRS, null).orEmpty().toMutableSet()

    // The rows the last delete moved to the Trash, until the next delete or an undo.
    private var lastTrash: Pair<List<Job>, List<Trashed>>? = null

    // Rows changed since the listener last heard, and whether any were removed.
    private val dirty = LinkedHashSet<String>()
    private var removed = false
    private var flushQueued = false
    private var saveQueued = false

    init {
        val (jobs, next) = JobStore.decode(if (saved.exists()) saved.readText() else "")
        book.lastPeer = app.prefs.getString(PREF_LAST_PEER, null) ?: book.lastPeer
        book.restore(jobs, next)
        app.prefs.getString(PREF_SAVE_TREE, null)?.let(Uri::parse)?.let { tree ->
            if (hasGrant(tree, write = true)) store.tree = tree else app.prefs.edit().remove(PREF_SAVE_TREE).apply()
        }
        // Also gives back what an earlier version kept for finished sends.
        book.jobs().filter(book::released).let { done ->
            done.forEach { letGo += it.id }
            release(done)
        }
        // Folders received before folder rows kept their directory: those in Download/Synk are found by place.
        book.jobs().filter { !it.outgoing && it.folder && it.state == TransferState.DONE && it.uri == null }
            .filter { it.location == TransferBook.locationOf(DOWNLOAD_ROOT, it.place) }
            .forEach { it.uri = SaveStore.downloadsDirUri(it.place) }
        if (trashedDirs.isNotEmpty()) {
            val dirs = trashedDirs.toList()
            deletes.execute {
                val gone = deleter.sweep(dirs)
                main.post { forgetTrashedDirs(gone) }
            }
        }
        scheduleSave()
    }

    override fun rows(): List<TransferRow> = book.rows().map(::toRow)

    override val viewedAt: Long get() = viewed.at

    override fun markViewed() {
        viewed.mark()
        notifier.clearResults()
    }

    /** The app lock was turned on: no notification from before may name a file or open one. */
    fun clearNotifications() {
        notifier.clearResults()
        notifier.cancelInProgress()
    }

    override fun sendDocuments(uris: List<Uri>) {
        io.execute {
            val entries = uris.mapNotNull { uri -> prepare(uri, null, null) }
            main.post { entries.forEach { (name, entry) -> addFile(name, entry) } }
        }
    }

    /**
     * Send what the share sheet handed over, asking the PC to also put it on its clipboard when
     * [toClipboard] (see [aa.synk.clipboard.ShareRoute.toClipboard]). Call off the main thread: it
     * reads the providers.
     */
    fun sendShared(shares: List<Share>, toClipboard: Boolean) {
        val entries = shares.mapNotNull { prepare(it.uri, it.name, it.pfd, toClipboard) }
        main.post { entries.forEach { (name, entry) -> addFile(name, entry) } }
    }

    override fun sendFolder(tree: Uri) {
        io.execute {
            takeGrant(tree, write = false)
            val walked = FolderWalk.walk(app.contentResolver, tree)
            main.post {
                if (walked == null) return@post
                val (name, items) = walked
                val entries = FolderWalk.sendOrder(items).map { Entry(it.relPath, it.uri, it.size, it.mtimeMs, it.directory, newKey()) }
                book.addSend(name, Category.FOLDERS, newKey(), entries, source = tree.toString())
            }
        }
    }

    override fun act(id: String, action: TransferAction) = book.act(id, action)

    override fun remove(ids: Collection<String>) {
        book.remove(ids)
    }

    override fun planDelete(ids: Collection<String>): DeletePlan =
        Deleter.plan(ids.mapNotNull(book::job).filter { it.finished }.map { it.outgoing to Deleter.fate(it) })

    override fun delete(ids: Collection<String>, done: (DeleteOutcome) -> Unit) {
        // A delete already running ignores a repeat (a double tap, or the same rows again).
        if (!oneDelete.take()) return
        val owners = savedBy()
        val targets = ids.mapNotNull(book::job).filter { it.finished }.map { job ->
            val number = TransferBook.rowNumber(job.id)
            Deleter.target(job) { uri -> (owners[uri] ?: 0L) > number }
        }
        deleting = targets.map { it.id }.toSet()
        deletes.execute {
            // Whatever happens, the rows stay unless deleted, and the next delete can run.
            var deleted = Deleted(emptyList(), emptyList(), 0, targets.map { it.name }, emptyList(), emptyList(), emptyList())
            try {
                deleted = deleter.delete(targets) { it in revived }
            } finally {
                val result = deleted
                main.post { finishDelete(targets, result, done) }
            }
        }
    }

    private fun finishDelete(targets: List<Target>, deleted: Deleted, done: (DeleteOutcome) -> Unit) {
        // Only rows still finished now: one the PC is sending again keeps its partial (and the
        // engine leaves a file it has open alone too).
        val discards = Deleter.discards(targets, deleted) { book.job(it)?.finished == true }
        val left = book.remove(deleted.left)
        if (deleted.trashed.isNotEmpty()) lastTrash = left.filter { job -> deleted.trashed.any { it.id == job.id } } to deleted.trashed
        val remaining = deleted.trashed.flatMap { it.remaining }
        if (remaining.isNotEmpty()) {
            trashedDirs += remaining
            saveTrashedDirs()
        }
        done(DeleteOutcome(deleted.trashed.size, deleted.erased, deleted.failed, deleted.unavailable, deleted.noAccess, deleted.leftBehind, deleted.older))
        // Off the main thread, and checked once more there: a row the PC resumed after the check
        // above (and paused again since) keeps its partial. The next delete waits for this.
        deletes.execute {
            discards.filter { it.first !in revived }.forEach { (_, key, wholeGroup) -> discardKept(key, wholeGroup) }
            main.post {
                deleting = emptySet()
                revived.clear()
                oneDelete.release()
            }
        }
    }

    override fun undoTrash(done: (Boolean) -> Unit) {
        val (jobs, rows) = lastTrash ?: return
        lastTrash = null
        deletes.execute {
            val untrashed = deleter.untrash(rows)
            main.post {
                val ids = untrashed.back.map { it.id }.toSet()
                book.putBack(jobs.filter { it.id in ids })
                // Their directories hold files again.
                if (untrashed.complete) forgetTrashedDirs(untrashed.back.flatMap { it.remaining })
                done(untrashed.complete)
            }
        }
    }

    // Each saved file's newest row: a picked folder's document ID is its path, so a newer row's
    // file may sit where an older row's was.
    private fun savedBy(): Map<String, Long> {
        val owners = HashMap<String, Long>()
        for (job in book.jobs()) {
            if (job.outgoing) continue
            val number = TransferBook.rowNumber(job.id)
            val saved = job.entries.mapNotNull { it.saved } + listOfNotNull(job.uri.takeIf { !job.folder })
            saved.forEach { owners.merge(it, number, ::maxOf) }
        }
        return owners
    }

    private fun discardKept(key: String, wholeGroup: Boolean) {
        try {
            SynkNative.discardKept(key, wholeGroup)
        } catch (_: LinkageError) {
            // No engine library: nothing was kept by it either.
        }
    }

    override fun containingFolder(id: String): Uri? {
        val job = book.job(id)?.takeIf { !it.outgoing && it.state == TransferState.DONE } ?: return null
        val saved = job.uri ?: return null
        return store.dirUri(saved, if (job.folder) SaveStore.parentOf(job.place) else job.place)?.let(Uri::parse)
    }

    override var saveTree: Uri?
        get() = store.tree
        set(value) {
            val old = store.tree
            if (value == old) return
            if (value != null && !takeGrant(value, write = true)) return
            store.tree = value
            app.prefs.edit().apply { if (value == null) remove(PREF_SAVE_TREE) else putString(PREF_SAVE_TREE, value.toString()) }.apply()
            // Partials already in the old folder are finished there, so its grant waits for them.
            old?.let { retired += it.toString() }
            value?.let { retired -= it.toString() }
            saveRetired()
            releaseRetired()
        }

    override var receiveFiles: Boolean
        get() = app.prefs.getBoolean(PREF_RECEIVE, true)
        set(value) {
            app.prefs.edit().putBoolean(PREF_RECEIVE, value).apply()
            if (app.engineRunning) SynkNative.setFilesReceive(value)
        }

    /** Whether a send or an ask to the PC waits for a connection. */
    val waiting: Boolean get() = book.hasWaiting()

    /** The service saw a session start. */
    fun onConnected(host: String) {
        app.prefs.edit().putString(PREF_LAST_PEER, host).apply()
        book.onConnected(host)
        releaseRetired()
    }

    fun onDisconnected() = book.onDisconnected()

    /** The engine stopped with the service: nothing it had in flight will report back. */
    fun onEngineStopped() {
        book.onEngineStopped()
        notifier.cancelInProgress()
    }

    /** A transfer event from the engine; returns whether it belongs to a row. */
    fun onEngineEvent(event: JSONObject): Boolean = when (event.optString("type")) {
        "IncomingTransfer" -> {
            book.onIncoming(
                transferId = event.optLong("transfer_id"),
                fileKey = event.optString("file_key"),
                directory = event.optBoolean("directory"),
                name = event.optString("name"),
                path = event.optString("path"),
                category = categoryOf(event.optString("category")),
                size = event.optLong("size"),
                resumableBytes = event.optLong("resumable_bytes"),
                groupKey = event.optString("group_key"),
                groupFolder = event.optString("group_folder"),
                groupFiles = event.optLong("group_files"),
                groupBytes = event.optLong("group_bytes"),
            )
            true
        }
        "TransferProgress" -> book.onProgress(
            event.optBoolean("incoming"),
            event.optLong("transfer_id"),
            event.optLong("done"),
            event.optLong("bytes_per_sec"),
        )
        "TransferStatus" -> {
            val uri = event.optString("uri")
            val job = book.onStatus(
                event.optBoolean("incoming"),
                event.optLong("transfer_id"),
                event.optString("state"),
                event.optString("reason"),
                event.optBoolean("by_peer"),
                uri,
                store.takeStamp(uri),
            )
            if (job != null && !job.outgoing) received(job, uri)
            job != null
        }
        "TransferAsked" -> {
            book.onAsked(event.optString("key"), event.optBoolean("whole_group"), event.optString("action"))
            true
        }
        "TransferUnavailable" -> {
            book.onUnavailable(event.optString("key"), event.optBoolean("whole_group"), event.optString("reason"))
            true
        }
        else -> false
    }

    /**
     * Note where a received file went: Download/Synk instead of the picked folder, once done where,
     * and for a folder, the document of its directory in the save root its files went to.
     */
    private fun received(job: Job, uri: String) {
        val fallback = store.isFallback(uri)
        if (fallback && job.note == null) job.note = FALLBACK
        if (job.folder && job.uri == null && uri.isNotEmpty()) job.uri = store.dirUri(uri, job.place)
        // A folder landing where a trashed one was is not swept with it.
        if (job.folder) forgetTrashedDirs(trashedDirs.filter { it == job.place || it.startsWith("${job.place}/") })
        if (job.state == TransferState.DONE && job.location == null) {
            val tree = store.tree?.takeUnless { fallback }
            job.location = TransferBook.locationOf(if (tree == null) DOWNLOAD_ROOT else treeLabel(), job.place)
            // A folder of empty directories only: no file said where it went.
            if (job.folder && job.uri == null) job.uri = if (tree == null) SaveStore.downloadsDirUri(job.place) else store.dirUri(tree.toString(), job.place)
        }
        if (job.finished) releaseRetired()
        changed(job)
    }

    /** The picked folder as people read it ("Documents/Phone"), from its document id. */
    private fun treeLabel(): String {
        val tree = store.tree ?: return DOWNLOAD_ROOT
        return try {
            DocumentsContract.getTreeDocumentId(tree).substringAfter(':').ifEmpty { "Phone storage" }
        } catch (_: IllegalArgumentException) {
            tree.lastPathSegment.orEmpty()
        }
    }

    private fun addFile(name: String, entry: Entry) {
        val category = try {
            categoryOf(SynkNative.categoryOf(name))
        } catch (_: LinkageError) {
            Category.OTHER
        }
        book.addSend(name, category, "", listOf(entry))
    }

    /**
     * Describe one document to send. Its grant is kept when the provider allows it, so a paused
     * or queued send survives a restart; otherwise the open descriptor is held (only this process
     * can read it), or a stream of unknown size is copied into the app's cache first.
     */
    private fun prepare(uri: Uri, knownName: String?, opened: ParcelFileDescriptor?, toClipboard: Boolean = false): Pair<String, Entry>? {
        val resolver = app.contentResolver
        var name = knownName
        var size = -1L
        var mtime = 0L
        try {
            resolver.query(uri, null, null, null, null)?.use { c ->
                if (c.moveToFirst()) {
                    c.getColumnIndex(OpenableColumns.DISPLAY_NAME).takeIf { it >= 0 && !c.isNull(it) }?.let { name = name ?: c.getString(it) }
                    c.getColumnIndex(OpenableColumns.SIZE).takeIf { it >= 0 && !c.isNull(it) }?.let { size = c.getLong(it) }
                    c.getColumnIndex(Document.COLUMN_LAST_MODIFIED).takeIf { it >= 0 && !c.isNull(it) }?.let { mtime = c.getLong(it) }
                }
            }
        } catch (_: Exception) {
            // Name and size then come from the descriptor and the URI.
        }
        val fileName = name ?: uri.lastPathSegment?.substringAfterLast('/') ?: "shared_file"
        if (takeGrant(uri, write = false)) {
            opened?.close()
            val known = if (size >= 0) size else statSize(uri)
            if (known >= 0) return fileName to Entry(fileName, uri.toString(), known, mtime, false, newKey(), toClipboard = toClipboard)
        }
        val pfd = opened ?: try {
            resolver.openFileDescriptor(uri, "r")
        } catch (_: Exception) {
            null
        } ?: return null
        if (pfd.statSize >= 0) {
            // A URI shared again replaces its descriptor; rows sending it read the new one.
            store.held.put(uri.toString(), pfd)?.close()
            return fileName to Entry(fileName, uri.toString(), pfd.statSize, mtime, false, newKey(), transient = true, toClipboard = toClipboard)
        }
        // A pipe: the offer needs the size up front and the sender reads at offsets.
        val copy = File(spool, "${System.nanoTime()}")
        return try {
            spool.mkdirs()
            ParcelFileDescriptor.AutoCloseInputStream(pfd).use { input -> copy.outputStream().use { input.copyTo(it) } }
            fileName to Entry(fileName, copy.path, copy.length(), mtime, false, newKey(), toClipboard = toClipboard)
        } catch (_: Exception) {
            copy.delete()
            null
        }
    }

    private fun statSize(uri: Uri): Long = try {
        app.contentResolver.openFileDescriptor(uri, "r")?.use { it.statSize } ?: -1L
    } catch (_: Exception) {
        -1L
    }

    /**
     * Let go of what [jobs] read from (share descriptors, cached copies and read grants) unless a
     * send still under way reads it too. Never the Save to folder, nor an old one still in use.
     */
    private fun release(jobs: List<Job>) {
        val uris = jobs.filter { it.outgoing }.flatMap { job -> job.entries.map { it.uri } + job.source }.filter { it.isNotEmpty() }.toSet()
        if (uris.isEmpty()) return
        val inUse = book.jobs().filter { it.outgoing && !book.released(it) }.flatMap { job -> job.entries.map { it.uri } + job.source }.toSet()
        val kept = (retired + listOfNotNull(store.tree?.toString())).toSet()
        val granted = app.contentResolver.persistedUriPermissions.associateBy { it.uri.toString() }
        for (uri in uris - inUse - kept) {
            store.held.remove(uri)?.close()
            if (uri.startsWith(spool.path)) File(uri).delete()
            granted[uri]?.let { dropGrant(it.uri, it.isReadPermission, it.isWritePermission) }
        }
    }

    /** Rows that left the list: what they read from can go. */
    private fun dropped(jobs: List<Job>) {
        jobs.forEach { letGo.remove(it.id) }
        release(jobs)
    }

    /**
     * Give back the grants of old Save to folders that no partial waiting to resume is in, and
     * that no send under way reads from, any more.
     */
    private fun releaseRetired() {
        if (retired.isEmpty()) return
        // Only the engine knows its resume records; without it, look again later.
        val kept = try {
            SynkNative.keptPartials()
        } catch (_: LinkageError) {
            null
        } ?: return
        val locations = kept.lines().filter { it.isNotEmpty() }
        val sources = book.jobs().filter { it.outgoing && !book.released(it) }.map { it.source }.toSet()
        val free = retired.filter { tree -> tree !in sources && locations.none { SaveStore.inTree(it, tree) } }
        if (free.isEmpty()) return
        val granted = app.contentResolver.persistedUriPermissions.associateBy { it.uri.toString() }
        for (tree in free) granted[tree]?.let { dropGrant(it.uri, it.isReadPermission, it.isWritePermission) }
        retired -= free.toSet()
        saveRetired()
    }

    private fun saveRetired() {
        app.prefs.edit().putStringSet(PREF_RETIRED_TREES, retired.toSet()).apply()
    }

    private fun forgetTrashedDirs(dirs: Collection<String>) {
        if (dirs.isNotEmpty() && trashedDirs.removeAll(dirs.toSet())) saveTrashedDirs()
    }

    private fun saveTrashedDirs() {
        app.prefs.edit().putStringSet(PREF_TRASHED_DIRS, trashedDirs.toSet()).apply()
    }

    private fun takeGrant(uri: Uri, write: Boolean): Boolean {
        val flags = Intent.FLAG_GRANT_READ_URI_PERMISSION or (if (write) Intent.FLAG_GRANT_WRITE_URI_PERMISSION else 0)
        return try {
            app.contentResolver.takePersistableUriPermission(uri, flags)
            hasGrant(uri, write)
        } catch (_: SecurityException) {
            false
        }
    }

    private fun hasGrant(uri: Uri, write: Boolean): Boolean =
        app.contentResolver.persistedUriPermissions.any { it.uri == uri && it.isReadPermission && (!write || it.isWritePermission) }

    private fun dropGrant(uri: Uri, read: Boolean, write: Boolean) {
        val flags = (if (read) Intent.FLAG_GRANT_READ_URI_PERMISSION else 0) or
            (if (write) Intent.FLAG_GRANT_WRITE_URI_PERMISSION else 0)
        try {
            app.contentResolver.releasePersistableUriPermission(uri, flags)
        } catch (_: SecurityException) {
            // Already gone.
        }
    }

    // Something waits for a PC: connect to the last one now instead of after a backoff.
    private fun connectForSend() {
        if (app.connectedHost == null && app.lastHostIsPaired()) {
            SynkForegroundService.start(app, SynkForegroundService.ACTION_CONNECT_FOR_SEND)
        }
    }

    private fun changed(job: Job?) {
        if (job == null) removed = true else dirty += job.id
        if (job != null && !job.finished && job.id in deleting) revived += job.id
        if (job != null) notifier.update(book.view(job))
        if (job != null && book.released(job) && letGo.add(job.id)) release(listOf(job))
        app.netLocks.setTransfersActive(book.hasActive())
        if (!flushQueued) {
            flushQueued = true
            main.postDelayed(::flush, LISTENER_EVERY_MS)
        }
        scheduleSave()
    }

    // Rows are handed to the listener at most every LISTENER_EVERY_MS, however fast events come.
    private fun flush() {
        flushQueued = false
        val listener = listener
        val ids = dirty.toList()
        dirty.clear()
        if (listener == null) {
            removed = false
            return
        }
        if (removed) {
            removed = false
            listener(null)
        }
        ids.mapNotNull(book::job).forEach { listener(toRow(book.view(it))) }
    }

    private fun scheduleSave() {
        if (saveQueued) return
        saveQueued = true
        main.postDelayed({
            saveQueued = false
            val text = JobStore.encode(book.jobs(), book.nextRowNumber())
            io.execute {
                val temp = File(saved.path + ".tmp")
                FileOutputStream(temp).use {
                    it.write(text.toByteArray())
                    it.fd.sync()
                }
                temp.renameTo(saved)
            }
        }, SAVE_EVERY_MS)
    }

    private fun newKey(): String {
        val bytes = ByteArray(16).also(random::nextBytes)
        return bytes.joinToString("") { "%02x".format(it) }
    }

    private fun toRow(row: RowView) = TransferRow(
        id = row.id,
        outgoing = row.outgoing,
        name = row.name,
        category = row.category,
        files = row.files,
        totalBytes = row.totalBytes,
        doneBytes = row.doneBytes,
        bytesPerSec = row.bytesPerSec,
        etaSecs = row.etaSecs,
        state = row.state,
        reason = row.reason,
        uri = row.uri?.let(Uri::parse),
        location = row.location,
        peer = row.peer,
        startedAt = row.startedAt,
        finishedAt = row.finishedAt,
    )

    private fun onGroupFinished(groupKey: String) {
        book.jobs().firstOrNull { !it.outgoing && it.folder && it.groupKey == groupKey }?.let(::changed)
    }

    /**
     * Wraps [TransferEngine] so `finishGroup` runs its disk fsync on its own thread, in order and
     * never behind the hub's folder walks, and notifies on the main thread on completion.
     */
    internal class AsyncFinishEngine(
        private val delegate: TransferEngine,
        private val onMain: (Runnable) -> Unit,
        private val onGroupFinished: (String) -> Unit,
    ) : TransferEngine by delegate {
        private val finishes = Executors.newSingleThreadExecutor { Thread(it, "synk-finish").apply { isDaemon = true } }

        override fun finishGroup(groupKey: String) {
            finishes.execute {
                delegate.finishGroup(groupKey)
                onMain(Runnable { onGroupFinished(groupKey) })
            }
        }
    }

    /** The engine as the book sees it. */
    private object NativeEngine : TransferEngine {
        override fun send(item: SendItem): Boolean = SynkNative.sendItem(
            item.transferId, item.directory, item.toClipboard, item.fileKey, item.name, item.uri, item.size, item.mtimeMs,
            item.groupKey, item.groupFolder, item.groupFiles, item.groupBytes,
        )

        override fun stop(transferId: Long, incoming: Boolean, keep: Boolean) {
            SynkNative.stopTransfer(transferId, incoming, keep)
        }

        override fun stopGroup(groupKey: String, incoming: Boolean, keep: Boolean) {
            SynkNative.stopGroup(groupKey, incoming, keep)
        }

        override fun ask(key: String, wholeGroup: Boolean, action: String): Boolean {
            val code = when (action) {
                "resume" -> 1
                "retry" -> 2
                else -> 3
            }
            return SynkNative.askTransfer(key, wholeGroup, code)
        }

        override fun unavailable(key: String, wholeGroup: Boolean, reason: String) {
            SynkNative.answerUnavailable(key, wholeGroup, reason)
        }

        override fun finishGroup(groupKey: String) {
            SynkNative.finishGroup(groupKey)
        }
    }

    companion object {
        const val FALLBACK = "Saved in Download/Synk: the chosen folder could not be written"
        private const val DOWNLOAD_ROOT = "Download/Synk"
        private const val PREF_SAVE_TREE = "save_tree"
        private const val PREF_RECEIVE = "receive_files"
        private const val PREF_LAST_PEER = "last_peer_name"
        private const val PREF_RETIRED_TREES = "retired_save_trees"
        private const val PREF_TRASHED_DIRS = "trashed_dirs"
        private const val LISTENER_EVERY_MS = 100L
        private const val SAVE_EVERY_MS = 1_000L

        fun categoryOf(key: String): Category = Category.entries.firstOrNull { it.name.equals(key, ignoreCase = true) } ?: Category.OTHER
    }
}
