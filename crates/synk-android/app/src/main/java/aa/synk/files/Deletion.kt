package aa.synk.files

/** How a finished row leaves the list when the user deletes it. */
enum class Fate {
    /** Files it saved in Download/Synk go to the system Trash, and can come back. */
    TRASH,

    /** Files it saved in a picked folder are deleted for good: such a folder has no Trash. */
    ERASE,

    /** Only the row goes: a sent row (its file stays where it was), or a received one that saved nothing. */
    LIST,

    /**
     * Saved where Synk cannot tell its file from another: a picked folder's file saved before
     * 0.4.0 recorded nothing to know it by. It stays in place and so does the row; only Remove
     * from list takes the row off.
     */
    KEEP,
}

/**
 * A file a received row saved: its own URI (a Download/Synk entry, whose ID is never reused, or a
 * picked folder's document, whose ID is its path) and [size]; [stamp] is such a document's
 * "size:last modified" when it was saved, null when not recorded (Download/Synk entries, and rows
 * saved before 0.4.0). The stamp is a guard only: Synk gives every received file its sender's
 * modified time, so a file sent again has the same one. For a Download/Synk folder member of a row saved before 0.4.0, which kept
 * only its file name, [uri] is instead "<folder>/<name>" ("Folders/Trip/b.txt"), and [Deleter]
 * finds it by that name anywhere in the folder, with its size and when it was added.
 */
data class Saved(val uri: String, val size: Long, val stamp: String?)

/** One of this app's Download/Synk entries: [path] is under Download/Synk, [added] in unix seconds. */
data class Media(val uri: String, val path: String, val size: Long, val added: Long)

/** Whether Synk can work in a save root now. */
enum class Access {
    OK,

    /** Not mounted or not answering: its items are not "gone". */
    UNAVAILABLE,

    /** A picked folder whose access Synk gave back (its Save to changed): only removing the rows from the list is left. */
    NO_ACCESS,
}

/**
 * Android's storage as deleting needs it; tests fake it. Called off the main thread. Media items
 * are Download/Synk's MediaStore entries (`content://media` URIs), a directory is named by its
 * path under its save root ("Folders/Trip/sub"), and a document is a picked folder's.
 */
interface Bin {
    /** Whether the storage holding [saved] answers: Download/Synk's volume is mounted, or Synk holds the picked folder's grant and its tree root can be read. */
    fun access(saved: String): Access

    /** Which of the media [items] are there, neither deleted nor in the Trash. Throws when MediaStore cannot be asked. */
    fun present(items: List<String>): Set<String>

    /** This app's media entries in Download/Synk's directory [dir] and below, apart from those in the Trash. Throws when MediaStore cannot be asked. */
    fun mediaIn(dir: String): List<Media>

    /** Moves the media [item] to the Trash, or out of it when [trashed] is false. Throws when Android refuses or it is not there. */
    fun setTrashed(item: String, trashed: Boolean)

    /** Which of the media [items] are in the Trash. */
    fun inTrash(items: List<String>): Set<String>

    /** The document [uri]'s "size:last modified"; null when it is not there. */
    fun stampOf(uri: String): String?

    /** Deletes the document [uri] (a file) for good; false when it was already gone. Throws when it cannot. */
    fun erase(uri: String): Boolean

    /**
     * Removes those of [dirs] that hold nothing at all (no file, not even a trashed one), deepest
     * first, in the save root that [root] (a saved item or folder) is in; Download/Synk when null.
     */
    fun prune(root: String?, dirs: List<String>): Pruned

    /** Creates Download/Synk's directories [dirs] again (an undone delete). */
    fun restore(dirs: List<String>)
}

/** What [Bin.prune] did: the directories it [removed], and those that were not there. */
data class Pruned(val removed: List<String>, val absent: List<String>)

/** A row to delete, as read on the main thread. */
data class Target(
    val id: String,
    val name: String,
    val fate: Fate,
    /** The files the row saved, as recorded when they were saved. */
    val files: List<Saved>,
    /** Download/Synk folder members of a row saved before 0.4.0: found by name and size, added within [window] (unix seconds). */
    val legacy: List<Saved>,
    val window: LongRange,
    /** The row's folder under its save root ("Folders/Trip"), else empty. */
    val place: String,
    /** The row's directories under its save root, pruned when they hold nothing after the delete. */
    val dirs: List<String>,
    /** The row's own location (its folder's directory, or its file), naming the save root of [dirs]. */
    val root: String?,
    /** Of [files], the documents a newer row saved since (a reused path): never this row's to delete. */
    val claimed: Set<String>,
    /** The engine's key for what a failed or cancelled received row may keep for a resume; else empty. */
    val kept: String,
    val folder: Boolean,
)

/**
 * A row whose files went to the Trash: those files, the directories removed after them, and the
 * ones that remain (they hold the trashed files until Android empties its Trash).
 */
data class Trashed(val id: String, val items: List<String>, val pruned: List<String>, val remaining: List<String>)

/** What [Deleter.delete] did. */
data class Deleted(
    /** The rows to take off the list: deleted, trashed, already gone, or only listed. */
    val left: List<String>,
    /** Of [left], the rows whose files went to the Trash. */
    val trashed: List<Trashed>,
    val erased: Int,
    /** The names of the rows that could not be deleted; they stay. */
    val failed: List<String>,
    /** The names of the rows whose storage did not answer; they stay. */
    val unavailable: List<String>,
    /** The names of the rows in a picked folder Synk no longer has access to; they stay. */
    val noAccess: List<String>,
    /** The names of rows that left with files Synk could not tell were its own (rows saved before 0.4.0). */
    val leftBehind: List<String>,
    /** The names of the rows whose files were left in place ([Fate.KEEP]); they stay. */
    val older: List<String> = emptyList(),
)

/** What [Deleter.untrash] did: the rows any of whose files came back, and whether all of them did. */
data class Untrashed(val back: List<Trashed>, val complete: Boolean)

/**
 * Deletes what rows received, through [bin], touching only what each row itself saved and no
 * newer save replaced ([Job.replaced], recorded when that save landed). A file in Download/Synk
 * goes to the Trash (Android keeps it 30 days and renames it in place, so Restore puts it back),
 * one entry per request, because a failing batch leaves files renamed that MediaStore says are
 * not; a picked folder's file is deleted for good while its size (and stamp, when recorded) still
 * match; then the row's own directories that hold nothing any more are removed. A row none of
 * whose files remain just leaves the list, and nothing is touched; one whose storage does not
 * answer, or that Synk has no access to any more, stays. Blocking: call it off the main thread.
 */
class Deleter(private val bin: Bin) {

    /** The storage did not answer. */
    private class Unreachable : Exception()

    /** A picked folder Synk no longer holds a grant for. */
    private class NoAccess : Exception()

    private class Outcome(val trashed: Trashed?, val erased: Boolean, val leftBehind: Boolean)

    /** Deletes [targets]; a row [revived] (the PC is sending it again) is left as it is. */
    fun delete(targets: List<Target>, revived: (String) -> Boolean = { false }): Deleted {
        val left = ArrayList<String>()
        val trashed = ArrayList<Trashed>()
        val failed = ArrayList<String>()
        val unavailable = ArrayList<String>()
        val noAccess = ArrayList<String>()
        val leftBehind = ArrayList<String>()
        val older = ArrayList<String>()
        var erased = 0
        for (target in targets) {
            if (revived(target.id)) continue
            if (target.fate == Fate.LIST) {
                left += target.id
                continue
            }
            if (target.fate == Fate.KEEP) {
                older += target.name
                continue
            }
            try {
                val outcome = deleteOne(target)
                if (outcome == null) {
                    failed += target.name
                    continue
                }
                left += target.id
                outcome.trashed?.let { trashed += it }
                if (outcome.erased) erased++
                if (outcome.leftBehind) leftBehind += target.name
            } catch (_: Unreachable) {
                unavailable += target.name
            } catch (_: NoAccess) {
                noAccess += target.name
            } catch (_: Exception) {
                failed += target.name
            }
        }
        return Deleted(left, trashed, erased, failed, unavailable, noAccess, leftBehind, older)
    }

    private fun check(saved: String) {
        when (bin.access(saved)) {
            Access.OK -> Unit
            Access.UNAVAILABLE -> throw Unreachable()
            Access.NO_ACCESS -> throw NoAccess()
        }
    }

    // Null when it failed: the row stays, and what moved to the Trash is back.
    private fun deleteOne(target: Target): Outcome? {
        val media = target.files.filter { SaveStore.inDownloads(it.uri) }
        val documents = target.files.filter { !SaveStore.inDownloads(it.uri) }
        // A row saved before 0.4.0 with no known location is looked for in Download/Synk.
        val mediaAt = media.firstOrNull()?.uri ?: target.root?.takeIf { SaveStore.inDownloads(it) } ?: DOWNLOADS
        if (media.isNotEmpty() || target.legacy.isNotEmpty()) check(mediaAt)
        if (documents.isNotEmpty()) check(documents.first().uri)

        val here = ask { bin.present(media.map { it.uri }) }
        val found = if (target.legacy.isEmpty()) emptyList() else ask { matchLegacy(target) }
        val moving = media.map { it.uri }.filter { it in here } + found.map { it.uri }
        val erasing = documents.filter { it.uri !in target.claimed && same(it) }
        // Files it saved that it cannot tell from others stay where they are, and the notice says so.
        val leftBehind = found.size < target.legacy.size
        if (moving.isEmpty() && erasing.isEmpty()) return Outcome(null, false, leftBehind)

        val moved = moveToTrash(moving) ?: return null
        try {
            erasing.forEach { bin.erase(it.uri) }
        } catch (_: Exception) {
            untrashAll(moved)
            return null
        }
        // Only directories that held this row's items, and only once nothing at all is in them.
        val dirs = (target.dirs + found.flatMap { ancestors(it.path, target.place) }).distinct()
        val pruned = try {
            if (dirs.isEmpty()) Pruned(emptyList(), emptyList()) else bin.prune(target.root, dirs)
        } catch (_: Exception) {
            Pruned(emptyList(), emptyList())
        }
        val inDownloads = target.root == null || SaveStore.inDownloads(target.root)
        val trashed = when {
            moved.isEmpty() -> null
            inDownloads -> Trashed(target.id, moved, pruned.removed, dirs - (pruned.removed + pruned.absent).toSet())
            else -> Trashed(target.id, moved, emptyList(), emptyList())
        }
        return Outcome(trashed, erasing.isNotEmpty(), leftBehind)
    }

    // A storage that cannot be asked is not reachable; its items are not "gone".
    private fun <T> ask(block: () -> T): T = try {
        block()
    } catch (_: Exception) {
        throw Unreachable()
    }

    private fun matchLegacy(target: Target): List<Media> {
        val wanted = target.legacy.groupBy({ SaveStore.nameOf(it.uri) }, { it.size })
        return bin.mediaIn(target.place).filter { item ->
            wanted[SaveStore.nameOf(item.path)]?.contains(item.size) == true && item.added in target.window
        }
    }

    // Guards on top of [Job.replaced], which is what says a document is still this row's: its size,
    // and its modified time when one was recorded (a file edited since is not deleted for good).
    private fun same(saved: Saved): Boolean {
        val now = bin.stampOf(saved.uri) ?: return false
        return if (saved.stamp != null) now == saved.stamp else now.substringBefore(':') == saved.size.toString()
    }

    // All of [moving] or nothing (null); an entry gone in the meantime is skipped. Returns what moved.
    private fun moveToTrash(moving: List<String>): List<String>? {
        val moved = ArrayList<String>()
        for (item in moving) {
            try {
                bin.setTrashed(item, true)
                moved += item
            } catch (_: Exception) {
                val stillThere = try {
                    item in bin.present(listOf(item))
                } catch (_: Exception) {
                    true
                }
                if (stillThere) {
                    untrashAll(moved)
                    return null
                }
            }
        }
        return moved
    }

    private fun untrashAll(items: List<String>) {
        for (item in items) {
            try {
                bin.setTrashed(item, false)
            } catch (_: Exception) {
                // Still in the Trash, where the Files app can restore it.
            }
        }
    }

    /**
     * Brings [rows] back out of the Trash with the directories removed after them. A row any of
     * whose files came back returns (a file left in the Trash then reads as gone to it); files that
     * stay are in the Trash, where the Files app can restore them.
     */
    fun untrash(rows: List<Trashed>): Untrashed {
        val items = rows.flatMap { it.items }
        val stuck = try {
            untrashAll(bin.inTrash(items).toList())
            bin.inTrash(items)
        } catch (_: Exception) {
            items.toSet()
        }
        val back = rows.filter { row -> row.items.any { it !in stuck } }
        try {
            bin.restore(back.flatMap { it.pruned })
        } catch (_: Exception) {
            // The files are back; an empty directory of theirs may not be.
        }
        return Untrashed(back, stuck.isEmpty())
    }

    /** Prunes trashed folders' Download/Synk directories [dirs] again; returns the ones that are gone. */
    fun sweep(dirs: Collection<String>): List<String> = try {
        bin.prune(null, dirs.toList()).let { it.removed + it.absent }
    } catch (_: Exception) {
        emptyList()
    }

    companion object {
        private const val FOLDERS = "Folders/"

        /** Stands for any Download/Synk item when asking about its storage. */
        private const val DOWNLOADS = "content://media/"

        /** Slack around a row's start and end when finding its files by when they were added. */
        private const val WINDOW_SLACK_SECS = 60L

        fun fate(job: Job): Fate = fateOf(job, files(job), legacy(job))

        /** [job] as the deleter takes it; [newer] says whether a document was saved by a row newer than this one. */
        fun target(job: Job, newer: (String) -> Boolean): Target {
            val files = files(job)
            val legacy = legacy(job)
            val unfinished = !job.outgoing && (job.state == TransferState.FAILED || job.state == TransferState.CANCELLED)
            val kept = if (!unfinished) "" else if (job.folder) job.groupKey else job.entries.firstOrNull()?.fileKey.orEmpty()
            return Target(
                id = job.id,
                name = job.name,
                fate = fateOf(job, files, legacy),
                files = files,
                legacy = legacy,
                window = (job.startedAt - WINDOW_SLACK_SECS)..((job.finishedAt ?: (Long.MAX_VALUE / 2)) + WINDOW_SLACK_SECS),
                place = if (job.folder) job.place else "",
                // A row saved before 0.4.0 kept only its members' names: its directories come from what is found.
                dirs = if (files.isEmpty() && legacy.isNotEmpty()) listOf(job.place) else dirs(job),
                root = job.uri,
                claimed = files.map { it.uri }.filter(newer).toSet(),
                kept = kept,
                folder = job.folder,
            )
        }

        /** [rows] as (outgoing, fate) pairs, counted for the selection bar. */
        fun plan(rows: List<Pair<Boolean, Fate>>): DeletePlan = DeletePlan(
            trash = rows.count { it.second == Fate.TRASH },
            erase = rows.count { it.second == Fate.ERASE },
            sent = rows.count { it.first },
            unsaved = rows.count { !it.first && it.second == Fate.LIST },
            older = rows.count { it.second == Fate.KEEP },
        )

        /**
         * The partials to discard, as (row, key, whole folder), once [deleted] took rows off the
         * list: those of [targets] still [finished] now, since a row the PC is sending again keeps its own.
         */
        fun discards(targets: List<Target>, deleted: Deleted, finished: (String) -> Boolean): List<Triple<String, String, Boolean>> {
            val left = deleted.left.toSet()
            return targets.filter { it.kept.isNotEmpty() && it.id in left && finished(it.id) }.map { Triple(it.id, it.kept, it.folder) }
        }

        fun isFolderPlace(place: String): Boolean {
            val name = place.removePrefix(FOLDERS)
            return place.startsWith(FOLDERS) && name.isNotEmpty() && '/' !in name && name != "." && name != ".."
        }

        /** The directories holding [path], from its own up to [place] itself; none outside [place]. */
        fun ancestors(path: String, place: String): List<String> {
            if (place.isEmpty() || !path.startsWith("$place/")) return emptyList()
            return generateSequence(SaveStore.parentOf(path)) { if (it == place) null else SaveStore.parentOf(it) }.toList()
        }

        private fun fateOf(job: Job, files: List<Saved>, legacy: List<Saved>): Fate = when {
            job.outgoing -> Fate.LIST
            // A picked folder's file with no stamp may be any file of that name and size: never erased.
            files.any { !SaveStore.inDownloads(it.uri) && it.stamp == null } -> Fate.KEEP
            // A done folder from before 0.4.0 with no location was saved in a picked folder.
            job.folder && job.state == TransferState.DONE && job.uri == null && !job.replaced &&
                job.entries.any { !it.directory && it.done && it.saved == null } -> Fate.KEEP
            files.any { !SaveStore.inDownloads(it.uri) } -> Fate.ERASE
            files.isNotEmpty() || legacy.isNotEmpty() -> Fate.TRASH
            else -> Fate.LIST
        }

        // What a received row saved, as recorded; a single file of a row saved before 0.4.0 is its URI.
        // Nothing once a newer save took its place.
        private fun files(job: Job): List<Saved> {
            if (job.outgoing || job.replaced) return emptyList()
            val recorded = job.entries.mapNotNull { entry ->
                entry.saved?.takeIf { !entry.directory && entry.done }?.let { Saved(it, entry.size, entry.stamp) }
            }
            if (recorded.isNotEmpty() || job.folder) return recorded
            val uri = job.uri ?: return emptyList()
            return if (job.state == TransferState.DONE) listOf(Saved(uri, job.totalBytes, null)) else emptyList()
        }

        // Download/Synk folder members of a row saved before 0.4.0, by path under Download/Synk; a
        // failed or cancelled one kept no location, so it is looked for there too (a done one
        // without a location was saved in a picked folder).
        private fun legacy(job: Job): List<Saved> {
            val uri = job.uri
            val located = (uri != null && SaveStore.inDownloads(uri)) || (uri == null && job.state != TransferState.DONE)
            if (job.outgoing || job.replaced || !job.folder || !located || !isFolderPlace(job.place)) return emptyList()
            return job.entries.filter { !it.directory && it.done && it.saved == null }.map { Saved("${job.place}/${it.name}", it.size, null) }
        }

        // A folder row's directories: its folder, each file's directories in it, and the directories it received.
        private fun dirs(job: Job): List<String> {
            if (job.outgoing || !job.folder || !isFolderPlace(job.place)) return emptyList()
            val within = job.entries.filter { it.name.isNotEmpty() }.flatMap { entry ->
                val path = "${job.place}/${entry.name}"
                if (entry.directory) listOf(path) + ancestors(path, job.place) else ancestors(path, job.place)
            }
            return (within + job.place).distinct()
        }
    }
}

/** One delete at a time: while one runs, [take] is false, so a repeat (a double tap) is ignored. */
class OneAtATime {
    private var busy = false

    fun take(): Boolean {
        if (busy) return false
        busy = true
        return true
    }

    fun release() {
        busy = false
    }
}
