package com.mehrnet.bamdad

import android.content.Context
import android.os.Handler
import android.os.Looper
import android.os.SystemClock
import android.util.Log
import java.io.File

/**
 * Local ANR capture. A background thread posts a marker to the main looper and
 * checks whether it ran; if the UI thread is blocked for [TIMEOUT_MS], the main
 * thread stack is appended to `<files>/crash.log`, which the diagnostics export
 * already includes. No data leaves the device.
 */
object AnrWatchdog {
    private const val TAG = "BamdadAnr"
    private const val TIMEOUT_MS = 5_000L
    private const val REPORT_INTERVAL_MS = 60_000L

    @Volatile
    private var started = false

    fun start(context: Context) {
        if (started) return
        started = true
        val app = context.applicationContext
        val main = Handler(Looper.getMainLooper())
        Thread({
            var lastTick = SystemClock.uptimeMillis()
            var lastReport = 0L
            while (true) {
                main.post { lastTick = SystemClock.uptimeMillis() }
                Thread.sleep(TIMEOUT_MS)
                val now = SystemClock.uptimeMillis()
                if (now - lastTick >= TIMEOUT_MS && now - lastReport >= REPORT_INTERVAL_MS) {
                    lastReport = now
                    report(app)
                }
            }
        }, "bamdad-anr-watchdog").apply { isDaemon = true }.start()
    }

    private fun report(context: Context) {
        val traces = Thread.getAllStackTraces()
        val main = Looper.getMainLooper().thread
        val text = buildString {
            append("[")
            append(System.currentTimeMillis() / 1000)
            append("] UI thread blocked for more than ")
            append(TIMEOUT_MS)
            append(" ms\n")
            append("main thread: ")
            append(main.name)
            append('\n')
            traces[main]?.forEach { frame -> append("\tat ").append(frame).append('\n') }
            append('\n')
        }
        runCatching { File(context.filesDir, "crash.log").appendText(text) }
            .onFailure { Log.w(TAG, "could not write ANR trace: ${it.message}") }
        Log.e(TAG, "UI thread blocked for ${TIMEOUT_MS}ms")
    }
}
