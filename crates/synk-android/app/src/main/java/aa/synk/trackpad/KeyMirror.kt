package aa.synk.trackpad

/** Where [KeyMirror] sends keys. Both calls return whether the PC received the key. */
interface KeySink {
    fun backspace(): Boolean
    fun text(text: String): Boolean
}

/** The outcome of one key press whose down and up halves are sent separately. */
class KeyTap(val performed: Boolean, val complete: Boolean) {

    companion object {
        /** The PC acts on the key-down, so a press whose up half failed was still performed. */
        inline fun press(down: () -> Boolean, up: () -> Boolean): KeyTap {
            val downSent = down()
            val upSent = up()
            return KeyTap(performed = downSent, complete = downSent && upSent)
        }
    }
}

/**
 * What the PC has typed from the input box. [apply] sends the edit that turns the mirror into
 * the box's new text. The mirror follows what the PC actually received: after a failure partway
 * through an edit it holds the text left by the keys that did get through, so a later backspace
 * never deletes PC text the phone did not type.
 */
class KeyMirror(private val sink: KeySink) {

    var text: String = ""
        private set

    /**
     * Sends the edit to [current]. Returns false when a key was not sent; the caller then
     * reverts the box to [text]. A paste split into several frames by the engine can have been
     * partly delivered before a failing frame; the mirror then assumes none of it arrived.
     */
    fun apply(current: String): Boolean {
        val edit = KeyDiff.compute(text, current)
        var deleted = 0
        while (deleted < edit.backspaces && sink.backspace()) deleted++
        text = KeyDiff.dropClusters(text, deleted)
        if (deleted < edit.backspaces) return false
        if (edit.text.isNotEmpty() && !sink.text(edit.text)) return false
        text = current
        return true
    }

    /** Forgets everything or, after the box was trimmed, adopts its new content without sending. */
    fun reset(newText: String = "") {
        text = newText
    }
}
