package aa.synk.clipboard

import org.junit.Assert.assertEquals
import org.junit.Test

class ShareFileNameTest {

    @Test
    fun theProvidersDisplayNameIsUsedAsGiven() {
        assertEquals("holiday.jpeg", ShareFileName.resolve("holiday.jpeg", "1234", "png"))
        assertEquals("notes", ShareFileName.resolve("notes", "1234", "txt"))
    }

    @Test
    fun aMissingNameGetsTheExtensionOfTheContentType() {
        assertEquals("1234.jpg", ShareFileName.resolve(null, "1234", "jpg"))
        assertEquals("1234.pdf", ShareFileName.resolve("  ", "1234", "pdf"))
    }

    @Test
    fun aSegmentThatAlreadyHasAnExtensionKeepsIt() {
        assertEquals("report.docx", ShareFileName.resolve(null, "report.docx", "pdf"))
    }

    @Test
    fun aTrailingOrLeadingDotIsNotAnExtension() {
        assertEquals("report.pdf", ShareFileName.resolve(null, "report.", "pdf"))
        assertEquals(".hidden.txt", ShareFileName.resolve(null, ".hidden", "txt"))
    }

    @Test
    fun withoutAnyNameOrExtensionTheFallbackIsUsed() {
        assertEquals("shared_file", ShareFileName.resolve(null, null, null))
        assertEquals("shared_file.mp4", ShareFileName.resolve("", "", "mp4"))
    }

    @Test
    fun anUnknownContentTypeLeavesTheNameAlone() {
        assertEquals("1234", ShareFileName.resolve(null, "1234", null))
        assertEquals("1234", ShareFileName.resolve(null, "1234", ""))
    }
}
