package aa.synk.files

/**
 * One visit to the Files tab, from opening it until another tab is picked: a row received since
 * the user last looked before the visit stays marked new throughout, also after leaving the app
 * and coming back.
 */
class FilesVisit(private val hub: TransferHub, filter: TransferFilter) {

    private var newSince = hub.viewedAt

    /** Whether the user can see the tab now. */
    var onScreen = false
        set(value) {
            field = value
            look()
        }

    /** What the tab lists. */
    var filter = filter
        set(value) {
            field = value
            look()
        }

    private var looking = false

    // What is finished counts as viewed while the user can see it: not while only sent rows are listed.
    private fun look() {
        val now = onScreen && filter != TransferFilter.SENT
        if (now && !looking) hub.markViewed()
        looking = now
    }

    /**
     * A notification was tapped while the tab was selected: a new visit, so what it brought stands
     * out, unless the user has already seen everything (a second tap, or one on a running transfer).
     */
    fun restart() {
        val viewedAt = hub.viewedAt
        if (hub.rows().any { it.isNew(viewedAt) }) newSince = viewedAt
    }

    fun isNew(row: TransferRow): Boolean = row.isNew(newSince)

    /** A listed row ended (done, failed or cancelled); on screen, the user has seen it. */
    fun rowFinished() {
        if (looking) hub.markViewed()
    }
}
