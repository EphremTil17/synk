package aa.synk.trackpad

/** The user's two-finger scroll speed, a three-step choice in Settings; the gestures apply it. */
enum class ScrollSpeed(val label: String) {
    SLOW("Slow"),
    NORMAL("Normal"),
    FAST("Fast"),
}
