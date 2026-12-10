package aa.synk.trackpad

import aa.synk.nativebridge.SynkNative
import aa.synk.ui.Toasts
import android.content.Context
import android.text.Editable
import android.text.TextWatcher
import android.view.KeyEvent
import android.view.inputmethod.BaseInputConnection
import android.view.inputmethod.EditorInfo
import android.view.inputmethod.InputConnection
import android.view.inputmethod.InputConnectionWrapper
import android.widget.EditText

/**
 * Live-streaming remote keyboard input box. Each edit is diffed against a mirror of what the PC
 * already has and sent as backspaces plus replacement text, which covers typing, swipe typing,
 * autocorrect and dictation. Backspace works even when the local box is empty. When a key cannot
 * be sent (no connection), the box goes back to what the PC has and "Not sent" is shown once.
 *
 * The keyboard is told not to learn from this field, since everything typed goes to the PC.
 */
class StreamingKeyEditText(context: Context) : EditText(context) {

    companion object {
        private const val VK_BACK = 0x08
        private const val VK_RETURN = 0x0D
        private const val TRIM_THRESHOLD = 400
        private const val TRIM_KEEP = 24
        private const val MAX_IME_DELETE = 64
        private const val IME_FLAGS =
            EditorInfo.IME_FLAG_NO_EXTRACT_UI or EditorInfo.IME_FLAG_NO_PERSONALIZED_LEARNING
    }

    private val mirror = KeyMirror(object : KeySink {
        override fun backspace(): Boolean = tap(VK_BACK)
        override fun text(text: String): Boolean = report(SynkNative.sendKeyText(text))
    })
    private var suppressSync: Boolean = false
    private var notSentShown: Boolean = false

    init {
        imeOptions = EditorInfo.IME_ACTION_NONE or IME_FLAGS
        setOnKeyListener { _, keyCode, event ->
            if (event.action == KeyEvent.ACTION_DOWN) {
                when (keyCode) {
                    KeyEvent.KEYCODE_ENTER -> {
                        sendEnter()
                        return@setOnKeyListener true
                    }
                    KeyEvent.KEYCODE_DEL -> {
                        if (text.isNullOrEmpty()) {
                            tap(VK_BACK)
                            return@setOnKeyListener true
                        }
                    }
                }
            }
            false
        }

        addTextChangedListener(object : TextWatcher {
            override fun beforeTextChanged(s: CharSequence?, start: Int, count: Int, after: Int) = Unit
            override fun onTextChanged(s: CharSequence?, start: Int, before: Int, count: Int) = Unit

            override fun afterTextChanged(editable: Editable?) {
                if (suppressSync || editable == null) return
                val current = editable.toString()
                if (current == mirror.text) return

                // Return typed on the soft keyboard arrives as a trailing newline.
                if (current.endsWith("\n") && !mirror.text.endsWith("\n")) {
                    if (mirror.apply(current.dropLast(1))) sendEnter() else revertToMirror()
                    return
                }

                if (mirror.apply(current)) trimIfLong(editable) else revertToMirror()
            }
        })
    }

    override fun onCreateInputConnection(outAttrs: EditorInfo): InputConnection? {
        val base = super.onCreateInputConnection(outAttrs) ?: return null
        outAttrs.imeOptions = outAttrs.imeOptions or IME_FLAGS
        return object : InputConnectionWrapper(base, true) {
            override fun deleteSurroundingText(beforeLength: Int, afterLength: Int): Boolean {
                if (beforeLength > 0 && text.isNullOrEmpty()) {
                    repeat(beforeLength.coerceAtMost(MAX_IME_DELETE)) { tap(VK_BACK) }
                    return true
                }
                return super.deleteSurroundingText(beforeLength, afterLength)
            }

            override fun deleteSurroundingTextInCodePoints(beforeLength: Int, afterLength: Int): Boolean {
                if (beforeLength > 0 && text.isNullOrEmpty()) {
                    repeat(beforeLength.coerceAtMost(MAX_IME_DELETE)) { tap(VK_BACK) }
                    return true
                }
                return super.deleteSurroundingTextInCodePoints(beforeLength, afterLength)
            }

            override fun sendKeyEvent(event: KeyEvent): Boolean {
                if (event.action == KeyEvent.ACTION_DOWN && event.keyCode == KeyEvent.KEYCODE_DEL && text.isNullOrEmpty()) {
                    tap(VK_BACK)
                    return true
                }
                if (event.action == KeyEvent.ACTION_DOWN && event.keyCode == KeyEvent.KEYCODE_ENTER) {
                    sendEnter()
                    return true
                }
                return super.sendKeyEvent(event)
            }
        }
    }

    /** Backspace from the toolbar: goes through the normal key path so the mirror stays in sync. */
    fun sendBackspace() {
        dispatchKeyEvent(KeyEvent(KeyEvent.ACTION_DOWN, KeyEvent.KEYCODE_DEL))
        dispatchKeyEvent(KeyEvent(KeyEvent.ACTION_UP, KeyEvent.KEYCODE_DEL))
    }

    fun sendEnter() {
        if (tap(VK_RETURN)) clearLocalBufferSilently() else revertToMirror()
    }

    fun clearLocalBufferSilently() {
        suppressSync = true
        mirror.reset()
        setText("")
        suppressSync = false
    }

    // Brings the box back to what the PC has, so the two never disagree about what is typed.
    private fun revertToMirror() {
        suppressSync = true
        try {
            setText(mirror.text)
            setSelection(mirror.text.length)
        } finally {
            suppressSync = false
        }
    }

    // Drops the oldest words so the box stays small, without resetting the keyboard: only when
    // nothing is being composed, and cut at a space so a word or surrogate pair is never split.
    private fun trimIfLong(editable: Editable) {
        val synced = mirror.text
        if (synced.length <= TRIM_THRESHOLD) return
        if (BaseInputConnection.getComposingSpanStart(editable) != -1) return
        val cut = synced.lastIndexOf(' ', synced.length - TRIM_KEEP) + 1
        if (cut <= 0) return

        suppressSync = true
        try {
            editable.delete(0, cut)
        } finally {
            suppressSync = false
        }
        mirror.reset(editable.toString())
    }

    // Both halves are always sent, so a key-down that got through is never left held on the PC.
    // Returns whether the PC acted on the key (its down half arrived); "Not sent" is shown if
    // either half failed.
    private fun tap(vk: Int): Boolean {
        val key = KeyTap.press({ SynkNative.sendVirtualKey(vk, true) }, { SynkNative.sendVirtualKey(vk, false) })
        report(key.complete)
        return key.performed
    }

    private fun report(sent: Boolean): Boolean {
        if (sent) {
            notSentShown = false
        } else if (!notSentShown) {
            notSentShown = true
            Toasts.show(context, "Not sent")
        }
        return sent
    }
}
