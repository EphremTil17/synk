package aa.synk.trackpad

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test

class KeyMirrorTest {

    private class Rig {
        var accepting = true
        var failAfter = Int.MAX_VALUE
        val log = mutableListOf<String>()

        val mirror = KeyMirror(object : KeySink {
            override fun backspace(): Boolean = send("<BS>")
            override fun text(text: String): Boolean = send(text)
        })

        private fun send(what: String): Boolean {
            if (!accepting || failAfter-- <= 0) return false
            log += what
            return true
        }
    }

    @Test
    fun aSuccessfulEditMovesTheMirrorAndSendsOnlyTheDifference() {
        val rig = Rig()
        assertTrue(rig.mirror.apply("hello"))
        assertTrue(rig.mirror.apply("help"))
        assertEquals("help", rig.mirror.text)
        assertEquals(listOf("hello", "<BS>", "<BS>", "p"), rig.log)
    }

    @Test
    fun aFailedSendLeavesTheMirrorAlone() {
        val rig = Rig()
        rig.accepting = false
        assertFalse(rig.mirror.apply("hello"))
        assertEquals("", rig.mirror.text)
        assertTrue(rig.log.isEmpty())
    }

    @Test
    fun laterBackspacesNeverCoverTextThePcDidNotReceive() {
        val rig = Rig()
        rig.accepting = false
        rig.mirror.apply("hello")

        rig.accepting = true
        // The box was reverted to the mirror (empty); the next edit is diffed against that.
        assertTrue(rig.mirror.apply("a"))
        assertEquals(listOf("a"), rig.log)
        assertTrue(rig.mirror.apply(""))
        assertEquals(listOf("a", "<BS>"), rig.log)
    }

    @Test
    fun aFailureInTheTextAfterBackspacesLeavesTheMirrorAtWhatThePcHas() {
        val rig = Rig()
        rig.mirror.apply("teh")
        rig.log.clear()
        rig.failAfter = 2
        assertFalse(rig.mirror.apply("the "))
        assertEquals(listOf("<BS>", "<BS>"), rig.log)
        assertEquals("t", rig.mirror.text)

        // Deleting what the box was reverted to never reaches into text the phone did not type.
        rig.failAfter = Int.MAX_VALUE
        rig.log.clear()
        assertTrue(rig.mirror.apply(""))
        assertEquals(listOf("<BS>"), rig.log)
        assertEquals("", rig.mirror.text)
    }

    @Test
    fun backspacesThatFailPartwayLeaveTheMirrorAtThePrefixThePcStillHas() {
        val rig = Rig()
        rig.mirror.apply("abcd")
        rig.log.clear()
        rig.failAfter = 1
        assertFalse(rig.mirror.apply("a"))
        assertEquals(listOf("<BS>"), rig.log)
        assertEquals("abc", rig.mirror.text)
    }

    @Test
    fun partialBackspacesCountWholeEmojiClusters() {
        val rig = Rig()
        val family = "\uD83D\uDC68\u200D\uD83D\uDC69\u200D\uD83D\uDC67"
        rig.mirror.apply("a" + family + "b")
        rig.log.clear()
        rig.failAfter = 1
        assertFalse(rig.mirror.apply("a"))
        assertEquals("a" + family, rig.mirror.text)
    }

    @Test
    fun aTapWhoseKeyUpFailedWasStillPerformedByThePc() {
        val partly = KeyTap.press({ true }, { false })
        assertTrue(partly.performed)
        assertFalse(partly.complete)
        val whole = KeyTap.press({ true }, { true })
        assertTrue(whole.performed && whole.complete)
        val none = KeyTap.press({ false }, { false })
        assertFalse(none.performed)
        assertFalse(none.complete)
    }

    @Test
    fun aBackspaceWhoseKeyUpFailedMovesTheMirror() {
        var downs = 0
        val mirror = KeyMirror(object : KeySink {
            override fun backspace(): Boolean = KeyTap.press({ ++downs <= 1 }, { false }).performed
            override fun text(text: String): Boolean = true
        })
        mirror.reset("abc")
        assertFalse(mirror.apply(""))
        assertEquals("ab", mirror.text)
    }
    fun resetAdoptsTrimmedTextWithoutSending() {
        val rig = Rig()
        rig.mirror.apply("one two three")
        rig.log.clear()
        rig.mirror.reset("three")
        assertEquals("three", rig.mirror.text)
        assertTrue(rig.log.isEmpty())
        rig.mirror.reset()
        assertEquals("", rig.mirror.text)
    }

    @Test
    fun aLongPasteIsSentWholeWithoutAKotlinLimit() {
        val rig = Rig()
        val paste = "x".repeat(100_000)
        assertTrue(rig.mirror.apply(paste))
        assertEquals(listOf(paste), rig.log)
    }
}
