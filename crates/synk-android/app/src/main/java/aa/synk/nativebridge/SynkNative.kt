package aa.synk.nativebridge

/**
 * JNI gateway to `libsynk_ffi.so` (shared Rust core). Every `external fun` here is one
 * exported function of the Rust bridge; there are no other native entry points.
 */
object SynkNative {
    init {
        System.loadLibrary("synk_ffi")
    }

    external fun initEngine(dataDir: String, cacheDir: String, deviceName: String): Boolean
    external fun shutdownEngine()
    external fun setDebugLogging(enabled: Boolean): Boolean
    external fun exportBugReport(): String
    external fun getSnapshotJson(): String
    external fun waitNextEventJson(): String

    external fun connectHost(ip: String, port: Int, pairingMode: Boolean, userInitiated: Boolean): Long
    external fun cancelPairingAttempt(generation: Long)
    external fun respondPairing(approve: Boolean)
    external fun disconnectHost()
    external fun forgetHost(deviceId: String)
    external fun setClipboardReceive(enabled: Boolean)

    // Hot path, safe to call from onTouchEvent. `modifiers` bit 0 (MODIFIER_CTRL) holds Ctrl on the
    // PC for this packet's wheel (pinch to zoom); other bits must be 0.
    external fun sendPointer(
        dx8: Short,
        dy8: Short,
        wheelX: Short,
        wheelY: Short,
        eventTimeNanos: Long,
        modifiers: Int,
    ): Boolean
    external fun setButtons(mask: Int): Boolean

    // Reliable control channel.
    external fun sendKeyText(text: String): Boolean
    external fun sendVirtualKey(vk: Int, isDown: Boolean): Boolean
    external fun sendClipboardText(text: String, sensitive: Boolean): Boolean
    external fun sendImageFd(fd: Int, sizeHint: Long): Boolean

    // Files and folders, both ways.
    external fun setFileStore(files: NativeFiles)
    external fun setFilesReceive(enabled: Boolean)
    external fun sendItem(
        transferId: Long,
        directory: Boolean,
        toClipboard: Boolean,
        fileKey: String,
        name: String,
        uri: String,
        size: Long,
        mtimeMs: Long,
        groupKey: String,
        groupFolder: String,
        groupFiles: Long,
        groupBytes: Long,
    ): Boolean
    external fun stopTransfer(transferId: Long, incoming: Boolean, keep: Boolean): Boolean
    external fun stopGroup(groupKey: String, incoming: Boolean, keep: Boolean): Boolean

    /** Ask the PC to resume (1), retry (2) or cancel (3) the file or folder [key] it sends. */
    external fun askTransfer(key: String, wholeGroup: Boolean, action: Int): Boolean

    /** The incoming folder [groupKey] is done or cancelled: free its name, keep it for late directories. */
    external fun finishGroup(groupKey: String)

    /** Delete what is kept for a resume of the file [key] (the folder [key] when [wholeGroup]); needs no PC. */
    external fun discardKept(key: String, wholeGroup: Boolean)

    /** Tell the PC this phone no longer has the file or folder [key] it asked about. */
    external fun answerUnavailable(key: String, wholeGroup: Boolean, reason: String): Boolean

    /** Where the partials kept for a resume are, one per line; null while the engine is not running. */
    external fun keptPartials(): String?

    /** The category key (`videos`, ..., `other`) of a file called [name], from synk-core's table. */
    external fun categoryOf(name: String): String

    const val BUTTON_LEFT = 1
    const val BUTTON_RIGHT = 2
    const val BUTTON_MIDDLE = 4
    const val MODIFIER_CTRL = 1
}
