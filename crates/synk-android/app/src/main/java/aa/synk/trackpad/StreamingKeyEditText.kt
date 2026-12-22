package aa.synk.trackpad

import aa.synk.nativebridge.SynkNative
import aa.synk.ui.Toasts
import android.content.Context
import android.graphics.Rect
import android.text.Editable
import android.text.TextWatcher
import android.view.KeyEvent
import android.view.View
import android.view.WindowInsets
import android.view.inputmethod.BaseInputConnection
import android.view.inputmethod.EditorInfo
import android.view.inputmethod.InputConnection
import android.view.inputmethod.InputConnectionWrapper
import android.view.inputmethod.InputMethodManager
import android.widget.EditText

/**
 * Live-streaming remote keyboard input box. Each edit is diffed against a mirror of what the PC
 * already has and sent as backspaces plus replacement text, which covers typing, swipe typing,
 * autocorrect and dictation. Backspace works even when the local box is empty. When a key cannot
 * be sent (no connection), the box goes back to what the PC has and "Not sent" is shown once.
 *
 * What the box shows is only the phone's copy, so it is emptied, with nothing sent to the PC, by the
 * Clear button and whenever the box goes inactive: it loses the focus, the keyboard closes, or the
 * app is left. The next text then starts in an empty box, wherever the PC's cursor is by then.
 *
 * The keyboard learns from this field like from any other, which keeps voice typing available.
 * [privateMode] tells it not to (Gboard then switches to incognito mode, without voice typing).
 */
class StreamingKeyEditText(context: Context) : EditText(context) {

    companion object {
        private const val VK_BACK = 0x08
        private const val VK_RETURN = 0x0D
        private const val MAX_IME_DELETE = 64

        /** The IME options of the box; only [privateMode] asks the keyboard not to learn. */
        fun imeFlags(privateMode: Boolean): Int {
            val base = EditorInfo.IME_ACTION_NONE or EditorInfo.IME_FLAG_NO_EXTRACT_UI
            return if (privateMode) base or EditorInfo.IME_FLAG_NO_PERSONALIZED_LEARNING else base
        }
    }

    /** Not saved; the owner keeps it across screens. Changing it restarts the keyboard so it switches mode at once. */
    var privateMode: Boolean = false
        set(value) {
            if (field == value) return
            field = value
            imeOptions = imeFlags(value)
            context.getSystemService(InputMethodManager::class.java)?.restartInput(this)
        }

    private val mirror = KeyMirror(object : KeySink {
        override fun backspace(): Boolean = tap(VK_BACK)
        override fun text(text: String): Boolean = report(SynkNative.sendKeyText(text))
    })
    private var suppressSync: Boolean = false
    private var notSentShown: Boolean = false
    private var keyboardShown: Boolean = false

    init {
        imeOptions = imeFlags(privateMode)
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
        outAttrs.imeOptions = outAttrs.imeOptions or imeFlags(privateMode)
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

    fun sendEnter() {
        if (tap(VK_RETURN)) clear() else revertToMirror()
    }

    /** Empties the box; what was typed stays on the PC. */
    fun clear() {
        // Setting the text restarts the keyboard, which an empty box does not need.
        if (text.isNullOrEmpty() && mirror.text.isEmpty()) return
        suppressSync = true
        mirror.reset()
        setText("")
        suppressSync = false
    }

    override fun onFocusChanged(focused: Boolean, direction: Int, previouslyFocusedRect: Rect?) {
        super.onFocusChanged(focused, direction, previouslyFocusedRect)
        if (!focused) clear()
    }

    // The Back gesture closes the keyboard and leaves the focus where it is.
    override fun onApplyWindowInsets(insets: WindowInsets): WindowInsets {
        val shown = insets.isVisible(WindowInsets.Type.ime())
        if (keyboardShown && !shown) clear()
        keyboardShown = shown
        return super.onApplyWindowInsets(insets)
    }

    override fun onWindowVisibilityChanged(visibility: Int) {
        super.onWindowVisibilityChanged(visibility)
        if (visibility != View.VISIBLE) clear()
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
    // nothing is being composed (see KeyMirror.trimCut).
    private fun trimIfLong(editable: Editable) {
        val composing = BaseInputConnection.getComposingSpanStart(editable) != -1
        val cut = KeyMirror.trimCut(mirror.text, composing)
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
