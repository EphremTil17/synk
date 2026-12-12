package aa.synk.clipboard

import aa.synk.BuildConfig

/**
 * Decides which URIs an exported entry point may read. Only `content://` URIs are accepted,
 * and never one served by our own FileProvider: that would let another app have Synk read
 * Synk's private files and send them to the PC.
 */
object UriPolicy {

    const val OWN_AUTHORITY = BuildConfig.APPLICATION_ID + ".fileprovider"

    fun isAcceptable(scheme: String?, authority: String?): Boolean {
        if (!"content".equals(scheme, ignoreCase = true)) return false
        if (authority.isNullOrEmpty()) return false
        // A cross-user URI is written content://<userId>@<authority>/...
        val host = authority.substringAfterLast('@')
        return !host.equals(OWN_AUTHORITY, ignoreCase = true)
    }
}
