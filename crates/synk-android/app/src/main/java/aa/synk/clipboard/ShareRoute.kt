package aa.synk.clipboard

/**
 * Where a share-sheet intent goes. Every stream, an image included, is sent as a file; a single
 * shared image is also put on the PC clipboard ([toClipboard]). Text without a stream goes to the
 * PC clipboard.
 */
enum class ShareRoute {
    /** Files, through the transfer list. */
    FILES,

    /** Clipboard text. */
    TEXT,

    /** Only streams Synk must not read (see [UriPolicy]). */
    REFUSED,
    NOTHING,
    ;

    companion object {
        /** [streams] were shared, [acceptable] of them readable; [text] is the shared text, if any. */
        fun of(streams: Int, acceptable: Int, text: String?): ShareRoute = when {
            acceptable > 0 -> FILES
            streams > 0 -> REFUSED
            !text.isNullOrEmpty() -> TEXT
            else -> NOTHING
        }

        /**
         * Whether the PC also puts the shared file on its clipboard: only when the share sheet
         * handed over exactly one item, [streams], and it is an image ([mime]). Several items are
         * only saved, like everything picked in the Files tab.
         */
        fun toClipboard(streams: Int, mime: String?): Boolean = streams == 1 && mime?.startsWith("image/") == true
    }
}
