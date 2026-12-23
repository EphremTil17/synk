package aa.synk.files

/** What the Files tab lists. */
enum class TransferFilter(val label: String, val clearLabel: String, val empty: String) {
    ALL(
        "All",
        "Clear finished",
        "Send files or a folder to your PC, or share them to Synk from any app; what the PC sends lands here too.",
    ),
    SENT("Sent", "Clear sent", "Nothing sent yet."),
    RECEIVED("Received", "Clear received", "Nothing received yet."),
    ;

    fun lists(row: TransferRow): Boolean = this == ALL || row.outgoing == (this == SENT)
}
