package com.mehrnet.bamdad

import android.content.Context
import android.util.Log
import java.io.File

/**
 * Owns the Android proxy tunnel forwarder.
 *
 * Unlike the old xjasonlyu/tun2socks child process, hev-socks5-tunnel is a
 * lightweight C library loaded in-process. It reads the VpnService descriptor
 * directly, uses lwIP instead of a second Go runtime/network stack, and avoids
 * per-packet loopback SOCKS round trips through a separate process.
 */
object HevForwarder {
    private const val TAG = "BamdadHev"
    private val lock = Any()

    private var generation = 0L
    private var monitorVersion = 0L
    private var monitor: Thread? = null
    private var stopping = true

    fun start(context: Context, fd: Int, socksPort: Int, newGeneration: Long): Boolean {
        synchronized(lock) {
            stopLocked()
            val config = File(context.filesDir, "hev-socks5-tunnel.yaml")
            val yaml = """
                tunnel:
                  mtu: 1400
                  ipv4: 172.19.0.1
                  ipv6: 'fdfe:dcba:9876::1'
                socks5:
                  port: $socksPort
                  address: 127.0.0.1
                  udp: 'udp'
                misc:
                  tcp-read-write-timeout: 300000
                  udp-read-write-timeout: 60000
                  log-level: warn
            """.trimIndent() + "\n"
            val started = try {
                config.writeText(yaml)
                HevTunnel.TProxyStartService(config.absolutePath, fd)
            } catch (error: Throwable) {
                Log.e(TAG, "hev-socks5-tunnel start failed", error)
                false
            }
            if (!started) {
                Log.e(TAG, "hev-socks5-tunnel rejected the tunnel config")
                return false
            }
            generation = newGeneration
            stopping = false
            monitorVersion += 1
            val token = monitorVersion
            val thread = Thread({ monitorLoop(token) }, "bamdad-hev-monitor")
            thread.isDaemon = true
            monitor = thread
            thread.start()
            Log.i(TAG, "hev tunnel started (socks 127.0.0.1:$socksPort)")
            runCatching { MainActivity.nativeLog("hev tunnel started (socks 127.0.0.1:$socksPort)") }
            return true
        }
    }

    /** Reuses the live in-process forwarder for a new connection generation. */
    fun updateGeneration(newGeneration: Long): Boolean {
        synchronized(lock) {
            if (stopping || monitor == null) return false
            val alive = runCatching { HevTunnel.TProxyIsRunning() }.getOrDefault(false)
            if (!alive) return false
            generation = newGeneration
            return true
        }
    }

    fun stop() {
        val thread: Thread?
        synchronized(lock) {
            thread = monitor
            if (stopping && thread == null) return
            stopLocked()
        }
        runCatching { thread?.join(1200) }
        Log.i(TAG, "hev tunnel stopped")
    }

    private fun stopLocked() {
        monitorVersion += 1
        stopping = true
        generation = 0L
        val old = monitor
        monitor = null
        try {
            HevTunnel.TProxyStopService()
        } catch (error: Throwable) {
            Log.w(TAG, "hev-socks5-tunnel stop failed: ${error.message}")
        }
        old?.interrupt()
    }

    private fun monitorLoop(token: Long) {
        while (true) {
            try {
                Thread.sleep(500)
            } catch (_: InterruptedException) {
                return
            }
            val current = synchronized(lock) { token == monitorVersion && !stopping }
            if (!current) return
            val alive = runCatching { HevTunnel.TProxyIsRunning() }.getOrDefault(false)
            if (alive) continue
            var failedGeneration = 0L
            synchronized(lock) {
                if (token != monitorVersion || stopping) return
                failedGeneration = generation
                stopping = true
                generation = 0L
                monitor = null
            }
            if (failedGeneration > 0L) {
                Log.w(TAG, "hev tunnel exited unexpectedly")
                runCatching { MainActivity.nativeLog("hev tunnel exited unexpectedly") }
                runCatching { MainActivity.nativeProxyForwarderFailed(failedGeneration) }
            }
            return
        }
    }
}
