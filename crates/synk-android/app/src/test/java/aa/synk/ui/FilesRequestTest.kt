package aa.synk.ui

import android.content.Intent
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test

class FilesRequestTest {

    private val request = FilesRequest()

    @Test
    fun aNotificationsTapAsksForFilesOnce() {
        request.launched(FilesRequest.ACTION, Intent.FLAG_ACTIVITY_NEW_TASK)
        assertTrue(request.take())
        assertFalse("the next resume stays on the user's tab", request.take())
    }

    @Test
    fun theSameNotificationIntentAsksAgainWhenTappedAgain() {
        repeat(2) {
            request.launched(FilesRequest.ACTION, 0)
            assertTrue(request.take())
        }
    }

    @Test
    fun otherLaunchesDoNotAsk() {
        for (action in listOf(null, Intent.ACTION_MAIN)) {
            request.launched(action, 0)
            assertFalse(request.take())
        }
    }

    @Test
    fun anOldIntentHandedBackDoesNotAsk() {
        request.launched(FilesRequest.ACTION, 0, recreated = true)
        assertFalse("recreated", request.take())
        request.launched(FilesRequest.ACTION, Intent.FLAG_ACTIVITY_NEW_TASK or Intent.FLAG_ACTIVITY_LAUNCHED_FROM_HISTORY)
        assertFalse("reopened from Recents", request.take())
    }

    @Test
    fun aNewerLaunchReplacesOneStillWaitingForTheUnlock() {
        request.launched(FilesRequest.ACTION, 0)
        request.launched(Intent.ACTION_MAIN, 0)
        assertFalse(request.take())
    }
}
