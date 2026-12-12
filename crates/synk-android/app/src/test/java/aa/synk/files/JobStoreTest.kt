package aa.synk.files

import org.junit.Assert.assertEquals
import org.junit.Assert.assertTrue
import org.junit.Test

class JobStoreTest {

    @Test
    fun jobsAndEntriesSurviveARoundTripIncludingAwkwardText() {
        val job = Job("t-9", true, "Tab\there %0A\nnew", Category.FOLDERS, "g1", 2, 300L, "Desk", 1234L).apply {
            state = TransferState.PAUSED
            reason = null
            uri = "content://x/%25"
            source = "content://tree"
            note = "note"
            place = "Folders/Trip"
            location = "Download/Synk/Folders/Trip"
            finishedAt = 99L
            pendingAsk = "cancel"
            replaced = true
            add(
                Entry("sub/a b.txt", "content://d/1", 100L, 7L, false, "k1", transient = true).apply {
                    progress = 40L
                    failed = "Could not read"
                },
            )
            add(Entry("sub", "", 0L, 0L, true, "k2").apply { done = true })
            add(Entry("shot.jpg", "content://d/2", 9L, 0L, false, "k3", toClipboard = true))
            add(
                Entry("in.jpg", "", 3L, 0L, false, "k4").apply {
                    done = true
                    saved = "content://tree/document/in.jpg"
                    stamp = "3:111"
                },
            )
        }
        val (jobs, next) = JobStore.decode(JobStore.encode(listOf(job), 10L))
        assertEquals(10L, next)
        val back = jobs.single()
        assertEquals(job.name, back.name)
        assertEquals(TransferState.PAUSED, back.state)
        assertEquals(null, back.reason)
        assertEquals("content://x/%25", back.uri)
        assertEquals("content://tree", back.source)
        assertEquals("note", back.note)
        assertEquals("Folders/Trip", back.place)
        assertEquals("Download/Synk/Folders/Trip", back.location)
        assertEquals(99L, back.finishedAt)
        assertEquals("an ask made offline survives a restart", "cancel", back.pendingAsk)
        assertTrue("a row a newer save replaced stays replaced", back.replaced)
        assertEquals("40 bytes of the first file and the 3 of the received one", 43L, back.doneBytes())
        assertEquals(listOf("sub/a b.txt", "sub", "shot.jpg", "in.jpg"), back.entries.map { it.name })
        assertEquals("a shared image keeps its clipboard mark", listOf(false, false, true, false), back.entries.map { it.toClipboard })
        assertEquals("a received file keeps where it was saved and what it was", "content://tree/document/in.jpg", back.entries[3].saved)
        assertEquals("3:111", back.entries[3].stamp)
        assertEquals(null, back.entries[0].saved)
        val first = back.entries[0]
        assertEquals(40L, first.progress)
        assertEquals("Could not read", first.failed)
        assertTrue(first.transient)
        assertTrue(back.entries[1].done && back.entries[1].directory)
    }

    @Test
    fun textInAnotherFormatOrADamagedLineLoadsWhatItCan() {
        assertTrue(JobStore.decode("garbage").first.isEmpty())
        val good = JobStore.encode(listOf(Job("t-1", false, "a", Category.OTHER, "", 1, 1L, "PC", 1L)), 2L)
        val damaged = good.replace("\njob\t", "\njob\tbroken\n").plus("job\tonly-two\n")
        assertEquals(listOf("t-1"), JobStore.decode(good).first.map { it.id })
        assertTrue(JobStore.decode(damaged).first.size <= 1)
    }

    @Test
    fun theEntriesOfADamagedJobAreNotGivenToTheJobBeforeIt() {
        val first = Job("t-1", true, "a", Category.OTHER, "", 1, 5L, "PC", 1L).apply { add(Entry("a", "u", 5L, 0L, false, "ka")) }
        val second = Job("t-2", true, "b", Category.OTHER, "", 1, 5L, "PC", 1L).apply { add(Entry("b", "u", 5L, 0L, false, "kb")) }
        val text = JobStore.encode(listOf(first, second), 3L).replace("\tOTHER\t1\t5\t1\t%N\t\tb\t", "\tNOPE\t1\t5\t1\t%N\t\tb\t")
        val jobs = JobStore.decode(text).first
        assertEquals(listOf("t-1"), jobs.map { it.id })
        assertEquals(listOf("a"), jobs.single().entries.map { it.name })
    }

    @Test
    fun entriesSavedBeforeTheirSavedPlaceWasKeptStillLoad() {
        val job = Job("t-1", false, "a", Category.OTHER, "", 1, 1L, "PC", 1L).apply { add(Entry("a", "", 1L, 0L, false, "ka")) }
        val old = JobStore.encode(listOf(job), 2L).lines().joinToString("\n") { if (it.startsWith("entry")) it.split('\t').take(12).joinToString("\t") else it }
        val entry = JobStore.decode(old).first.single().entries.single()
        assertEquals(null, entry.saved)
        assertEquals(null, entry.stamp)
    }

    @Test
    fun aListSavedBeforeAsksWereSavedStillLoads() {
        val job = Job("t-1", false, "a", Category.OTHER, "", 1, 1L, "PC", 1L)
        val old = JobStore.encode(listOf(job), 2L).replace("\t%N\n", "\n")
        assertEquals(null, JobStore.decode(old).first.single().pendingAsk)
    }
}
