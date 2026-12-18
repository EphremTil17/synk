package aa.synk

import aa.synk.service.AttemptOwner
import aa.synk.service.AttemptTracker
import aa.synk.service.DetectWatch
import aa.synk.service.FakeTicker
import aa.synk.service.NetFacts
import aa.synk.service.PairingRetry
import org.junit.Assert.assertEquals
import org.junit.Test

class SynkAppConnectTest {

    // A SynkApp as onCreate leaves it, without Android or the native library: the engine counts
    // as running and the JNI connect is recorded.
    private fun app(calls: MutableList<Boolean>): SynkApp {
        val app = SynkApp()
        val ticker = FakeTicker()
        fun set(name: String, value: Any) {
            SynkApp::class.java.getDeclaredField(name).apply { isAccessible = true }.set(app, value)
        }
        set("engineReady", true)
        set("attempts", AttemptTracker())
        set("pairingRetry", PairingRetry(ticker, connect = {}, onChange = {}, onExpired = {}))
        set("detectWatch", DetectWatch(ticker, { NetFacts(localNetwork = true, hotspot = false, vpn = false, permitted = true) }, {}))
        app.nativeConnect = { _, _, _, userInitiated -> calls += userInitiated }
        return app
    }

    @Test
    fun ac20OnlyAUserConnectReachesTheEngineAsUserInitiated() {
        for (owner in AttemptOwner.entries) {
            val calls = mutableListOf<Boolean>()
            app(calls).connect("192.168.1.20", 41721, pairingMode = owner == AttemptOwner.PAIRING_RETRY, owner = owner)
            assertEquals("userInitiated for $owner", listOf(owner == AttemptOwner.USER_CONNECT), calls)
        }
    }
}
