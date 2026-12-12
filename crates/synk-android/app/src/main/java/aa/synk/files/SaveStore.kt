package aa.synk.files

import android.content.ContentProviderOperation
import android.content.ContentResolver
import android.content.ContentUris
import android.content.ContentValues
import android.net.Uri
import android.os.Bundle
import android.os.Environment
import android.os.ParcelFileDescriptor
import android.os.StatFs
import android.provider.DocumentsContract
import android.provider.DocumentsContract.Document
import android.provider.MediaStore
import android.webkit.MimeTypeMap
import java.io.File
import java.util.Locale
import java.util.concurrent.ConcurrentHashMap

/**
 * Where received files are saved and sent files are read from, for the engine (through
 * [aa.synk.nativebridge.NativeFiles]).
 *
 * - By default: MediaStore Downloads entries under `Download/Synk/<relative path>`, inserted
 *   pending under a free name ([saveName]) and published on commit. A name taken by a file this
 *   app cannot see still gets MediaStore's own `name (1).ext`.
 * - When [tree] is set: documents in that folder with the same structure, created as a hidden
 *   `.synk-*.part` and renamed to a free name ([saveName]) on commit, in the folder it was created in even if
 *   [tree] changed meanwhile. If the folder cannot be written any more, new files go to
 *   Download/Synk instead ([isFallback] tells them apart).
 *
 * Partials are reopened "rw" so a resume and the receiver's re-hash read what is there. Every
 * function is called from engine threads and does provider I/O; failures return the sentinel the
 * engine expects instead of throwing.
 *
 * It is also the [Bin] deleting goes through: this app owns the entries it saved in Download/Synk,
 * so it moves them to the Trash itself, without asking (Android asks only for other apps' files).
 * A picked folder's document is stamped with its size and modified time when it is published
 * ([takeStamp]), since its ID is its path and another file may take that path later.
 */
class SaveStore(private val resolver: ContentResolver) : Bin {

    /** The folder the user picked, with a persisted grant; null for Download/Synk. */
    @Volatile
    var tree: Uri? = null
        set(value) {
            field = value
            dirs.clear()
        }

    /** Descriptors of shares whose grant could not be kept, by URI: read only while the process lives. */
    val held = ConcurrentHashMap<String, ParcelFileDescriptor>()

    // Document URIs of picked folders' directories, by tree and relative path ("" is the folder
    // itself). Forgotten when a call through them fails: the user may have moved or deleted one.
    private val dirs = ConcurrentHashMap<String, Uri>()

    // Stamps of documents just published, until the transfer list takes them.
    private val stamps = ConcurrentHashMap<String, String>()

    fun freeBytes(): Long = try {
        val onPrimary = tree?.let {
            it.authority == EXTERNAL_AUTHORITY && DocumentsContract.getTreeDocumentId(it).startsWith("primary:")
        } ?: true
        if (onPrimary) StatFs(Environment.getExternalStorageDirectory().path).availableBytes else -1L
    } catch (_: Exception) {
        -1L
    }

    fun createPartial(relPath: String): String {
        tree?.let { tree ->
            try {
                return freshDirsOnFailure {
                    val parent = dir(tree, parentOf(relPath), create = true)
                    DocumentsContract.createDocument(resolver, parent, OCTET, ".synk-${System.nanoTime()}.part")
                        ?: throw java.io.FileNotFoundException(relPath)
                }.toString()
            } catch (_: Exception) {
                // The folder went away or its grant was revoked: save in Download/Synk instead.
            }
        }
        return try {
            val dir = "$DOWNLOAD_ROOT/${parentOf(relPath)}".trimEnd('/') + "/"
            val values = ContentValues().apply {
                put(MediaStore.MediaColumns.DISPLAY_NAME, saveName(relPath) { namesIn(dir, parentOf(relPath)) })
                put(MediaStore.MediaColumns.MIME_TYPE, mimeOf(relPath))
                put(MediaStore.MediaColumns.RELATIVE_PATH, dir)
                put(MediaStore.MediaColumns.IS_PENDING, 1)
            }
            resolver.insert(downloads(), values)?.toString().orEmpty()
        } catch (_: Exception) {
            ""
        }
    }

    fun openPartial(location: String): Int = open(location, "rw")

    fun deletePartial(location: String) {
        try {
            val uri = Uri.parse(location)
            if (isMedia(uri)) resolver.delete(uri, null, null) else DocumentsContract.deleteDocument(resolver, uri)
        } catch (_: Exception) {
            // Already gone.
        }
    }

    /** Publish the partial at [location] as [relPath]; returns its final URI, or "" on failure. */
    fun publish(location: String, relPath: String, mtimeMs: Long): String = try {
        val uri = Uri.parse(location)
        if (isMedia(uri)) {
            val values = ContentValues().apply { put(MediaStore.MediaColumns.IS_PENDING, 0) }
            if (resolver.update(uri, values, null, null) != 1) {
                ""
            } else {
                // The engine already set the time through the descriptor; this covers a provider
                // that rewrote it when the entry was published. Not every device allows either.
                if (mtimeMs > 0) pathOf(uri)?.let { File(it).setLastModified(mtimeMs) }
                location
            }
        } else {
            val tree = treeOf(uri)
            freshDirsOnFailure {
                val parent = dir(tree, parentOf(relPath), create = true)
                val name = saveName(relPath) { childNames(tree, parent) }
                (DocumentsContract.renameDocument(resolver, uri, name) ?: uri).toString()
            }.also { saved ->
                // Bookkeeping only: the file is published whatever this query does.
                try {
                    stampOf(saved)?.let { stamps[saved] = it }
                } catch (_: Exception) {
                    // Then no stamp: deleting checks its size instead.
                }
            }
        }
    } catch (_: Exception) {
        ""
    }

    /** Create the directory [relPath]; MediaStore cannot hold an empty one, so the file system does. */
    fun makeDir(relPath: String, mtimeMs: Long): Boolean {
        tree?.let { tree ->
            try {
                freshDirsOnFailure { dir(tree, relPath, create = true) }
                return true
            } catch (_: Exception) {
                // Fall back like files do.
            }
        }
        val dir = publicDir(relPath)
        val made = dir.isDirectory || dir.mkdirs()
        if (made && mtimeMs > 0) dir.setLastModified(mtimeMs)
        return made
    }

    fun exists(relPath: String): Boolean {
        tree?.let { tree ->
            return try {
                dir(tree, relPath, create = false)
                true
            } catch (_: Exception) {
                false
            }
        }
        if (publicDir(relPath).exists()) return true
        return try {
            resolver.query(
                downloads(),
                arrayOf(MediaStore.MediaColumns._ID),
                "${MediaStore.MediaColumns.RELATIVE_PATH} LIKE ?",
                arrayOf("$DOWNLOAD_ROOT/$relPath/%"),
                null,
            )?.use { it.moveToFirst() } ?: false
        } catch (_: Exception) {
            false
        }
    }

    /** A descriptor of the file to send: a held share, a file of our own, or a document. */
    fun openRead(uri: String): Int {
        held[uri]?.let { pfd ->
            return try {
                pfd.dup().detachFd()
            } catch (_: Exception) {
                -1
            }
        }
        if (uri.startsWith("/")) {
            return try {
                ParcelFileDescriptor.open(File(uri), ParcelFileDescriptor.MODE_READ_ONLY).detachFd()
            } catch (_: Exception) {
                -1
            }
        }
        return open(uri, "r")
    }

    /** The stamp [publish] took of the document [uri] ("size:last modified"), once; empty for any other. */
    fun takeStamp(uri: String): String = stamps.remove(uri).orEmpty()

    /** True when [uri] went to Download/Synk although a folder was picked. */
    fun isFallback(uri: String): Boolean = tree != null && uri.startsWith("content://media/")

    /**
     * The document URI of the directory [relDir] (a path under the save root, "" for the root
     * itself) in the save root that [saved], a received file or folder, is in; null when it cannot
     * be found.
     */
    fun dirUri(saved: String, relDir: String): String? = try {
        if (inDownloads(saved)) {
            downloadsDirUri(relDir)
        } else {
            freshDirsOnFailure { dir(treeOf(Uri.parse(saved)), relDir, create = false) }.toString()
        }
    } catch (_: Exception) {
        null
    }

    override fun access(saved: String): Access = try {
        if (inDownloads(saved)) {
            if (Environment.getExternalStorageState() == Environment.MEDIA_MOUNTED) Access.OK else Access.UNAVAILABLE
        } else {
            val tree = treeOf(Uri.parse(saved))
            val granted = resolver.persistedUriPermissions.any { it.uri == tree && it.isWritePermission }
            val root = DocumentsContract.buildDocumentUriUsingTree(tree, DocumentsContract.getTreeDocumentId(tree))
            when {
                !granted -> Access.NO_ACCESS
                resolver.query(root, arrayOf(Document.COLUMN_DOCUMENT_ID), null, null, null)?.use { it.moveToFirst() } == true -> Access.OK
                else -> Access.UNAVAILABLE
            }
        }
    } catch (_: Exception) {
        Access.UNAVAILABLE
    }

    override fun present(items: List<String>): Set<String> = idsOf(items, MediaStore.MATCH_EXCLUDE)

    override fun inTrash(items: List<String>): Set<String> = idsOf(items, MediaStore.MATCH_ONLY)

    override fun mediaIn(dir: String): List<Media> {
        val prefix = "$DOWNLOAD_ROOT/$dir/"
        val found = ArrayList<Media>()
        val args = Bundle().apply {
            putString(ContentResolver.QUERY_ARG_SQL_SELECTION, "${MediaStore.MediaColumns.RELATIVE_PATH} LIKE ?")
            putStringArray(ContentResolver.QUERY_ARG_SQL_SELECTION_ARGS, arrayOf("$DOWNLOAD_ROOT/%"))
        }
        val columns = arrayOf(
            MediaStore.MediaColumns._ID,
            MediaStore.MediaColumns.RELATIVE_PATH,
            MediaStore.MediaColumns.DISPLAY_NAME,
            MediaStore.MediaColumns.SIZE,
            MediaStore.MediaColumns.DATE_ADDED,
        )
        // A folder's name may hold LIKE's wildcards, so the exact match is made here.
        val c = resolver.query(downloads(), columns, args, null) ?: throw java.io.IOException("MediaStore did not answer")
        c.use {
            while (c.moveToNext()) {
                val relative = c.getString(1) ?: continue
                if (!relative.startsWith(prefix)) continue
                val path = relative.removePrefix("$DOWNLOAD_ROOT/") + c.getString(2)
                found += Media(ContentUris.withAppendedId(downloads(), c.getLong(0)).toString(), path, c.getLong(3), c.getLong(4))
            }
        }
        return found
    }

    override fun setTrashed(item: String, trashed: Boolean) {
        // Only an entry's own URI may be moved, and each on its own: a batch that fails part way
        // keeps the files it renamed while MediaStore forgets it moved them.
        val values = ContentValues().apply { put(MediaStore.MediaColumns.IS_TRASHED, if (trashed) 1 else 0) }
        val trashedToo = Bundle().apply { putInt(MediaStore.QUERY_ARG_MATCH_TRASHED, MediaStore.MATCH_INCLUDE) }
        if (resolver.update(Uri.parse(item), values, trashedToo) != 1) throw java.io.FileNotFoundException(item)
    }

    override fun stampOf(uri: String): String? =
        resolver.query(Uri.parse(uri), arrayOf(Document.COLUMN_SIZE, Document.COLUMN_LAST_MODIFIED), null, null, null)?.use { c ->
            if (c.moveToFirst()) "${c.getLong(0)}:${c.getLong(1)}" else null
        }

    override fun erase(uri: String): Boolean = try {
        DocumentsContract.deleteDocument(resolver, Uri.parse(uri))
    } catch (_: java.io.FileNotFoundException) {
        false
    }

    override fun prune(root: String?, dirs: List<String>): Pruned {
        val removed = ArrayList<String>()
        val absent = ArrayList<String>()
        val tree = root?.takeUnless { inDownloads(it) }?.let { treeOf(Uri.parse(it)) }
        for (relDir in dirs.distinct().sortedByDescending { it.count { c -> c == '/' } }) {
            if (tree == null) {
                // Deleting a directory succeeds only when nothing at all is in it, hidden trashed files included.
                val dir = publicDir(relDir)
                when {
                    !dir.isDirectory -> absent += relDir
                    dir.delete() -> removed += relDir
                }
            } else {
                val doc = try {
                    dir(tree, relDir, create = false)
                } catch (_: java.io.FileNotFoundException) {
                    absent += relDir
                    continue
                }
                // A picked folder's directory is deleted with all it holds, so only an empty one is.
                val children = DocumentsContract.buildChildDocumentsUriUsingTree(tree, DocumentsContract.getDocumentId(doc))
                val empty = resolver.query(children, arrayOf(Document.COLUMN_DOCUMENT_ID), null, null, null)?.use { it.count == 0 } ?: false
                if (empty && DocumentsContract.deleteDocument(resolver, doc)) {
                    removed += relDir
                    // The cached directory documents may include the one just deleted.
                    this.dirs.clear()
                }
            }
        }
        return Pruned(removed, absent)
    }

    override fun restore(dirs: List<String>) {
        dirs.sortedBy { it.length }.forEach { publicDir(it).mkdirs() }
    }

    /** Which of the media [items] MediaStore has, with the Trash [trashed] as for a query. */
    private fun idsOf(items: List<String>, trashed: Int): Set<String> {
        val byId = items.associateBy { ContentUris.parseId(Uri.parse(it)) }
        val found = HashSet<String>()
        for (ids in byId.keys.chunked(IDS_PER_QUERY)) {
            val args = Bundle().apply {
                putString(ContentResolver.QUERY_ARG_SQL_SELECTION, "${MediaStore.MediaColumns._ID} IN (${ids.joinToString(",") { "?" }})")
                putStringArray(ContentResolver.QUERY_ARG_SQL_SELECTION_ARGS, ids.map { it.toString() }.toTypedArray())
                putInt(MediaStore.QUERY_ARG_MATCH_TRASHED, trashed)
            }
            val c = resolver.query(downloads(), arrayOf(MediaStore.MediaColumns._ID), args, null) ?: throw java.io.IOException("MediaStore did not answer")
            c.use {
                while (c.moveToNext()) byId[c.getLong(0)]?.let(found::add)
            }
        }
        return found
    }

    private fun open(location: String, mode: String): Int = try {
        resolver.openFileDescriptor(Uri.parse(location), mode)?.detachFd() ?: -1
    } catch (_: Exception) {
        -1
    }

    /** Run [block]; if it fails, forget the cached directories (one may be stale) and run it once more. */
    private fun <T> freshDirsOnFailure(block: () -> T): T = try {
        block()
    } catch (_: Exception) {
        dirs.clear()
        block()
    }

    /** The document of directory [relPath] in [tree], created (with its parents) when [create]. */
    private fun dir(tree: Uri, relPath: String, create: Boolean): Uri {
        val key = "$tree\u0000$relPath"
        dirs[key]?.let { return it }
        val uri = if (relPath.isEmpty()) {
            DocumentsContract.buildDocumentUriUsingTree(tree, DocumentsContract.getTreeDocumentId(tree))
        } else {
            val parent = dir(tree, parentOf(relPath), create)
            val name = nameOf(relPath)
            child(tree, parent, name)
                ?: if (create) DocumentsContract.createDocument(resolver, parent, Document.MIME_TYPE_DIR, name) else null
        } ?: throw java.io.FileNotFoundException(relPath)
        dirs[key] = uri
        return uri
    }

    private fun child(tree: Uri, parent: Uri, name: String): Uri? {
        val children = DocumentsContract.buildChildDocumentsUriUsingTree(tree, DocumentsContract.getDocumentId(parent))
        resolver.query(children, arrayOf(Document.COLUMN_DOCUMENT_ID, Document.COLUMN_DISPLAY_NAME), null, null, null)?.use { c ->
            while (c.moveToNext()) {
                if (c.getString(1) == name) return DocumentsContract.buildDocumentUriUsingTree(tree, c.getString(0))
            }
        }
        return null
    }

    /**
     * The names taken in Download/Synk's directory [parent] (MediaStore's [relativePath]): what
     * the file system shows there and MediaStore's entries, pending ones included.
     */
    private fun namesIn(relativePath: String, parent: String): Set<String> {
        val names = publicDir(parent).list().orEmpty().toHashSet()
        try {
            val args = Bundle().apply {
                putString(ContentResolver.QUERY_ARG_SQL_SELECTION, "${MediaStore.MediaColumns.RELATIVE_PATH}=?")
                putStringArray(ContentResolver.QUERY_ARG_SQL_SELECTION_ARGS, arrayOf(relativePath))
                putInt(MediaStore.QUERY_ARG_MATCH_PENDING, MediaStore.MATCH_INCLUDE)
            }
            resolver.query(downloads(), arrayOf(MediaStore.MediaColumns.DISPLAY_NAME), args, null)?.use { c ->
                while (c.moveToNext()) c.getString(0)?.let(names::add)
            }
        } catch (_: Exception) {
            // The file system's names still count.
        }
        return names
    }

    private fun childNames(tree: Uri, parent: Uri): Set<String> {
        val children = DocumentsContract.buildChildDocumentsUriUsingTree(tree, DocumentsContract.getDocumentId(parent))
        val names = HashSet<String>()
        resolver.query(children, arrayOf(Document.COLUMN_DISPLAY_NAME), null, null, null)?.use { c ->
            while (c.moveToNext()) c.getString(0)?.let(names::add)
        }
        return names
    }

    @Suppress("DEPRECATION")
    private fun pathOf(uri: Uri): String? = resolver.query(uri, arrayOf(MediaStore.MediaColumns.DATA), null, null, null)
        ?.use { if (it.moveToFirst()) it.getString(0) else null }

    @Suppress("DEPRECATION")
    private fun publicDir(relPath: String): File =
        File(Environment.getExternalStoragePublicDirectory(Environment.DIRECTORY_DOWNLOADS), "Synk/$relPath")

    private fun downloads(): Uri = MediaStore.Downloads.getContentUri(MediaStore.VOLUME_EXTERNAL_PRIMARY)

    private fun isMedia(uri: Uri) = uri.authority == MediaStore.AUTHORITY

    /** The picked folder a document of it was reached through. */
    private fun treeOf(doc: Uri): Uri = DocumentsContract.buildTreeDocumentUri(doc.authority, DocumentsContract.getTreeDocumentId(doc))

    companion object {
        private const val DOWNLOAD_ROOT = "Download/Synk"
        private const val OCTET = "application/octet-stream"
        private const val EXTERNAL_AUTHORITY = "com.android.externalstorage.documents"

        /** IDs asked about in one query, well under SQLite's 999 arguments. */
        private const val IDS_PER_QUERY = 500

        /** Where a folder transfer lands (core's `FOLDERS_DIR`), in a folder core picked free. */
        private const val FOLDERS = "Folders/"

        fun parentOf(relPath: String): String = relPath.substringBeforeLast('/', "")

        /** Whether the document at [location] was reached through the picked folder [tree]. */
        fun inTree(location: String, tree: String): Boolean = location.startsWith("$tree/document/")

        /**
         * Whether [saved], a received file or folder, is in Download/Synk: a MediaStore entry, or the
         * document of a folder's directory there (a picked folder's documents are reached through its tree).
         */
        fun inDownloads(saved: String): Boolean =
            saved.startsWith("content://media/") || saved.startsWith("content://$EXTERNAL_AUTHORITY/document/")

        /**
         * Whether a received row saved at [row] (its file or folder; null when not known, which
         * counts as the same) is in the same save root as [saved]: Download/Synk, or the same
         * picked folder.
         */
        fun sameRoot(row: String?, saved: String): Boolean = when {
            row == null -> true
            inDownloads(row) -> inDownloads(saved)
            else -> !inDownloads(saved) && row.substringBefore("/document/") == saved.substringBefore("/document/")
        }

        /** The external storage document id of Download/Synk's directory [dir] ("" for Download/Synk). */
        fun downloadsDocId(dir: String): String = "primary:$DOWNLOAD_ROOT" + if (dir.isEmpty()) "" else "/$dir"

        /** The document URI of Download/Synk's directory [dir], which the system Files app opens. */
        fun downloadsDirUri(dir: String): String = DocumentsContract.buildDocumentUri(EXTERNAL_AUTHORITY, downloadsDocId(dir)).toString()

        fun nameOf(relPath: String): String = relPath.substringAfterLast('/')

        fun mimeOf(name: String): String =
            MimeTypeMap.getSingleton().getMimeTypeFromExtension(name.substringAfterLast('.', "").lowercase()) ?: OCTET

        /**
         * The name to save [relPath] under. A folder transfer's member keeps its own: its folder is
         * new, so the names around it are not read, which would cost a listing per file (every
         * file of a folder of n files would read up to n names). Anything else gets [freeName] of
         * the names [taken] returns.
         */
        fun saveName(relPath: String, taken: () -> Set<String>): String =
            if (relPath.startsWith(FOLDERS)) nameOf(relPath) else freeName(taken(), nameOf(relPath))

        /**
         * [name], or `name (2).ext`, `name (3).ext`, ... : the first not in [taken], ignoring case
         * as shared storage does. The second copy of a file is `(2)`, like a folder's (and
         * Explorer's "Keep both").
         */
        fun freeName(taken: Set<String>, name: String): String {
            val used = taken.mapTo(HashSet()) { it.lowercase(Locale.ROOT) }
            if (name.lowercase(Locale.ROOT) !in used) return name
            val dot = name.lastIndexOf('.').takeIf { it > 0 } ?: name.length
            val (stem, ext) = name.substring(0, dot) to name.substring(dot)
            return generateSequence(2) { it + 1 }.map { "$stem ($it)$ext" }.first { it.lowercase(Locale.ROOT) !in used }
        }
    }
}
