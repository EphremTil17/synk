package aa.synk.service

/**
 * Android's hotspot settings screen, with fallbacks for phones whose Settings app lacks it. Synk
 * only opens the screen; the user turns the hotspot on and joins it from the PC.
 */
object HotspotSettings {

    /** A settings screen to try: an action, or an explicit [cls] in [pkg]. */
    data class Screen(val action: String, val pkg: String? = null, val cls: String? = null)

    /** In order: the tethering screen (by action, then by class), then wireless/network settings, then Settings. */
    val SCREENS = listOf(
        Screen("android.settings.TETHER_SETTINGS"),
        Screen("android.intent.action.MAIN", "com.android.settings", "com.android.settings.Settings\$TetherSettingsActivity"),
        Screen("android.intent.action.MAIN", "com.android.settings", "com.android.settings.TetherSettings"),
        Screen("android.settings.WIRELESS_SETTINGS"),
        Screen("android.settings.SETTINGS"),
    )

    /** Opens the first screen [launch] can start. Returns false when none could, so the UI can say so. */
    fun open(launch: (Screen) -> Boolean): Boolean = SCREENS.any(launch)
}
