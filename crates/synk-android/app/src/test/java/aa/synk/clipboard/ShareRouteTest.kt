package aa.synk.clipboard

import org.junit.Assert.assertEquals
import org.junit.Test

class ShareRouteTest {

    @Test
    fun anyReadableStreamIsSentAsAFileEvenASingleImage() {
        assertEquals(ShareRoute.FILES, ShareRoute.of(streams = 1, acceptable = 1, text = null))
        assertEquals(ShareRoute.FILES, ShareRoute.of(streams = 1, acceptable = 1, text = "caption"))
        assertEquals(ShareRoute.FILES, ShareRoute.of(streams = 3, acceptable = 2, text = null))
    }

    @Test
    fun onlyASingleSharedImageGoesOnThePcClipboard() {
        assertEquals(true, ShareRoute.toClipboard(streams = 1, mime = "image/jpeg"))
        assertEquals(true, ShareRoute.toClipboard(streams = 1, mime = "image/png"))
        assertEquals("several items", false, ShareRoute.toClipboard(streams = 2, mime = "image/jpeg"))
        assertEquals("not an image", false, ShareRoute.toClipboard(streams = 1, mime = "application/pdf"))
        assertEquals("unknown type", false, ShareRoute.toClipboard(streams = 1, mime = null))
    }

    @Test
    fun textWithoutAStreamStaysClipboardText() {
        assertEquals(ShareRoute.TEXT, ShareRoute.of(streams = 0, acceptable = 0, text = "hello"))
    }

    @Test
    fun onlyUnreadableStreamsAreRefusedAndAnEmptyShareSendsNothing() {
        assertEquals(ShareRoute.REFUSED, ShareRoute.of(streams = 2, acceptable = 0, text = "hello"))
        assertEquals(ShareRoute.NOTHING, ShareRoute.of(streams = 0, acceptable = 0, text = ""))
        assertEquals(ShareRoute.NOTHING, ShareRoute.of(streams = 0, acceptable = 0, text = null))
    }
}
