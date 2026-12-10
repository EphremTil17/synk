package aa.synk.ui

import android.content.Context
import android.os.Handler
import android.os.Looper
import android.widget.Toast

/** Toasts that are safe to request from any thread. */
object Toasts {

    private val main = Handler(Looper.getMainLooper())

    fun show(context: Context, text: String) {
        val appContext = context.applicationContext
        main.post { Toast.makeText(appContext, text, Toast.LENGTH_SHORT).show() }
    }
}
