package aa.synk.ui

import android.content.Intent

/**
 * A transfer notification's request to see the Files tab: kept from the launch that brought it
 * until the content shows (the unlock prompt may come first), and used once.
 */
class FilesRequest {

    private var pending = false

    /**
     * The activity was launched with an intent's [action] and [flags]. Android hands the old intent
     * back to an activity it [recreated] or one reopened from Recents; that is not a new request.
     */
    fun launched(action: String?, flags: Int, recreated: Boolean = false) {
        pending = action == ACTION && !recreated && flags and Intent.FLAG_ACTIVITY_LAUNCHED_FROM_HISTORY == 0
    }

    /** Whether Files was asked for and not shown for it yet. */
    fun take(): Boolean = pending.also { pending = false }

    companion object {
        const val ACTION = "aa.synk.action.SHOW_FILES"
    }
}
