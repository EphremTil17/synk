package aa.synk.clipboard

/** Picks the name a shared file gets on the PC. */
object ShareFileName {

    private const val FALLBACK = "shared_file"

    /**
     * [displayName] is the provider's `DISPLAY_NAME`, used as given when present. Otherwise the
     * name comes from [lastSegment] (or a fixed fallback) and gets [extension], the extension for
     * the content type without a dot, when it has none of its own.
     */
    fun resolve(displayName: String?, lastSegment: String?, extension: String?): String {
        if (!displayName.isNullOrBlank()) return displayName
        val base = lastSegment?.trimEnd('.')?.takeIf { it.isNotBlank() } ?: FALLBACK
        if (extension.isNullOrBlank() || hasExtension(base)) return base
        return "$base.$extension"
    }

    private fun hasExtension(name: String): Boolean {
        val dot = name.lastIndexOf('.')
        return dot > 0 && dot < name.length - 1
    }
}
