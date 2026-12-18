package aa.synk.service

/** User-facing text for an engine `Error { code, message }` event or a `Disconnected` code that needs one. */
object ErrorText {

    data class EventError(val code: String, val message: String)

    const val PAIRING_CLOSED = "Your PC isn't accepting new phones yet. In Synk on the PC, click Pair new phone."
    const val NO_LONGER_TRUSTED = "This PC no longer trusts this phone. Pair again."

    fun read(fields: EventFields): EventError = EventError(fields.string("code"), fields.string("message"))

    /** After the quiet retry for a pairing ran out without the PC opening pairing. */
    fun notPaired(pcName: String) = "Not paired with $pcName. In Synk on the PC, click Pair new phone, then tap Pair here again."

    /** Shown when another phone's user-started connect takes over the PC. */
    fun replaced(pcName: String) = "${pcName.ifBlank { "Your PC" }} is now used by another phone"

    fun describe(code: String, message: String): String {
        val title = when (code) {
            "not_connected" -> "Not connected to a PC"
            "pairing_required" -> "This PC is not paired. In Synk on the PC, click Pair new phone, then pair"
            // The whole message for these two: the engine's text says the same, and the code helps no one here.
            "pairing_closed" -> return PAIRING_CLOSED
            "handshake_rejected" -> return NO_LONGER_TRUSTED
            "host_busy" -> return message.ifBlank { "This PC is connected to another phone. Tap Connect to switch." }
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
