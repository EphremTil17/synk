package aa.synk.trackpad

import android.view.inputmethod.EditorInfo
import org.junit.Assert.assertEquals
import org.junit.Assert.assertTrue
import org.junit.Test

class StreamingKeyEditTextTest {

    @Test
    fun theKeyboardMayLearnByDefaultSoVoiceTypingStaysAvailable() {
        assertEquals(0, StreamingKeyEditText.imeFlags(privateMode = false) and EditorInfo.IME_FLAG_NO_PERSONALIZED_LEARNING)
    }

    @Test
    fun privateModeAsksTheKeyboardNotToLearn() {
        val flags = StreamingKeyEditText.imeFlags(privateMode = true)
        assertTrue(flags and EditorInfo.IME_FLAG_NO_PERSONALIZED_LEARNING != 0)
    }

    @Test
    fun bothModesHideTheExtractedFullScreenUi() {
        assertTrue(StreamingKeyEditText.imeFlags(false) and EditorInfo.IME_FLAG_NO_EXTRACT_UI != 0)
        assertTrue(StreamingKeyEditText.imeFlags(true) and EditorInfo.IME_FLAG_NO_EXTRACT_UI != 0)
    }
}
