package com.mehrnet.bamdad

import android.app.ActivityManager
import android.app.ApplicationExitInfo
import android.content.Context
import android.os.Build
import android.util.Log
import java.io.File
import java.text.SimpleDateFormat
import java.util.Date
import java.util.Locale

/**
 * Crash/exit capture for the diagnostics export.
 *
 * Slint's Android backend owns the native activity loop, so a Java Handler
 * ping is not a reliable way to detect an ANR: the main thread can be idle in
 * `nativePollOnce` while still serving the app. Instead we record:
 *  - uncaught Java/Kotlin exceptions;
 *  - the system's own previous-exit reasons (ANR, Java/native crash, low
 *    memory, freezer) through `ActivityManager`.
 *
 * This keeps `crash.log` useful without flooding it with false ANR entries.
 */
object CrashLog {
    private const val TAG = "BamdadCrash"
    private const val MAX_BYTES = 256 * 1024L
    private val lock = Any()

    fun install(context: Context) {
        val app = context.applicationContext
        val previous = Thread.getDefaultUncaughtExceptionHandler()
        Thread.setDefaultUncaughtExceptionHandler { thread, error ->
            append(
                app,
                "uncaught exception on ${thread.name}\n${Log.getStackTraceString(error)}",
            )
            previous?.uncaughtException(thread, error)
        }
        Thread({
            runCatching { recordPreviousExits(app) }
                .onFailure { Log.w(TAG, "previous exit lookup failed: ${it.message}") }
        }, "bamdad-exit-info").apply { isDaemon = true }.start()
    }

    private fun append(context: Context, text: String) {
        synchronized(lock) {
            val file = File(context.filesDir, "crash.log")
            runCatching {
                if (file.length() > MAX_BYTES) {
                    // Keep the newest half. The diagnostics view shows both
                    // ends of the file, so a fresh crash is never hidden by
                    // old history.
                    val keep = file.readText().takeLast((MAX_BYTES / 2).toInt())
                    file.writeText(keep)
                }
                file.appendText("\n[${stamp()}] $text\n")
            }.onFailure { Log.w(TAG, "could not write crash log: ${it.message}") }
        }
    }

    private fun recordPreviousExits(context: Context) {
        if (Build.VERSION.SDK_INT < Build.VERSION_CODES.R) return
        val manager = context.getSystemService(ActivityManager::class.java) ?: return
        val infos = manager.getHistoricalProcessExitReasons(context.packageName, 0, 4)
        if (infos.isEmpty()) return
        val text = buildString {
            append("previous process exits\n")
            for (info in infos) {
                append("- ")
                append(reasonName(info.reason))
                append(" at ")
                append(stamp(info.timestamp))
                append(" (importance=")
                append(info.importance)
                append(", status=")
                append(info.status)
                append(")")
                val description = info.description
                if (!description.isNullOrBlank()) {
                    append(": ")
                    append(description)
                }
                append('\n')
                val trace = runCatching {
                    info.traceInputStream?.bufferedReader()?.use { reader ->
                        reader.readText().take(32_000)
                    }
                }.getOrNull()
                if (!trace.isNullOrBlank()) {
                    append(trace.trimEnd())
                    append('\n')
                }
            }
        }
        append(context, text.trimEnd())
    }

    private fun reasonName(reason: Int): String = when (reason) {
        ApplicationExitInfo.REASON_ANR -> "ANR"
        ApplicationExitInfo.REASON_CRASH -> "Java crash"
        ApplicationExitInfo.REASON_CRASH_NATIVE -> "native crash"
        ApplicationExitInfo.REASON_LOW_MEMORY -> "low memory"
        ApplicationExitInfo.REASON_SIGNALED -> "signal"
        ApplicationExitInfo.REASON_EXIT_SELF -> "exit"
        ApplicationExitInfo.REASON_INITIALIZATION_FAILURE -> "initialization failure"
        ApplicationExitInfo.REASON_PERMISSION_CHANGE -> "permission change"
        ApplicationExitInfo.REASON_EXCESSIVE_RESOURCE_USAGE -> "excessive resource usage"
        ApplicationExitInfo.REASON_USER_REQUESTED -> "user requested"
        ApplicationExitInfo.REASON_USER_STOPPED -> "user stopped"
        ApplicationExitInfo.REASON_DEPENDENCY_DIED -> "dependency died"
        else -> "reason $reason"
    }

    private fun stamp(millis: Long = System.currentTimeMillis()): String =
        SimpleDateFormat("yyyy-MM-dd HH:mm:ss", Locale.US).format(Date(millis))
}
