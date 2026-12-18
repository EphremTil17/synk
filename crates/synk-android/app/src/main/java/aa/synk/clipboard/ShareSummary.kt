package aa.synk.clipboard

import aa.synk.service.Outbound

/** The message for what a channel sent, and one message for a whole share (Android drops toasts that arrive in a burst). */
object ShareSummary {

    /** No session and nothing to connect to: nothing is paired, or the user disconnected on purpose. */
    const val NOT_CONNECTED = "Not connected to your PC"

    /** Shown when clipboard text was queued for the PC (the phone cannot know the PC kept it). */
    const val SENT_TEXT = "Sent"

    /** The message for one piece of text; [sent] is shown when it went out. */
    fun text(outcome: Outbound.Outcome, sent: String = SENT_TEXT): String = when (outcome) {
        Outbound.Outcome.SENT -> sent
        Outbound.Outcome.PENDING -> "Connecting to the PC to send it"
        Outbound.Outcome.NO_PC -> NOT_CONNECTED
        Outbound.Outcome.TOO_LARGE, Outbound.Outcome.REJECTED -> "Couldn't send to PC"
    }

    /**
     * The message for a share of [total] files of which [opened] could be read; [name] is the
     * first one's. Files wait for the PC when it is not [connected], so that is not a failure.
     */
    fun files(total: Int, opened: Int, name: String, connected: Boolean): String {
        if (opened == 0) return if (total == 1) "Could not read the shared item" else "Could not read the shared items"
        if (opened < total) return "Couldn't read ${total - opened} of $total files"
        return when {
            total == 1 && connected -> "Sending $name to PC"
            total == 1 -> "$name will be sent when your PC connects"
            connected -> "Sending $total files to PC"
            else -> "$total files will be sent when your PC connects"
        }
    }
}
