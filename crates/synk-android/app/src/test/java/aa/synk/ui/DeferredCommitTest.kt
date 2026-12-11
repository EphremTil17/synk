package aa.synk.ui

import org.junit.Assert.assertEquals
import org.junit.Test

class DeferredCommitTest {

    private val frame = ArrayList<() -> Unit>()
    private val committed = ArrayList<String>()
    private val deferred = DeferredCommit<String>(post = { frame += it }, commit = { committed += it })

    private fun runFrame() {
        val due = frame.toList()
        frame.clear()
        due.forEach { it() }
    }

    @Test
    fun nothingCommitsUntilTheNextFrame() {
        deferred.request("a")
        assertEquals(emptyList<String>(), committed)
        runFrame()
        assertEquals(listOf("a"), committed)
    }

    @Test
    fun g8SeveralRequestsInOneFrameCommitOnlyTheLast() {
        deferred.request("a")
        deferred.request("b")
        deferred.request("c")
        assertEquals(1, frame.size)
        runFrame()
        assertEquals(listOf("c"), committed)
    }

    @Test
    fun g8AStaleCommitNeverRunsAfterANewerDirectChange() {
        deferred.request("devices")
        deferred.cancel()
        runFrame()
        assertEquals(emptyList<String>(), committed)
    }

    @Test
    fun aRequestAfterACancelStillCommitsExactlyOnce() {
        deferred.request("a")
        deferred.cancel()
        deferred.request("b")
        runFrame()
        assertEquals(listOf("b"), committed)
    }

    @Test
    fun laterFramesCommitLaterRequests() {
        deferred.request("a")
        runFrame()
        deferred.request("b")
        runFrame()
        assertEquals(listOf("a", "b"), committed)
    }

    @Test
    fun aTwoFramePostCommitsNothingInTheFirstFrame() {
        val slow = DeferredCommit<String>(post = { run -> frame += { frame += run } }, commit = { committed += it })
        slow.request("a")
        slow.request("b")
        runFrame()
        assertEquals(emptyList<String>(), committed)
        runFrame()
        assertEquals(listOf("b"), committed)
    }
}
