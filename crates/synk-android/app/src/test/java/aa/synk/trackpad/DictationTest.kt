package aa.synk.trackpad

import org.junit.Assert.assertEquals
import org.junit.Assert.assertTrue
import org.junit.Test

/** Voice typing rewrites its composing region in big jumps; the PC must end up with the final text. */
class DictationTest {

    private class Pc {
        val screen = StringBuilder()
        val log = mutableListOf<String>()

        val mirror = KeyMirror(object : KeySink {
            override fun backspace(): Boolean {
                if (screen.isNotEmpty()) screen.setLength(screen.length - 1)
                log += "<BS>"
                return true
            }

            override fun text(text: String): Boolean {
                screen.append(text)
                log += text
                return true
            }
        })
    }

    @Test
    fun aGrowingPhraseSendsOnlyTheAppendedText() {
        val pc = Pc()
        pc.mirror.apply("hello")
        pc.mirror.apply("hello world")
        pc.mirror.apply("hello world how are you")
        assertEquals(listOf("hello", " world", " how are you"), pc.log)
        assertEquals("hello world how are you", pc.screen.toString())
    }

    @Test
    fun aRevisedEarlierWordBacksUpOnlyToTheFirstDifferingCharacter() {
        val pc = Pc()
        pc.mirror.apply("recognize speech")
        pc.log.clear()
        pc.mirror.apply("recognise speech")
        // "ze speech" is 9 chars past the common prefix "recogni".
        assertEquals(List(9) { "<BS>" } + "se speech", pc.log)
        assertEquals("recognise speech", pc.screen.toString())
    }

    @Test
    fun aFinalRewriteLeavesThePcWithExactlyTheFinalText() {
        val pc = Pc()
        pc.mirror.apply("um so")
        pc.mirror.apply("um so I think")
        pc.mirror.apply("um so I think we should go")
        pc.mirror.apply("So I think we should go.")
        assertEquals("So I think we should go.", pc.screen.toString())
        assertEquals("So I think we should go.", pc.mirror.text)
    }

    @Test
    fun trimmingALongDictationKeepsThePcEqualToTheLogicalText() {
        val pc = Pc()
        var box = ""
        var logical = ""
        var trims = 0
        repeat(150) { i ->
            val word = "word$i "
            box += word
            logical += word
            assertTrue(pc.mirror.apply(box))
            val cut = KeyMirror.trimCut(pc.mirror.text, composing = false)
            if (cut > 0) {
                box = box.substring(cut)
                pc.mirror.reset(box)
                trims++
            }
        }
        assertTrue("the dictation crossed the trim threshold", trims > 0)
        assertTrue(box.length < logical.length)

        // The last word is still revisable after trims, and the PC follows.
        box = box.removeSuffix("word149 ") + "final "
        logical = logical.removeSuffix("word149 ") + "final "
        assertTrue(pc.mirror.apply(box))
        assertEquals(logical, pc.screen.toString())
    }

    @Test
    fun nothingIsTrimmedWhileTheKeyboardIsComposing() {
        val long = "word ".repeat(200)
        assertEquals(0, KeyMirror.trimCut(long, composing = true))
        assertTrue(KeyMirror.trimCut(long, composing = false) > 0)
    }

    @Test
    fun shortTextAndTextWithoutASpaceAreNeverTrimmed() {
        assertEquals(0, KeyMirror.trimCut("short dictation", composing = false))
        assertEquals(0, KeyMirror.trimCut("x".repeat(1000), composing = false))
    }

    @Test
    fun theTrimCutLandsJustAfterASpaceAndKeepsAFreshTail() {
        val text = "word ".repeat(200)
        val cut = KeyMirror.trimCut(text, composing = false)
        assertEquals(' ', text[cut - 1])
        assertTrue(text.length - cut >= 24)
    }
}
