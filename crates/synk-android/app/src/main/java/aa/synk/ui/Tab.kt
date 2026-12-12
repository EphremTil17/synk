package aa.synk.ui

/** The app's screens, in the order the navigation bar shows them. */
enum class Tab(val label: String) {
    TRACKPAD("Trackpad"),
    FILES("Files"),
    DEVICES("Devices"),
    SETTINGS("Settings"),
    ;

    companion object {

        /**
         * The tab a launch opens on: the one saved from before the activity was recreated, else
         * the trackpad when a PC is connected or paired (that is what the app is for), else the
         * devices list where a first PC gets paired.
         */
        fun start(connected: Boolean, pairedCount: Int, saved: Tab?): Tab =
            saved ?: if (connected || pairedCount > 0) TRACKPAD else DEVICES
    }
}
