package aa.synk.service

import aa.synk.SynkApp
import android.content.BroadcastReceiver
import android.content.Context
import android.content.Intent

/**
 * Restarts the foreground service after a reboot when it was running before the phone shut down,
 * so share, clipboard and "Copy to PC" can reach the PC without the user opening Synk first.
 * Android may refuse a foreground start; the service then simply stays off until the app opens.
 */
class BootReceiver : BroadcastReceiver() {

    override fun onReceive(context: Context, intent: Intent) {
        if (intent.action != Intent.ACTION_BOOT_COMPLETED) return
        val app = context.applicationContext as? SynkApp ?: return
        if (app.serviceWanted) SynkForegroundService.start(app)
    }
}
