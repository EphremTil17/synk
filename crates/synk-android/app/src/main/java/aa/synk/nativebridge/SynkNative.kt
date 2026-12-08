package aa.synk.nativebridge

/**
 * Thin JNI gateway to `libsynk_ffi.so` (shared Rust core).
 *
 * Every method maps 1:1 to `crates/synk-ffi/src/jni_bridge.rs`.
 */
object SynkNative {
    init {
        System.loadLibrary("synk_ffi")
    }

    external fun initEngine(dataDir: String, deviceName: String): Boolean
    external fun setDebugLogging(enabled: Boolean): Boolean
    external fun exportBugReport(): String
    external fun getSnapshotJson(): String
    external fun waitNextEventJson(): String

    external fun connectHost(ip: String, port: Int, pairingMode: Boolean)
    external fun respondPairing(approve: Boolean)
    external fun disconnectHost()
    external fun forgetHost(deviceId: String)

    // Zero-allocation UDP hot path (safe to call directly from onTouchEvent)
    external fun sendPointerDelta(dx: Short, dy: Short, scrollX: Short, scrollY: Short): Boolean

    // Reliable mTLS 1.3 control actions
    external fun sendMouseButton(actionCode: Int): Boolean
    external fun sendKeyText(text: String): Boolean
    external fun sendVirtualKey(vk: Int, isDown: Boolean): Boolean
    external fun sendClipboardText(text: String, isOtp: Boolean): Boolean
    external fun sendClipboardImage(data: ByteArray): Boolean
    external fun sendFileBytes(fileName: String, data: ByteArray): Boolean
    external fun sendPing(): Boolean

    const val BTN_LEFT_DOWN = 1
    const val BTN_LEFT_UP = 2
    const val BTN_RIGHT_DOWN = 3
    const val BTN_RIGHT_UP = 4
    const val BTN_MIDDLE_DOWN = 5
    const val BTN_MIDDLE_UP = 6
}
