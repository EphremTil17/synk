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

    external fun connectHost(ip: String, port: Int, pairingMode: Boolean)
    external fun respondPairing(approve: Boolean)
    external fun disconnectHost()
    external fun forgetHost(deviceId: String)
    external fun setClipboardReceive(enabled: Boolean)

    // Hot path, safe to call from onTouchEvent.
    external fun sendPointer(dx8: Short, dy8: Short, wheelX: Short, wheelY: Short, eventTimeNanos: Long): Boolean
    external fun setButtons(mask: Int): Boolean

    // Reliable control channel.
    external fun sendKeyText(text: String): Boolean
    external fun sendVirtualKey(vk: Int, isDown: Boolean): Boolean
    external fun sendClipboardText(text: String, sensitive: Boolean): Boolean
    external fun sendImageFd(fd: Int, sizeHint: Long): Boolean
    external fun sendFileFd(fileName: String, fd: Int, sizeHint: Long): Boolean

    const val BUTTON_LEFT = 1
    const val BUTTON_RIGHT = 2
    const val BUTTON_MIDDLE = 4
}
