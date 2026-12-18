package aa.synk

/** What the phone tells the user when it cannot pair with or reach a PC ([SynkApp.connectHelp]). */
sealed interface ConnectHelp {

    data object None : ConnectHelp

    /** The PC refused a pairing because it is not in pairing mode; a quiet retry is running. */
    data class PairingClosed(val pcName: String) : ConnectHelp

    /** No PC can be found or reached, for [reason]; [hotspotOn] when this phone's own hotspot is active. */
    data class NotDetecting(val reason: Reason, val hotspotOn: Boolean = false) : ConnectHelp

    enum class Reason {
        /** Neither Wi-Fi (or Ethernet) is connected nor this phone's hotspot on. */
        NO_LOCAL_NETWORK,

        /** Android's local-network permission is denied. */
        PERMISSION_DENIED,

        /** Nothing found while a VPN is active on the phone. */
        VPN,

        /** On a local network, no PC seen in 8 s, or a known PC not reachable for 10 s. */
        NOTHING_FOUND,
    }
}
