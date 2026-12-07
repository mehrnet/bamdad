package com.mehrnet.bamdad

import android.os.ParcelFileDescriptor
import android.util.Log
import androidx.annotation.Keep
import org.json.JSONArray
import org.json.JSONObject

/**
 * Userspace OpenVPN probe bridge.
 *
 * OpenVPN 3 normally writes IP packets to the Android VpnService tun. In probe
 * mode it writes them to one end of a SOCK_SEQPACKET socketpair instead; the
 * Go netstack reads that peer, turns TCP connections into a loopback SOCKS5
 * listener, and the Rust HTTP prober measures through it. No VpnService slot
 * is taken and the live connection is untouched.
 */
@Keep
object OpenVpnProbe {
    private const val TAG = "BamdadOpenVpnProbe"

    @Volatile
    private var port = 0

    @Volatile
    private var running = false

    @Volatile
    private var error: String? = null

    /** Called from the OpenVPN worker when the tun builder is established. */
    @Keep
    fun establishProbeTun(payload: String, fd: Int): Int {
        val json = runCatching { JSONObject(payload) }.getOrNull() ?: run {
            closeFd(fd)
            running = false
            return -1
        }
        val addresses = json.optJSONArray("addresses") ?: JSONArray()
        val addressList = buildList {
            for (index in 0 until addresses.length()) {
                val entry = addresses.optJSONObject(index) ?: continue
                val address = entry.optString("addr")
                if (address.isNotEmpty()) add(address)
            }
        }.joinToString(",")
        val dns = json.optJSONArray("dns") ?: JSONArray()
        val dnsList = buildList {
            for (index in 0 until dns.length()) {
                val value = dns.optString(index)
                if (value.isNotEmpty()) add(value)
            }
        }.joinToString(",")
        val mtu = json.optInt("mtu", 0).let { if (it > 0) it else 1280 }
        val previous = port
        if (previous > 0) NativeProbe.awgProbeStop(previous)
        val started = runCatching {
            NativeProbe.load()
            NativeProbe.awgProbeStartPacket(fd, addressList, dnsList, mtu)
        }.getOrElse {
            Log.e(TAG, "netstack start threw: ${it.message}")
            closeFd(fd)
            running = false
            return -1
        }
        if (started <= 0) {
            // Go closes the peer fd on every failure path.
            Log.e(TAG, "netstack start failed")
            running = false
            return -1
        }
        port = started
        Log.i(TAG, "netstack ready on $started")
        return 0
    }

    @Keep
    fun onEvent(json: String) {
        val event = runCatching { JSONObject(json) }.getOrNull() ?: return
        val name = event.optString("name")
        val info = event.optString("info")
        if (name == "CONNECTED") {
            Log.i(TAG, "connected")
            return
        }
        if (event.optBoolean("fatal", false) ||
            name == "AUTH_FAILED" ||
            name == "TUN_SETUP_FAILED"
        ) {
            error = if (info.isBlank()) name else "$name: $info"
            running = false
            Log.e(TAG, "probe failed: $error")
        }
    }

    @Keep
    fun onLog(line: String) {
        Log.d(TAG, line)
    }

    /** Keep the OpenVPN transport on the physical network when possible. */
    @Keep
    fun protect(fd: Int): Boolean {
        MainActivity.bindSocketToPhysicalNetwork(fd)
        return true
    }

    @Keep
    fun teardown(disconnect: Boolean) {}

    fun probe(config: String, username: String, password: String): Int {
        synchronized(this) {
            stopLocked()
            port = 0
            error = null
            running = true
            OpenVpnNative.nativeAttach(this)
            OpenVpnNative.nativeProbeConnect(config, username, password, "", "Bamdad probe")
            val deadline = System.currentTimeMillis() + 20_000
            while (System.currentTimeMillis() < deadline) {
                val ready = port
                if (ready > 0) return ready
                if (!running) {
                    Log.w(TAG, "probe did not start: ${error ?: "stopped"}")
                    stopLocked()
                    return 0
                }
                Thread.sleep(50)
            }
            Log.w(TAG, "probe timed out waiting for the tun")
            stopLocked()
            return 0
        }
    }

    fun stop() {
        synchronized(this) { stopLocked() }
    }

    fun lastError(): String = error.orEmpty()

    private fun stopLocked() {
        running = false
        OpenVpnNative.nativeStop()
        // Shutdown is bounded and may wait for the worker to release the tun.
        OpenVpnNative.nativeShutdown()
        val active = port
        port = 0
        if (active > 0) NativeProbe.awgProbeStop(active)
    }

    private fun closeFd(fd: Int) {
        runCatching { ParcelFileDescriptor.adoptFd(fd).close() }
    }
}
