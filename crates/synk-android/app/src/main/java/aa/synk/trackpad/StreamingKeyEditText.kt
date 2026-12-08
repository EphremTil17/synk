package aa.synk.trackpad

import aa.synk.nativebridge.SynkNative
import android.content.Context
import android.text.Editable
import android.text.TextWatcher
import android.view.KeyEvent
import android.view.inputmethod.EditorInfo
import android.view.inputmethod.InputConnection
import android.view.inputmethod.InputConnectionWrapper
import androidx.appcompat.widget.AppCompatEditText

/**
 * Live-streaming remote keyboard input box.
 *
 * Works seamlessly with:
 * - Individual keystrokes (streams each key immediately as you type)
 * - Gboard / OS speech-to-text dictation (streams dictated bursts automatically)
 * - Swipe typing & autocorrect (diffs common prefix, sends exact backspaces + replacement)
 * - Backspace even when the local preview buffer is empty
 */
class StreamingKeyEditText(context: Context) : AppCompatEditText(context) {

    companion object {
        private const val VK_BACK = 0x08
        private const val VK_RETURN = 0x0D
        private const val TRIM_THRESHOLD = 72
    }

    private var syncedText: String = ""
    private var suppressSync: Boolean = false

    init {
        imeOptions = EditorInfo.IME_ACTION_NONE or EditorInfo.IME_FLAG_NO_EXTRACT_UI
        setOnKeyListener { _, keyCode, event ->
            if (event.action == KeyEvent.ACTION_DOWN) {
                when (keyCode) {
                    KeyEvent.KEYCODE_ENTER -> {
                        sendVkTap(VK_RETURN)
                        clearLocalBufferSilently()
                        return@setOnKeyListener true
                    }
                    KeyEvent.KEYCODE_DEL -> {
                        if (text.isNullOrEmpty()) {
                            sendVkTap(VK_BACK)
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
                if (suppressSync) return
                val current = editable?.toString().orEmpty()
                if (current == syncedText) return

                // Handle newline typed via soft keyboard (e.g., Gboard Return key).
                if (current.endsWith("\n") && !syncedText.endsWith("\n")) {
                    val withoutNewline = current.dropLast(1)
                    streamDiff(syncedText, withoutNewline)
                    sendVkTap(VK_RETURN)
                    clearLocalBufferSilently()
                    return
                }

                streamDiff(syncedText, current)
                syncedText = current

                // Keep the local preview box tidy during long voice dictation without sending backspaces.
                if (syncedText.length > TRIM_THRESHOLD && syncedText.endsWith(" ")) {
                    clearLocalBufferSilently()
                }
            }
        })
    }

    override fun onCreateInputConnection(outAttrs: EditorInfo): InputConnection? {
        val base = super.onCreateInputConnection(outAttrs) ?: return null
        return object : InputConnectionWrapper(base, true) {
            override fun deleteSurroundingText(beforeLength: Int, afterLength: Int): Boolean {
                // Allow pressing Backspace on Gboard even when our local box is already empty.
                if (beforeLength > 0 && text.isNullOrEmpty()) {
                    repeat(beforeLength) { sendVkTap(VK_BACK) }
                    return true
                }
                return super.deleteSurroundingText(beforeLength, afterLength)
            }

            override fun sendKeyEvent(event: KeyEvent): Boolean {
                if (event.action == KeyEvent.ACTION_DOWN && event.keyCode == KeyEvent.KEYCODE_DEL && text.isNullOrEmpty()) {
                    sendVkTap(VK_BACK)
                    return true
                }
                if (event.action == KeyEvent.ACTION_DOWN && event.keyCode == KeyEvent.KEYCODE_ENTER) {
                    sendVkTap(VK_RETURN)
                    clearLocalBufferSilently()
                    return true
                }
                return super.sendKeyEvent(event)
            }
        }
    }

    fun clearLocalBufferSilently() {
        suppressSync = true
        syncedText = ""
        setText("")
        suppressSync = false
    }

    private fun streamDiff(previous: String, current: String) {
        var prefix = 0
        val minLen = minOf(previous.length, current.length)
        while (prefix < minLen && previous[prefix] == current[prefix]) {
            prefix += 1
        }

        val deletions = previous.length - prefix
        if (deletions > 0) {
            repeat(deletions) { sendVkTap(VK_BACK) }
        }

        if (prefix < current.length) {
            val inserted = current.substring(prefix)
            if (inserted.isNotEmpty()) {
                SynkNative.sendKeyText(inserted)
            }
        }
    }

    private fun sendVkTap(vk: Int) {
        SynkNative.sendVirtualKey(vk, true)
        SynkNative.sendVirtualKey(vk, false)
    }
}
