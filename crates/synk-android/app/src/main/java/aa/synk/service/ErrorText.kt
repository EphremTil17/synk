package aa.synk.service

/** User-facing text for an engine `Error { code, message }` event or a `Disconnected` code that needs one. */
object ErrorText {

    fun describe(code: String, message: String): String {
        val title = when (code) {
            "not_connected" -> "Not connected to a PC"
            "pairing_required" -> "This PC is not paired. Turn on pairing on the PC, then pair"
            "handshake_rejected" -> "The PC refused this phone: it is not trusted there, or the PC is not in pairing mode."
            "peer_mismatch" -> "This PC's identity changed, or it is not the PC you paired with. If you reinstalled Synk on the PC, forget it here and pair again."
            "host_closed" -> "The PC ended the connection (another device connected, or this phone was removed on the PC)."
            "pairing_failed" -> "Pairing failed"
            "protocol" -> "Protocol error"
            "io" -> "Network error"
            else -> "Synk error"
        }
        return if (message.isBlank()) "$title [$code]" else "$title [$code]: $message"
    }
}
