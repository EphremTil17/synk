package aa.synk.service

import java.io.File
import java.io.PrintWriter

/**
 * Writes an uncaught exception to [file] (app-private, never uploaded) with [header] (version,
 * commit, device) and then lets the previous handler run, so Android still ends the process as
 * usual. The next start finds the file ([pending]) and offers to share it until [dismiss].
 */
class CrashCapture(private val file: File, private val header: () -> String) {

    /** The crash report the last run left, if any. */
    val pending: File? get() = file.takeIf { it.isFile }

    fun install() {
        Thread.setDefaultUncaughtExceptionHandler(handler(Thread.getDefaultUncaughtExceptionHandler()))
    }

    fun handler(previous: Thread.UncaughtExceptionHandler?): Thread.UncaughtExceptionHandler =
        Thread.UncaughtExceptionHandler { thread, error ->
            try {
                PrintWriter(file.bufferedWriter()).use { out ->
                    out.println(runCatching(header).getOrDefault("Synk crash"))
                    out.println("Thread: ${thread.name}")
                    error.printStackTrace(out)
                }
            } catch (_: Throwable) {
                // Nothing may stop the previous handler from running.
            }
            previous?.uncaughtException(thread, error)
        }

    fun dismiss() {
        file.delete()
    }
}
