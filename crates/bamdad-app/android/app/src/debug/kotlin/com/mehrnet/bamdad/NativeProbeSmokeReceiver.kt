package com.mehrnet.bamdad

import android.content.BroadcastReceiver
import android.content.Context
import android.content.Intent
import android.util.Log
import org.json.JSONObject
import java.io.File
import java.net.InetSocketAddress
import java.net.Proxy
import java.net.URL
import javax.net.ssl.HttpsURLConnection

/**
 * Debug-only smoke hook for the userspace WireGuard/AmneziaWG probe.
 *
 * The native probe normally runs from Rust's ping path. This receiver lets the
 * emulator smoke workflow exercise the same Kotlin/Go bridge without UI
 * coordinate guessing: it starts a config, requests one HTTPS HEAD through the
 * loopback SOCKS listener, and logs the result.
 */
class NativeProbeSmokeReceiver : BroadcastReceiver() {
    override fun onReceive(context: Context, intent: Intent) {
        val path = intent.getStringExtra("path") ?: return
        val pending = goAsync()
        Thread {
            try {
                val config = runCatching { File(path).readText() }.getOrNull() ?: run {
                    Log.e(TAG, "native-probe-failed cannot read $path")
                    return@Thread
                }
                val request = JSONObject().put("config", config).toString()
                val port = MainActivity.probeNativeConfig(request).toIntOrNull() ?: run {
                    Log.e(TAG, "native-probe-failed backend did not start")
                    return@Thread
                }
                try {
                    val proxy = Proxy(Proxy.Type.SOCKS, InetSocketAddress("127.0.0.1", port))
                    val connection = URL("https://www.gstatic.com/generate_204")
                        .openConnection(proxy) as HttpsURLConnection
                    connection.requestMethod = "HEAD"
                    connection.connectTimeout = 15_000
                    connection.readTimeout = 15_000
                    connection.instanceFollowRedirects = false
                    val started = System.nanoTime()
                    val code = connection.responseCode
                    val elapsed = (System.nanoTime() - started) / 1_000_000
                    Log.i(TAG, "native-probe-ok code=$code ms=$elapsed")
                    connection.disconnect()
                } catch (error: Throwable) {
                    Log.e(TAG, "native-probe-failed ${error.message}")
                } finally {
                    MainActivity.stopNativeProbe(port.toString())
                }
            } finally {
                pending.finish()
            }
        }.start()
    }

    private companion object {
        const val TAG = "BamdadNativeProbe"
    }
}
