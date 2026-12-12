package aa.synk.service

import org.junit.Assert.assertEquals
import org.junit.Assert.assertTrue
import org.junit.Test

class ErrorTextTest {

    @Test
    fun everyCodeKeepsItsOwnTextAndCode() {
        val codes = listOf(
            "handshake_rejected",
            "pairing_required",
            "not_connected",
            "io",
            "protocol",
            "pairing_failed",
            "peer_mismatch",
            "host_closed",
        )
        val texts = codes.map { ErrorText.describe(it, "") }
        assertEquals(codes.size, texts.toSet().size)
        codes.forEachIndexed { i, code -> assertTrue(texts[i].contains("[$code]")) }
    }

    @Test
    fun handshakeRejectedOnlyBlamesThePcRefusingThePhone() {
        assertEquals(
            "The PC refused this phone: it is not trusted there, or the PC is not in pairing mode. [handshake_rejected]",
            ErrorText.describe("handshake_rejected", ""),
        )
    }

    @Test
    fun peerMismatchExplainsTheChangedIdentity() {
        assertEquals(
            "This PC's identity changed, or it is not the PC you paired with. If you reinstalled Synk on the PC, " +
                "forget it here and pair again. [peer_mismatch]",
            ErrorText.describe("peer_mismatch", ""),
        )
    }

    @Test
    fun hostClosedExplainsWhyThePcEndedTheSession() {
        assertEquals(
            "The PC ended the connection (another device connected, or this phone was removed on the PC). [host_closed]",
            ErrorText.describe("host_closed", ""),
        )
    }

    @Test
    fun messageIsAppended() {
        assertEquals("Network error [io]: connection refused", ErrorText.describe("io", "connection refused"))
    }

    @Test
    fun unknownCodeStillShowsTheCode() {
        assertEquals("Synk error [weird]", ErrorText.describe("weird", ""))
    }
}
