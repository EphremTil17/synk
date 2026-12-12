package aa.synk.ui

import aa.synk.SynkApp
import android.content.BroadcastReceiver
import android.content.Context
import android.content.Intent

/** Debug builds only: runs a [Seed] command (`--es synk.seed <command>`) sent from adb. */
class SeedReceiver : BroadcastReceiver() {
    override fun onReceive(context: Context, intent: Intent) {
        val command = intent.getStringExtra("synk.seed") ?: return
        Seed.run((context.applicationContext as SynkApp).hub, context.contentResolver, command)
    }
}
