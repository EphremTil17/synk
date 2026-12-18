package aa.synk.ui

import aa.synk.R

/** The app's screens, in the order the navigation bar shows them, with the bar's icon for each. */
enum class Tab(val label: String, val icon: Int) {
    TRACKPAD("Trackpad", R.drawable.ic_tab_trackpad),
    FILES("Files", R.drawable.ic_tab_files),
    DEVICES("Devices", R.drawable.ic_tab_devices),
    SETTINGS("Settings", R.drawable.ic_tab_settings),
    ;

    companion object {

        /**
         * The tab a launch opens on: the one saved from before the activity was recreated, else
         * the trackpad when a PC is connected or paired (that is what the app is for), else the
         * devices list where a first PC gets paired.
         */
        fun start(connected: Boolean, pairedCount: Int, saved: Tab?): Tab =
            saved ?: if (connected || pairedCount > 0) TRACKPAD else DEVICES

        /**
         * Whether [revealContent] needs to rebuild [tab]: always on first show, and when engine
         * events arrived while paused (`uiStale`) on screens whose cards/rows are built from state.
         */
        fun shouldRebuild(tabBuilt: Boolean, uiStale: Boolean, tab: Tab): Boolean =
            !tabBuilt || (uiStale && (tab == DEVICES || tab == SETTINGS))
    }
}
