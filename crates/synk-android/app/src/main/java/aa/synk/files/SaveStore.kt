package aa.synk.files

import android.content.ContentResolver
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
 */
class SaveStore(private val resolver: ContentResolver) {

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

    /** True when [uri] went to Download/Synk although a folder was picked. */
    fun isFallback(uri: String): Boolean = tree != null && uri.startsWith("content://media/")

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

        /** Where a folder transfer lands (core's `FOLDERS_DIR`), in a folder core picked free. */
        private const val FOLDERS = "Folders/"

        fun parentOf(relPath: String): String = relPath.substringBeforeLast('/', "")

        /** Whether the document at [location] was reached through the picked folder [tree]. */
        fun inTree(location: String, tree: String): Boolean = location.startsWith("$tree/document/")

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
