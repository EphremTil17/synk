package aa.synk.ui

import aa.synk.files.SynkTransferHub
import aa.synk.files.TransferAction
import aa.synk.files.TransferState
import android.content.ContentResolver
import android.content.ContentUris
import android.content.ContentValues
import android.os.Bundle
import android.os.Environment
import android.os.Handler
import android.os.Looper
import android.os.ParcelFileDescriptor
import android.provider.MediaStore
import android.util.Log
import org.json.JSONObject
import java.io.File
import java.security.SecureRandom
import java.util.concurrent.Executors

/**
 * Debug builds only: device checks of deleting, on the real hub and without bringing the app
 * forward, with test files named `synkdel-test-*` that it creates and removes. Run with
 * `adb shell am broadcast -n aa.wirebird.synk.debug/aa.synk.ui.SeedReceiver --es synk.seed <command>` (only
 * the shell holds the DUMP permission the receiver asks for), and read `adb logcat -s SynkSeed`.
 * Commands:
 *
 * - `seed`: three received files and a received folder (a file, `sub/` with a file and
 *   `sub/deeper/` with one, and an empty `empty/`) in Download/Synk, fed through the hub as engine
 *   events, and two cancelled sends of `Download/synkdel-test-original-*.txt`.
 * - `plan:a,b`, `delete:a,b`, `remove:a,b`, `folder:a`: the hub's plan, delete, Remove from list and
 *   containing folder for the rows named, or with the ids, a, b.
 * - `undo`, `list`, and `clean` (every test file, trashed or not, its directories and rows).
 */
object Seed {
    private const val TAG = "SynkSeed"
    private const val PREFIX = "synkdel-test"
    private const val FOLDER = "$PREFIX-folder"
    private val io = Executors.newSingleThreadExecutor()
    private val main = Handler(Looper.getMainLooper())
    private val random = SecureRandom()

    fun run(hub: SynkTransferHub, resolver: ContentResolver, command: String) {
        val names = command.substringAfter(':', "").split(',').filter { it.isNotEmpty() }
        when (command.substringBefore(':')) {
            "seed" -> io.execute { seed(hub, resolver) }
            "plan" -> log("plan ${hub.planDelete(ids(hub, names))}")
            "delete" -> hub.delete(ids(hub, names)) { log("deleted $it") }
            "remove" -> hub.remove(ids(hub, names))
            "undo" -> hub.undoTrash { log("undo: all back=$it") }
            "folder" -> ids(hub, names).forEach { id ->
                log("row ${hub.rows().first { it.id == id }.uri} containing ${hub.containingFolder(id)}")
            }
            "list" -> hub.rows().filter { it.name.startsWith(PREFIX) }.forEach { log("${it.id} ${it.name} ${it.state} out=${it.outgoing} uri=${it.uri}") }
            "clean" -> io.execute { clean(hub, resolver) }
        }
    }

    private fun ids(hub: SynkTransferHub, names: List<String>) = hub.rows().filter { it.name in names || it.id in names }.map { it.id }

    private fun seed(hub: SynkTransferHub, resolver: ContentResolver) {
        val singles = listOf("$PREFIX-photo.jpg", "$PREFIX-notes.txt", "$PREFIX-gone.txt").map { name -> name to save(hub, name) }
        val files = listOf("$FOLDER/a.txt", "$FOLDER/sub/b.txt", "$FOLDER/sub/deeper/c.txt").map { "Folders/$it" }
        val saved = files.map { it to save(hub, it) }
        val dirs = listOf("$FOLDER/sub/deeper", "$FOLDER/sub", "$FOLDER/empty").map { "Folders/$it" }
        dirs.forEach { hub.store.makeDir(it, 0L) }
        val originals = (1..2).mapNotNull { original(resolver, "$PREFIX-original-$it.txt") }
        main.post {
            for ((name, uri) in singles) {
                val id = random.nextLong() ushr 1
                hub.onEngineEvent(incoming(id, name, name, false, "", 0, 0L))
                hub.onEngineEvent(status(id, uri))
            }
            val group = key()
            val ids = (files + dirs).map { random.nextLong() ushr 1 }
            (files + dirs).forEachIndexed { i, path ->
                hub.onEngineEvent(incoming(ids[i], path.substringAfterLast('/'), path, i >= files.size, group, files.size, 3L * files.size, FOLDER))
            }
            saved.forEachIndexed { i, (_, uri) -> hub.onEngineEvent(status(ids[i], uri)) }
            dirs.indices.forEach { hub.onEngineEvent(status(ids[files.size + it], "")) }
            hub.sendDocuments(originals)
            // Not paired, so the sends wait; cancelled, they are finished sent rows.
            main.postDelayed({
                hub.rows().filter { it.outgoing && it.name.startsWith(PREFIX) && it.state == TransferState.QUEUED }.forEach { hub.act(it.id, TransferAction.CANCEL) }
                log("seeded")
            }, 1_500)
        }
    }

    private fun save(hub: SynkTransferHub, relPath: String): String {
        val location = hub.store.createPartial(relPath)
        ParcelFileDescriptor.AutoCloseOutputStream(ParcelFileDescriptor.adoptFd(hub.store.openPartial(location))).use { it.write("abc".toByteArray()) }
        return hub.store.publish(location, relPath, 0L).also { log("saved $relPath at $it") }
    }

    private fun original(resolver: ContentResolver, name: String): android.net.Uri? {
        val values = ContentValues().apply {
            put(MediaStore.MediaColumns.DISPLAY_NAME, name)
            put(MediaStore.MediaColumns.MIME_TYPE, "text/plain")
            put(MediaStore.MediaColumns.RELATIVE_PATH, "${Environment.DIRECTORY_DOWNLOADS}/")
        }
        return resolver.insert(MediaStore.Downloads.getContentUri(MediaStore.VOLUME_EXTERNAL_PRIMARY), values)?.also { uri ->
            resolver.openOutputStream(uri)?.use { it.write("original".toByteArray()) }
        }
    }

    private fun incoming(id: Long, name: String, path: String, directory: Boolean, group: String, files: Int, bytes: Long, folder: String = "") =
        JSONObject()
            .put("type", "IncomingTransfer").put("transfer_id", id).put("file_key", key()).put("directory", directory)
            .put("name", name).put("path", path).put("category", if (name.endsWith(".jpg")) "pictures" else "other")
            .put("size", if (directory) 0 else 3).put("resumable_bytes", 0).put("group_key", group).put("group_folder", folder)
            .put("group_files", files).put("group_bytes", bytes)

    private fun status(id: Long, uri: String) = JSONObject()
        .put("type", "TransferStatus").put("incoming", true).put("transfer_id", id).put("state", "done")
        .put("reason", "").put("by_peer", false).put("uri", uri)

    private fun key(): String = ByteArray(16).also(random::nextBytes).joinToString("") { "%02x".format(it) }

    /** Every test file this app saved (trashed ones too), the test folder's directories, and the test rows. */
    @Suppress("DEPRECATION")
    private fun clean(hub: SynkTransferHub, resolver: ContentResolver) {
        val downloads = MediaStore.Downloads.getContentUri(MediaStore.VOLUME_EXTERNAL_PRIMARY)
        val args = Bundle().apply {
            putString(ContentResolver.QUERY_ARG_SQL_SELECTION, "${MediaStore.MediaColumns.RELATIVE_PATH} LIKE ? OR ${MediaStore.MediaColumns.DISPLAY_NAME} LIKE ?")
            putStringArray(ContentResolver.QUERY_ARG_SQL_SELECTION_ARGS, arrayOf("%/$PREFIX%", "$PREFIX%"))
            putInt(MediaStore.QUERY_ARG_MATCH_TRASHED, MediaStore.MATCH_INCLUDE)
        }
        val found = ArrayList<Long>()
        resolver.query(downloads, arrayOf(MediaStore.MediaColumns._ID), args, null)?.use { while (it.moveToNext()) found += it.getLong(0) }
        val trashedToo = Bundle().apply { putInt(MediaStore.QUERY_ARG_MATCH_TRASHED, MediaStore.MATCH_INCLUDE) }
        found.forEach { resolver.delete(ContentUris.withAppendedId(downloads, it), trashedToo) }
        val folders = File(Environment.getExternalStoragePublicDirectory(Environment.DIRECTORY_DOWNLOADS), "Synk/Folders")
        val tests = folders.listFiles().orEmpty().filter { it.name.startsWith(PREFIX) }
        tests.forEach { dir -> dir.walkBottomUp().filter { it.isDirectory }.forEach { it.delete() } }
        log("clean: deleted ${found.size} entries, test folders left=${tests.count { it.exists() }}")
        main.post { hub.remove(hub.rows().filter { it.name.startsWith(PREFIX) }.map { it.id }) }
    }

    private fun log(text: String) {
        Log.i(TAG, text)
    }
}
