package aa.synk.service

import org.junit.Assert.assertEquals
import org.junit.Assert.assertTrue
import org.junit.Test

class ErrorTextTest {

    @Test
    fun everyCodeKeepsItsOwnTextAndCode() {
        val codes = listOf(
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
    fun handshakeRejectedOnlySaysThePcNoLongerTrustsThePhone() {
        assertEquals("This PC no longer trusts this phone. Pair again.", ErrorText.describe("handshake_rejected", ""))
        assertEquals(
            "This PC no longer trusts this phone. Pair again.",
            ErrorText.describe("handshake_rejected", "the peer rejected the TLS handshake"),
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

    @Test
    fun aClosedPairingSaysWhatToDoOnThePcAndNeverBlamesTheNetwork() {
        val text = ErrorText.describe("pairing_closed", "the PC is not in pairing mode")
        assertEquals("Your PC isn't accepting new phones yet. In Synk on the PC, click Pair new phone.", text)
        assertTrue(!text.contains("network", ignoreCase = true))
    }

    @Test
    fun ac10Truth11EveryPairingInstructionNamesPairNewPhone() {
        val texts = listOf(
            ErrorText.PAIRING_CLOSED,
            ErrorText.notPaired("Studio PC"),
            ErrorText.describe("pairing_required", ""),
        )
        for (text in texts) {
            assertTrue("expected 'Pair new phone' in: $text", text.contains("Pair new phone"))
            assertTrue("unexpected 'Pair a phone' in: $text", !text.contains("Pair a phone"))
        }
    }
}
