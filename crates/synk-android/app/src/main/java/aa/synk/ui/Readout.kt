package aa.synk.ui

import java.util.Locale

/** A piece of a readout: words (set in Outfit) or a number with its unit (set in JetBrains Mono). */
data class Part(val text: String, val mono: Boolean)

fun word(text: String) = Part(text, mono = false)

fun num(text: String) = Part(text, mono = true)

/** The " · " between the pieces of a metadata line ("Sent · 2.5 GB"); both its spaces are widened, whatever sits beside it. */
val SEP = word(" · ")

/** The type rule for live and measured numbers, shared by every readout in the app. */
object Readout {

    /** Outfit's space is a fifth of an em and nearly vanishes beside a mono figure; these spaces, and a [SEP]'s, are drawn twice as wide. */
    const val NUMBER_SPACE_SCALE = 2f

    fun plain(parts: List<Part>): String = parts.joinToString("") { it.text }

    /** Offsets in [plain] of the word spaces that touch a number, and of both spaces of every [SEP], so its dot sits centred. */
    fun widenedSpaces(parts: List<Part>): List<Int> {
        val out = mutableListOf<Int>()
        var offset = 0
        parts.forEachIndexed { i, part ->
            if (part == SEP) {
                out.add(offset)
                out.add(offset + SEP.text.lastIndex)
            } else if (!part.mono && part.text.isNotEmpty()) {
                if (part.text.first() == ' ' && parts.getOrNull(i - 1)?.mono == true) out.add(offset)
                val last = offset + part.text.length - 1
                if (part.text.last() == ' ' && parts.getOrNull(i + 1)?.mono == true && last !in out) out.add(last)
            }
            offset += part.text.length
        }
        return out
    }

    /** The header pill on the trackpad: p50 and p99 touch-to-wire latency, dashes until there is a sample. */
    fun latency(p50Us: Long, p99Us: Long): List<Part> =
        if (p50Us == 0L && p99Us == 0L) {
            listOf(num("--"), word(" / "), num("-- ms"))
        } else {
            listOf(num(ms(p50Us)), word(" / "), num("${ms(p99Us)} ms"))
        }

    /** The header pill elsewhere: the link's round-trip time. */
    fun rtt(us: Long): List<Part> = listOf(num("${ms(us)} ms"))

    private fun ms(us: Long): String = String.format(Locale.US, "%.1f", us / 1000.0)
}
