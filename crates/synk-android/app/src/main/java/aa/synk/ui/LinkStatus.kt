package aa.synk.ui

import java.util.Locale

/** What the header's link segment says: a dot, a word and a small line under it, and the sentence TalkBack reads. */
data class LinkStatus(val connected: Boolean, val title: String, val detail: List<Part>, val description: String) {

    companion object {

        /**
         * The header's delay in microseconds from the engine snapshot's `telemetry` values, read
         * through [telemetry] (null for an absent key): the touch-to-wire p50 plus half the smallest
         * round trip. 0, shown as "No reading yet", unless both are there and above 0.
         */
        fun delayUs(telemetry: (key: String) -> Long?): Long {
            val p50 = telemetry("touch_to_wire_p50_us") ?: 0L
            val rttMin = telemetry("rtt_min_us") ?: 0L
            return if (p50 > 0L && rttMin > 0L) p50 + rttMin / 2 else 0L
        }

        /** Formats [delayUs] in milliseconds with one decimal place (`4.8`). */
        fun formatDelayMs(delayUs: Long): String = String.format(Locale.US, "%.1f", delayUs / 1000.0)

        /** The link for [connected], with [delayUs] the delay from [delayUs] (0 before a reading). */
        fun of(connected: Boolean, delayUs: Long): LinkStatus = when {
            !connected -> LinkStatus(false, "Not connected", listOf(word("Open Devices")), "Not connected. Open Devices")
            delayUs <= 0L -> LinkStatus(true, "Connected", listOf(word("No reading yet")), "Connected, no reading yet")
            else -> {
                val ms = formatDelayMs(delayUs)
                LinkStatus(true, "Connected", listOf(num("$ms ms"), word(" delay")), "Connected, $ms millisecond delay")
            }
        }
    }
}
