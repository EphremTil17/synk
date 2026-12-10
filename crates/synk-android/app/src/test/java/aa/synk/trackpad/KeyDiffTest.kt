package aa.synk.trackpad

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Test

class KeyDiffTest {

    private fun edit(previous: String, current: String) = KeyDiff.compute(previous, current)

    @Test
    fun typingAppendsOnly() {
        assertEquals(KeyEdit(0, "d"), edit("hel", "held"))
        assertEquals(KeyEdit(0, "lo"), edit("hel", "hello"))
    }

    @Test
    fun backspaceDeletesOneCharacter() {
        assertEquals(KeyEdit(1, ""), edit("hello", "hell"))
    }

    @Test
    fun autocorrectReplacesFromTheFirstDifference() {
        assertEquals(KeyEdit(3, "he "), edit("teh ", "the "))
    }

    @Test
    fun noChangeIsEmpty() {
        assertEquals(KeyEdit(0, ""), edit("same", "same"))
    }

    @Test
    fun insertingAnEmojiSendsTheWholePair() {
        val result = edit("hi ", "hi \uD83D\uDE00")
        assertEquals(KeyEdit(0, "\uD83D\uDE00"), result)
    }

    @Test
    fun deletingAnEmojiIsOneBackspaceNotTwo() {
        assertEquals(KeyEdit(1, ""), edit("ab\uD83D\uDE00", "ab"))
        assertEquals(KeyEdit(1, ""), edit("\uD83D\uDE00", ""))
    }

    @Test
    fun swappingEmojiSharingAHighSurrogateNeverSplitsAPair() {
        // U+1F600 and U+1F603 both start with the high surrogate D83D.
        val result = edit("x\uD83D\uDE00", "x\uD83D\uDE03")
        assertEquals(KeyEdit(1, "\uD83D\uDE03"), result)
        assertFalse(Character.isLowSurrogate(result.text.first()))
    }

    @Test
    fun deleteAcrossASurrogateBoundaryNeverEmitsAHalfPair() {
        // Two emoji in a row; the second one is removed.
        val previous = "\uD83D\uDE00\uD83D\uDE03"
        val result = edit(previous, "\uD83D\uDE00")
        assertEquals(KeyEdit(1, ""), result)

        // Replacing the first emoji with another that shares its high surrogate.
        val replaced = edit(previous, "\uD83D\uDE01\uD83D\uDE03")
        assertEquals(KeyEdit(2, "\uD83D\uDE01\uD83D\uDE03"), replaced)
        assertFalse(Character.isLowSurrogate(replaced.text.first()))
    }

    @Test
    fun deletingAZwjFamilyEmojiIsOneBackspace() {
        val family = "\uD83D\uDC68\u200D\uD83D\uDC69\u200D\uD83D\uDC67"
        assertEquals(KeyEdit(1, ""), edit("a$family", "a"))
        assertEquals(KeyEdit(1, ""), edit(family, ""))
    }

    @Test
    fun removingASkinToneRedoesTheWholeEmoji() {
        val thumbsUpMedium = "\uD83D\uDC4D\uD83C\uDFFD"
        val thumbsUp = "\uD83D\uDC4D"
        // One user-perceived character is deleted, then the plain emoji is typed again.
        assertEquals(KeyEdit(1, thumbsUp), edit(thumbsUpMedium, thumbsUp))
    }

    @Test
    fun combiningAccentIsPartOfItsBaseCharacter() {
        val decomposed = "e\u0301"
        assertEquals(KeyEdit(1, ""), edit("a$decomposed", "a"))
        assertEquals(KeyEdit(1, "e"), edit(decomposed, "e"))
    }

    @Test
    fun deletingAFlagIsOneBackspace() {
        val flag = "\uD83C\uDDFA\uD83C\uDDF8"
        assertEquals(KeyEdit(1, ""), edit("hi$flag", "hi"))
    }
}
