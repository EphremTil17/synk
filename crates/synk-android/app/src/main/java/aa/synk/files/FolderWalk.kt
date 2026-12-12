package aa.synk.files

import android.content.ContentResolver
import android.net.Uri
import android.provider.DocumentsContract
import android.provider.DocumentsContract.Document

/**
 * Lists a picked folder once, for a folder send: names, sizes and modified times, so every offer
 * can go out ahead of the data, and the folder itself as a directory with an empty path. Nothing
 * is opened. Provider I/O: call it off the main thread.
 */
object FolderWalk {

    class Item(val relPath: String, val uri: String, val size: Long, val mtimeMs: Long, val directory: Boolean)

    private val COLUMNS = arrayOf(
        Document.COLUMN_DOCUMENT_ID,
        Document.COLUMN_DISPLAY_NAME,
        Document.COLUMN_MIME_TYPE,
        Document.COLUMN_SIZE,
        Document.COLUMN_LAST_MODIFIED,
    )

    /** The folder's name and its contents; null when it cannot be read. */
    fun walk(resolver: ContentResolver, tree: Uri): Pair<String, List<Item>>? = try {
        val rootId = DocumentsContract.getTreeDocumentId(tree)
        val root = DocumentsContract.buildDocumentUriUsingTree(tree, rootId)
        var name: String? = null
        var rootMtime = 0L
        resolver.query(root, arrayOf(Document.COLUMN_DISPLAY_NAME, Document.COLUMN_LAST_MODIFIED), null, null, null)?.use {
            if (it.moveToFirst()) {
                name = it.getString(0)
                rootMtime = if (it.isNull(1)) 0L else it.getLong(1)
            }
        }
        val items = arrayListOf(Item("", root.toString(), 0L, rootMtime, directory = true))
        val pending = ArrayDeque(listOf(rootId to ""))
        while (pending.isNotEmpty()) {
            val (id, prefix) = pending.removeFirst()
            val children = DocumentsContract.buildChildDocumentsUriUsingTree(tree, id)
            resolver.query(children, COLUMNS, null, null, null)?.use { c ->
                while (c.moveToNext()) {
                    val childId = c.getString(0) ?: continue
                    val childName = c.getString(1) ?: continue
                    val path = if (prefix.isEmpty()) childName else "$prefix/$childName"
                    val directory = c.getString(2) == Document.MIME_TYPE_DIR
                    items += Item(
                        relPath = path,
                        uri = DocumentsContract.buildDocumentUriUsingTree(tree, childId).toString(),
                        size = if (directory || c.isNull(3)) 0L else c.getLong(3),
                        mtimeMs = if (c.isNull(4)) 0L else c.getLong(4),
                        directory = directory,
                    )
                    if (directory) pending.addLast(childId to path)
                }
            }
        }
        (name ?: rootId.substringAfterLast('/').substringAfterLast(':').ifEmpty { "Folder" }) to items
    } catch (_: Exception) {
        null
    }

    /**
     * The order a folder is offered in: files first, then each directory after everything inside
     * it (deepest first), the folder itself last, so a directory's modified time is set once its
     * contents are in.
     */
    fun sendOrder(items: List<Item>): List<Item> {
        val (dirs, files) = items.partition { it.directory }
        val depth = { item: Item -> if (item.relPath.isEmpty()) -1 else item.relPath.count { it == '/' } }
        return files + dirs.sortedByDescending(depth)
    }
}
