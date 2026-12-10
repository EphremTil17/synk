package aa.synk.trackpad

import java.text.BreakIterator

/** What to send to the PC so its text matches [text] after [backspaces] user-perceived deletions. */
data class KeyEdit(val backspaces: Int, val text: String)

/**
 * Computes the edit that turns `previous` into `current` using the common prefix.
 *
 * The prefix is moved back to a grapheme-cluster boundary of `previous`, so a surrogate pair,
 * a skin-tone or ZWJ emoji sequence is never split, and the backspace count is the number of
 * clusters removed (one per user-perceived character).
 */
object KeyDiff {

    // Everything below U+0300 is a single-char cluster (no combining marks, no surrogates),
    // so a plain length is the cluster count and no BreakIterator is needed.
    private const val SIMPLE_LIMIT = '\u0300'

    fun compute(previous: String, current: String): KeyEdit {
        var prefix = 0
        val minLen = minOf(previous.length, current.length)
        while (prefix < minLen && previous[prefix] == current[prefix]) prefix++

        if (isSimple(previous, prefix)) {
            return KeyEdit(previous.length - prefix, current.substring(prefix))
        }

        val boundaries = BreakIterator.getCharacterInstance()
        boundaries.setText(previous)
        if (!boundaries.isBoundary(prefix)) prefix = boundaries.preceding(prefix)

        var backspaces = 0
        var at = prefix
        while (at < previous.length) {
            at = boundaries.following(at)
            backspaces++
        }
        return KeyEdit(backspaces, current.substring(prefix))
    }

    /** [text] without its last [count] grapheme clusters (the same clusters [compute] counts backspaces in). */
    fun dropClusters(text: String, count: Int): String {
        if (count <= 0) return text
        if (isSimple(text, 0)) return text.substring(0, (text.length - count).coerceAtLeast(0))
        val boundaries = BreakIterator.getCharacterInstance()
        boundaries.setText(text)
        var at = text.length
        repeat(count) {
            if (at > 0) at = boundaries.preceding(at)
        }
        return text.substring(0, at)
    }

    private fun isSimple(text: String, from: Int): Boolean {
        if (from > 0 && text[from - 1] >= SIMPLE_LIMIT) return false
        for (i in from until text.length) {
            if (text[i] >= SIMPLE_LIMIT) return false
        }
        return true
    }
}
