package aa.synk.nativebridge

import aa.synk.files.SaveStore
import androidx.annotation.Keep

/**
 * The file access the Rust engine calls back into (`synk-ffi` `jni_storage.rs`), by these exact
 * names and signatures, from its own threads. Kept by name through minification.
 */
@Keep
class NativeFiles(private val store: SaveStore) {

    /** Free bytes where files are saved; -1 when unknown. */
    @Keep
    fun freeBytes(): Long = store.freeBytes()

    /** A new pending partial for [relPath]; its location, or "" on failure. */
    @Keep
    fun createPartial(relPath: String): String = store.createPartial(relPath)

    /** A detached read-write descriptor of a partial, or -1. */
    @Keep
    fun openPartial(location: String): Int = store.openPartial(location)

    @Keep
    fun deletePartial(location: String) = store.deletePartial(location)

    /** The published file's URI, or "" on failure. */
    @Keep
    fun publish(location: String, relPath: String, mtimeMs: Long): String = store.publish(location, relPath, mtimeMs)

    @Keep
    fun makeDir(relPath: String, mtimeMs: Long): Boolean = store.makeDir(relPath, mtimeMs)

    @Keep
    fun exists(relPath: String): Boolean = store.exists(relPath)

    /** A detached read-only descriptor of a file to send, or -1. */
    @Keep
    fun openRead(uri: String): Int = store.openRead(uri)
}
