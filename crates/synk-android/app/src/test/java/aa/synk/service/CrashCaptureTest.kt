package aa.synk.service

import org.junit.Assert.assertEquals
import org.junit.Assert.assertNull
import org.junit.Assert.assertSame
import org.junit.Assert.assertTrue
import org.junit.Rule
import org.junit.Test
import org.junit.rules.TemporaryFolder
import java.io.File

class CrashCaptureTest {

    @get:Rule
    val temp = TemporaryFolder()

    @Test
    fun anUncaughtExceptionIsWrittenWithVersionCommitAndStackThenTheDefaultHandlerRuns() {
        val file = File(temp.root, "crash.txt")
        val capture = CrashCapture(file) { "Version: 0.5.0 (5)\nCommit: abc123def" }
        assertNull(capture.pending)

        var passedOn: Throwable? = null
        val handler = capture.handler { _, e -> passedOn = e }
        val boom = IllegalStateException("boom")
        val thread = Thread({ throw boom }, "synk-test")
        thread.uncaughtExceptionHandler = handler
        thread.start()
        thread.join()

        assertSame(boom, passedOn)
        val text = file.readText()
        assertTrue(text.contains("Version: 0.5.0 (5)"))
        assertTrue(text.contains("Commit: abc123def"))
        assertTrue(text.contains("Thread: synk-test"))
        assertTrue(text.contains("java.lang.IllegalStateException: boom"))
        assertTrue(text.contains("CrashCaptureTest"))

        // The next start finds it; dismissing deletes it.
        val nextRun = CrashCapture(file) { "" }
        assertEquals(file, nextRun.pending)
        nextRun.dismiss()
        assertNull(nextRun.pending)
    }

    @Test
    fun aFailingHeaderOrWriteStillRunsTheDefaultHandler() {
        val unwritable = File(temp.root, "missing-dir/crash.txt")
        var called = false
        CrashCapture(unwritable) { error("no header") }.handler { _, _ -> called = true }
            .uncaughtException(Thread.currentThread(), RuntimeException())
        assertTrue(called)
    }
}
