package aa.synk.files

import android.net.Uri

/** One row of the Files tab: a single file, or a whole folder with its file count. */
data class TransferRow(
    val id: String,
    /** True when this phone sends, false when it receives. */
    val outgoing: Boolean,
    val name: String,
    val category: Category,
    val files: Int,
    val totalBytes: Long,
    /** Verified bytes so far. */
    val doneBytes: Long,
    /** 0 unless active. */
    val bytesPerSec: Long,
    /** Null when unknown or not active. */
    val etaSecs: Long?,
    val state: TransferState,
    /** Short human text for queued, failed and cancelled rows. */
    val reason: String?,
    /**
     * Where a received file or folder was saved, once done: a file's own URI, and for a folder the
     * document URI of its directory (the system Files app opens it).
     */
    val uri: Uri?,
    /** Where it was saved, for people to read ("Download/Synk/Folders/Photos 2024"), once done. */
    val location: String?,
    val peer: String,
    /** Unix seconds. */
    val startedAt: Long,
    val finishedAt: Long?,
) {
    /**
     * Whether this was received after the user last looked at the list, at [viewedAt]. A time still
     * to come is from before the clock was set back: no look could ever get past it.
     */
    fun isNew(viewedAt: Long): Boolean = !outgoing && state == TransferState.DONE &&
        (finishedAt ?: 0L) in viewedAt + 1..System.currentTimeMillis() / 1000
}

enum class Category { VIDEOS, PICTURES, DOCUMENTS, PROGRAMS, COMPRESSED, MUSIC, FOLDERS, OTHER }

enum class TransferState { QUEUED, ACTIVE, PAUSED, DONE, FAILED, CANCELLED }

enum class TransferAction { PAUSE, RESUME, CANCEL, RETRY, REMOVE }

/**
 * What deleting a selection of finished rows does to each: [trash] received items go to the
 * system Trash (Download/Synk), [erase] are deleted for good (a picked folder has no Trash),
 * [sent] sent rows and [unsaved] received rows with nothing saved (failed, cancelled, or saved
 * where Synk no longer knows) only leave the list, and [older] picked-folder items saved before
 * 0.4.0 stay in place with their rows.
 */
data class DeletePlan(val trash: Int, val erase: Int, val sent: Int, val unsaved: Int, val older: Int = 0)

/**
 * What a delete did: [trashed] items went to the Trash, [erased] were deleted for good; the rows
 * named in [failed] (could not be deleted), [unavailable] (their storage did not answer) and
 * [noAccess] (Synk gave their picked folder's access back) stay; those in [leftBehind] left the
 * list with files Synk could not tell were its own.
 */
data class DeleteOutcome(
    val trashed: Int,
    val erased: Int,
    val failed: List<String>,
    val unavailable: List<String> = emptyList(),
    val noAccess: List<String> = emptyList(),
    val leftBehind: List<String> = emptyList(),
    /** Rows whose picked-folder files, saved before 0.4.0, were left in place; they stay. */
    val older: List<String> = emptyList(),
)

/** What the Files tab and Settings need from the transfer engine. Call it on the main thread. */
interface TransferHub {
    /** Newest first, at most 200. */
    fun rows(): List<TransferRow>

    /** Called on the main thread with the row that changed, or null when rows were removed. */
    var listener: ((TransferRow?) -> Unit)?

    /** When the user last looked at the list, in unix seconds (see [TransferRow.isNew]). */
    val viewedAt: Long

    /** The user is looking at the list: what finished until now is viewed, and its notifications go. */
    fun markViewed()

    fun sendDocuments(uris: List<Uri>)

    fun sendFolder(tree: Uri)

    fun act(id: String, action: TransferAction)

    /** Takes the finished rows [ids] off the list; no file is touched. */
    fun remove(ids: Collection<String>)

    /** What [delete] would do with the finished rows among [ids]. */
    fun planDelete(ids: Collection<String>): DeletePlan

    /**
     * Deletes what this phone received for the finished rows among [ids], as [planDelete] says,
     * and takes them off the list: the files each row saved, checked to still be those files, and
     * for a failed or cancelled row also what it kept for a resume; a sent row's file is never
     * touched. A row none of whose files remain just leaves. [done] hears the outcome on the main
     * thread; while one delete runs, another is ignored.
     */
    fun delete(ids: Collection<String>, done: (DeleteOutcome) -> Unit)

    /**
     * Brings what the last [delete] moved to the Trash back to where it was, with its rows; [done]
     * hears on the main thread whether everything came back.
     */
    fun undoTrash(done: (Boolean) -> Unit)

    /**
     * The directory holding the received row [id]'s file or folder, as a document URI for the
     * system Files app; null when it is not known.
     */
    fun containingFolder(id: String): Uri?

    /** Where received files go; null means Download/Synk. */
    var saveTree: Uri?

    var receiveFiles: Boolean
}

/** Stands in until the engine is wired: no rows, nothing sent. */
object NoTransfers : TransferHub {
    override fun rows(): List<TransferRow> = emptyList()

    override var listener: ((TransferRow?) -> Unit)? = null

    override val viewedAt = 0L

    override fun markViewed() = Unit

    override fun sendDocuments(uris: List<Uri>) = Unit

    override fun sendFolder(tree: Uri) = Unit

    override fun act(id: String, action: TransferAction) = Unit

    override fun remove(ids: Collection<String>) = Unit

    override fun planDelete(ids: Collection<String>) = DeletePlan(0, 0, 0, 0)

    override fun delete(ids: Collection<String>, done: (DeleteOutcome) -> Unit) = Unit

    override fun undoTrash(done: (Boolean) -> Unit) = Unit

    override fun containingFolder(id: String): Uri? = null

    override var saveTree: Uri? = null

    override var receiveFiles: Boolean = true
}
