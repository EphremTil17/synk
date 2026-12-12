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
    /** Where a received file or folder was saved, once done. */
    val uri: Uri?,
    /** Where it was saved, for people to read ("Download/Synk/Folders/Photos 2024"), once done. */
    val location: String?,
    val peer: String,
    /** Unix seconds. */
    val startedAt: Long,
    val finishedAt: Long?,
)

enum class Category { VIDEOS, PICTURES, DOCUMENTS, PROGRAMS, COMPRESSED, MUSIC, FOLDERS, OTHER }

enum class TransferState { QUEUED, ACTIVE, PAUSED, DONE, FAILED, CANCELLED }

enum class TransferAction { PAUSE, RESUME, CANCEL, RETRY, REMOVE }

/** What the Files tab and Settings need from the transfer engine. Call it on the main thread. */
interface TransferHub {
    /** Newest first, at most 200. */
    fun rows(): List<TransferRow>

    /** Called on the main thread with the row that changed, or null when rows were removed. */
    var listener: ((TransferRow?) -> Unit)?

    fun sendDocuments(uris: List<Uri>)

    fun sendFolder(tree: Uri)

    fun act(id: String, action: TransferAction)

    /** Removes done, failed and cancelled rows. */
    fun clearFinished()

    /** Where received files go; null means Download/Synk. */
    var saveTree: Uri?

    var receiveFiles: Boolean
}

/** Stands in until the engine is wired: no rows, nothing sent. */
object NoTransfers : TransferHub {
    override fun rows(): List<TransferRow> = emptyList()

    override var listener: ((TransferRow?) -> Unit)? = null

    override fun sendDocuments(uris: List<Uri>) = Unit

    override fun sendFolder(tree: Uri) = Unit

    override fun act(id: String, action: TransferAction) = Unit

    override fun clearFinished() = Unit

    override var saveTree: Uri? = null

    override var receiveFiles: Boolean = true
}
