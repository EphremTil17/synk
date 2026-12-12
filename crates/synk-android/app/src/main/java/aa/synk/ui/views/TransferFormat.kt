package aa.synk.ui.views

import aa.synk.files.Category
import aa.synk.files.TransferAction
import aa.synk.files.TransferRow
import aa.synk.files.TransferState
import aa.synk.ui.Part
import aa.synk.ui.SEP
import aa.synk.ui.components.SynkTheme
import aa.synk.ui.num
import aa.synk.ui.word
import java.time.Instant
import java.time.ZoneId
import java.time.format.DateTimeFormatter
import java.util.Locale
import kotlin.math.roundToLong

/** The sizes, spacing and type of a transfer row, in dp and sp; the Files tab lays out with nothing else. */
object FilesLayout {
    /** Gap from the screen edge to the content, the same on the left and the right. */
    const val EDGE_DP = SynkTheme.SCREEN_PAD_DP

    /** Padding above and below each transfer, so [ROW_GAP_DP] separates two of them. */
    const val ROW_PAD_DP = 10
    const val ROW_GAP_DP = 2 * ROW_PAD_DP

    /** The name line's height, which the icon and name share; its 48 dp actions overhang it. */
    const val NAME_LINE_DP = 24

    // The gaps inside a transfer, as laid out. The name line's band and the metadata line's
    // leading add about 3 dp each to what the eye sees: measured on a Pixel 10 Pro XL, the visible
    // gaps are about 9, 7 and 7 dp against about 23 dp between transfers.

    /** Name line to bar. */
    const val NAME_TO_BAR_DP = 6

    /** Bar to metadata line. */
    const val BAR_TO_META_DP = 5

    /** Name line to metadata line, on a row without a bar. */
    const val NAME_TO_META_DP = 3

    /** Square-ended: drawn as a plain rectangle. */
    const val BAR_DP = 3

    const val NAME_SP = 16f
    const val COUNT_SP = 14f
    const val META_SP = 11f

    /** Line height over size: 1.4 for the name and count, tighter for the metadata line so it hugs its bar. */
    const val NAME_LINE_RATIO = 1.4f
    const val META_LINE_RATIO = 1.2f

    const val ICON_DP = 22
    const val ICON_GAP_DP = 16
    const val ACTION_DP = 48
}

/** What a transfer row says and offers, per the files contract; plain text, so it is tested on the JVM. */
object TransferFormat {

    /** What a tap on the row itself does. */
    enum class Tap { OPEN, LOCATE, NONE }

    private val UNITS = listOf("B", "KB", "MB", "GB", "TB")
    private const val MIB = 1024.0 * 1024.0
    const val DEFAULT_SAVE_ROOT = "Download/Synk"

    fun inProgress(state: TransferState): Boolean =
        state == TransferState.QUEUED || state == TransferState.ACTIVE || state == TransferState.PAUSED

    /**
     * The buttons a row shows. A finished file shows none: a tap opens it and a long press
     * offers removal, so sixty history rows do not carry sixty buttons.
     */
    fun actions(state: TransferState): List<TransferAction> = when (state) {
        TransferState.QUEUED -> listOf(TransferAction.CANCEL)
        TransferState.ACTIVE -> listOf(TransferAction.PAUSE, TransferAction.CANCEL)
        TransferState.PAUSED -> listOf(TransferAction.RESUME, TransferAction.CANCEL)
        TransferState.FAILED, TransferState.CANCELLED -> listOf(TransferAction.RETRY, TransferAction.REMOVE)
        TransferState.DONE -> emptyList()
    }

    fun tap(row: TransferRow): Tap = when {
        row.state != TransferState.DONE || row.outgoing -> Tap.NONE
        row.category == Category.FOLDERS -> Tap.LOCATE
        else -> Tap.OPEN
    }

    fun showsBar(state: TransferState): Boolean = state == TransferState.ACTIVE || state == TransferState.PAUSED

    fun fraction(row: TransferRow): Float =
        if (row.totalBytes <= 0) 0f else (row.doneBytes.toDouble() / row.totalBytes).coerceIn(0.0, 1.0).toFloat()

    private fun unitIndex(bytes: Long): Int {
        var index = 0
        var value = bytes.toDouble()
        while (value >= 1024 && index < UNITS.lastIndex) {
            value /= 1024
            index++
        }
        return index
    }

    // One decimal below 10 ("3.2 GB"), whole numbers above ("233 MB").
    private fun inUnit(bytes: Long, index: Int): String {
        var value = bytes.toDouble()
        repeat(index) { value /= 1024 }
        return if (index == 0 || value >= 10) value.roundToLong().toString() else String.format(Locale.US, "%.1f", value)
    }

    fun bytes(bytes: Long): String = unitIndex(bytes).let { "${inUnit(bytes, it)} ${UNITS[it]}" }

    fun rate(bytesPerSec: Long): String = String.format(Locale.US, "%.1f MB/s", bytesPerSec / MIB)

    fun eta(secs: Long?): String? {
        if (secs == null || secs < 0) return null
        if (secs < 60) return "${secs.coerceAtLeast(1)} s"
        val minutes = (secs / 60.0).roundToLong()
        if (minutes < 60) return "$minutes min"
        val rest = minutes % 60
        return if (rest == 0L) "${minutes / 60} h" else "${minutes / 60} h $rest min"
    }

    // "1.2 of 3.2 GB": both figures in the total's unit.
    private fun progress(done: Long, total: Long): List<Part> {
        val index = unitIndex(total)
        return listOf(num(inUnit(done, index)), word(" of "), num("${inUnit(total, index)} ${UNITS[index]}"))
    }

    fun count(files: Int): List<Part> =
        if (files > 1) listOf(num(String.format(Locale.US, "%,d", files)), word(" files")) else emptyList()

    /** The metadata line's left side; reasons from the engine stay words. */
    fun status(row: TransferRow): List<Part> = when (row.state) {
        TransferState.QUEUED -> listOf(word(row.reason ?: "Waiting"))
        TransferState.ACTIVE -> listOf(word(if (row.outgoing) "Sending " else "Receiving ")) + progress(row.doneBytes, row.totalBytes)
        TransferState.PAUSED -> listOf(word("Paused at ")) + progress(row.doneBytes, row.totalBytes)
        TransferState.DONE -> listOf(word(if (row.outgoing) "Sent" else "Received"), SEP, num(bytes(row.totalBytes)))
        TransferState.FAILED -> listOf(word(row.reason ?: "Failed"))
        TransferState.CANCELLED -> listOf(word(row.reason ?: "Cancelled"))
    }

    /** The metadata line's right side: speed and time left, the size of a queued file, or when it finished. */
    fun trailing(row: TransferRow, clock: (Long) -> String): List<Part> = when (row.state) {
        TransferState.ACTIVE -> {
            val left = eta(row.etaSecs)
            if (left == null) listOf(num(rate(row.bytesPerSec))) else listOf(num(rate(row.bytesPerSec)), SEP, num(left), word(" left"))
        }
        TransferState.QUEUED -> listOf(num(bytes(row.totalBytes)))
        TransferState.PAUSED -> emptyList()
        else -> listOf(num(clock(row.finishedAt ?: row.startedAt)))
    }

    /** A time today ("9:25 PM" or "21:25"), else a date ("Dec 9", with the year when it is not this year's). */
    fun clock(epochSecs: Long, nowSecs: Long, zone: ZoneId, is24h: Boolean, locale: Locale): String {
        val at = Instant.ofEpochSecond(epochSecs).atZone(zone)
        val now = Instant.ofEpochSecond(nowSecs).atZone(zone)
        val pattern = when {
            at.toLocalDate() == now.toLocalDate() -> if (is24h) "HH:mm" else "h:mm a"
            at.year == now.year -> "MMM d"
            else -> "MMM d, yyyy"
        }
        return at.format(DateTimeFormatter.ofPattern(pattern, locale))
    }

    /** Whether a finished row can say where it was saved: a received folder always, a received file once the engine says. */
    fun locatable(row: TransferRow): Boolean = when (tap(row)) {
        Tap.LOCATE -> true
        Tap.OPEN -> row.location != null
        Tap.NONE -> false
    }

    /** Where a received item was saved: the engine's [TransferRow.location], else (a folder) its place under the save root. */
    fun savedIn(row: TransferRow, rootLabel: String): String = row.location ?: "$rootLabel/Folders/${row.name}"
}
