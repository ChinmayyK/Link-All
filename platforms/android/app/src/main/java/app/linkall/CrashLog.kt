package app.linkall

import android.content.Context
import java.io.File

/**
 * Keeps the stack trace of the app's last crash on the phone, so "Report a
 * problem" can include it. Nothing is sent anywhere. The exception message is
 * left out: it can carry a file name or a device name, which the report
 * promises not to contain.
 */
object CrashLog {
    private const val FILE = "last-crash.txt"
    private const val MAX_FRAMES = 25

    fun install(context: Context) {
        val app = context.applicationContext
        val previous = Thread.getDefaultUncaughtExceptionHandler()
        Thread.setDefaultUncaughtExceptionHandler { thread, error ->
            runCatching { file(app).writeText(describe(error, thread.name, System.currentTimeMillis())) }
            previous?.uncaughtException(thread, error)
        }
    }

    /** The last crash, or null if there has been none since the report last asked. */
    fun last(context: Context): String? =
        runCatching { file(context).takeIf { it.exists() }?.readText() }.getOrNull()

    fun clear(context: Context) {
        runCatching { file(context).delete() }
    }

    private fun file(context: Context) = File(context.filesDir, FILE)

    internal fun describe(error: Throwable, threadName: String, atMillis: Long): String = buildString {
        appendLine("Crashed at $atMillis on thread \"$threadName\"")
        var cause: Throwable? = error
        var depth = 0
        while (cause != null && depth < 4) {
            appendLine(if (depth == 0) cause.javaClass.name else "Caused by ${cause.javaClass.name}")
            cause.stackTrace.take(MAX_FRAMES).forEach { appendLine("    at $it") }
            cause = cause.cause?.takeIf { it !== cause }
            depth++
        }
    }
}
