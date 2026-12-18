package aa.synk.trackpad

import aa.synk.nativebridge.SynkNative

/** The six media and volume keys of the trackpad page's media controls row, with their Windows virtual-key codes. */
enum class MediaKey(val label: String, val vk: Int) {
    PREVIOUS("Previous track", 0xB1),
    PLAY_PAUSE("Play or pause", 0xB3),
    NEXT("Next track", 0xB0),
    VOLUME_DOWN("Volume down", 0xAE),
    MUTE("Mute", 0xAD),
    VOLUME_UP("Volume up", 0xAF),
}

/** Where a media controls button press goes. */
object MediaKeys {

    /** Taps [key] on the PC (down then up, both always sent) through [sendKey], which returns whether the PC got it. */
    fun send(key: MediaKey, sendKey: (vk: Int, isDown: Boolean) -> Boolean = SynkNative::sendVirtualKey): KeyTap =
        KeyTap.press({ sendKey(key.vk, true) }, { sendKey(key.vk, false) })
}
