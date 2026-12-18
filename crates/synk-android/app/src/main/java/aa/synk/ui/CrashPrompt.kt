package aa.synk.ui

/**
 * Visibility and actions for the start-up crash-report banner: hidden while locked or after
 * dismissal, and kept visible after sharing so the user can still dismiss it.
 */
object CrashPrompt {
    const val TITLE = "Synk closed unexpectedly"
    const val SUBTITLE = "You can share the crash log to help fix it."
    const val SHARE_LABEL = "Share report"
    const val DISMISS_LABEL = "Dismiss"
    const val SHARE_DESCRIPTION = "Share crash report"
    const val DISMISS_DESCRIPTION = "Dismiss crash report"

    /** Whether the banner should be on screen right now. */
    fun shouldShow(hasPendingReport: Boolean, sessionUnlocked: Boolean): Boolean =
        hasPendingReport && sessionUnlocked
}
