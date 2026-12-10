package aa.synk.clipboard

import aa.synk.service.Outbound

/** The message for what a channel sent, and one message for a whole share (Android drops toasts that arrive in a burst). */
object ShareSummary {

    /** No session and nothing to connect to: nothing is paired, or the user disconnected on purpose. */
    const val NOT_CONNECTED = "Not connected to your PC"

    /** The message for one piece of text; [sent] is shown when it went out. */
    fun text(outcome: Outbound.Outcome, sent: String): String = when (outcome) {
        Outbound.Outcome.SENT -> sent
        Outbound.Outcome.PENDING -> "Connecting to the PC to send it"
        Outbound.Outcome.NO_PC -> NOT_CONNECTED
        Outbound.Outcome.TOO_LARGE, Outbound.Outcome.REJECTED -> "Couldn't send to PC"
    }

    /**
     * [outcomes] has one entry per item the share contained (an item that could not be opened
     * counts as [Outbound.Outcome.REJECTED]); [name] and [isImage] describe the first item.
     */
    fun message(outcomes: List<Outbound.Outcome>, name: String, isImage: Boolean): String {
        val total = outcomes.size
        val sent = outcomes.count { it == Outbound.Outcome.SENT }
        val waiting = outcomes.count { it == Outbound.Outcome.PENDING }
        val tooLarge = outcomes.count { it == Outbound.Outcome.TOO_LARGE }
        val failed = total - sent - waiting
        if (total > 1 && outcomes.all { it == Outbound.Outcome.NO_PC }) return NOT_CONNECTED

        if (total == 1) {
            return when (outcomes[0]) {
                Outbound.Outcome.SENT -> if (isImage) "Sending image to PC clipboard" else "Sending $name to PC"
                Outbound.Outcome.PENDING -> "Connecting to the PC to send $name"
                Outbound.Outcome.TOO_LARGE -> "$name is too large to send"
                Outbound.Outcome.NO_PC -> NOT_CONNECTED
                Outbound.Outcome.REJECTED -> "Couldn't send $name"
            }
        }
        if (failed == 0) {
            return if (waiting == 0) "Sending $total files to PC" else "Connecting to the PC to send $total files"
        }
        val base = "Couldn't send $failed of $total files"
        return if (tooLarge > 0) "$base ($tooLarge too large)" else base
    }
}
