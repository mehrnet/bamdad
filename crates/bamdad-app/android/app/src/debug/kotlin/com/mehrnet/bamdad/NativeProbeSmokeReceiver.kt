package com.mehrnet.bamdad

import android.content.BroadcastReceiver
import android.content.Context
import android.content.Intent
import android.util.Log
import org.json.JSONObject
import java.io.File
import java.net.HttpURLConnection
import java.net.InetAddress
import java.net.InetSocketAddress
import java.net.Proxy
import java.net.URL
import javax.net.ssl.HttpsURLConnection

/**
 * Debug-only smoke hook for the userspace native probes.
 *
 * The probes normally run from Rust's ping path. This receiver lets the
 * emulator smoke workflows exercise the same Kotlin/Go bridge without UI
 * coordinate guessing: it starts a config, requests one HTTPS HEAD through the
 * loopback SOCKS listener, and logs the result.
 */
class NativeProbeSmokeReceiver : BroadcastReceiver() {
    override fun onReceive(context: Context, intent: Intent) {
        val backupPath = intent.getStringExtra("importBackupPath")
        if (backupPath != null) {
            val pending = goAsync()
            Thread {
                try {
                    val text = File(backupPath).readText()
                    Log.i(TAG, "backup-import-begin chars=${text.length}")
                    android.os.Handler(android.os.Looper.getMainLooper()).post {
                        try {
                            MainActivity.nativeImportBackup(text)
                            Log.i(TAG, "backup-import-dispatched")
                        } catch (error: Throwable) {
                            Log.e(TAG, "backup-import-call-failed", error)
                        } finally {
                            pending.finish()
                        }
                    }
                } catch (error: Throwable) {
                    Log.e(TAG, "backup-import-read-failed ${error.javaClass.simpleName}: ${error.message}")
                    pending.finish()
                }
            }.start()
            return
        }
        val backupUri = intent.getStringExtra("importBackupUri")
        if (backupUri != null) {
            Log.i(TAG, "backup-uri-requested")
            MainActivity.debugImportBackupUri(backupUri)
            return
        }
        if (intent.getBooleanExtra("openBackupPicker", false)) {
            Log.i(TAG, "backup-picker-open-requested")
            MainActivity.openBackupFile()
            return
        }
        if (intent.getBooleanExtra("confirmBackupWarning", false)) {
            Log.i(TAG, "backup-confirm-requested")
            MainActivity.nativeDebugConfirmWarning()
            return
        }
        val splitJson = intent.getStringExtra("validateSplit")
        if (splitJson != null) {
            val result = MainActivity.debugValidateSplitOptions(splitJson)
            if (result == "ok") {
                Log.i(TAG, "split-options-ok")
            } else {
                Log.i(TAG, "split-options-rejected $result")
            }
            return
        }
        if (intent.getBooleanExtra("validateCapture", false)) {
            val split = CidrRoutes.parseAll(
                listOf("0.0.0.0/1", "128.0.0.0/1", "::/1", "8000::/1"),
            )
            val partial = CidrRoutes.parseAll(listOf("0.0.0.0/1", "192.168.0.0/16"))
            val allBypass = TunnelOptions.validateOptionsPayload(
                """{"split_mode":"off"}""",
                selfPackage = null,
                ipv6Captured = true,
            ) == null
            val fullBypassRejected = TunnelOptions.validateOptionsPayload(
                """{"split_mode":"off","bypass":["0.0.0.0/0","::/0"]}""",
                selfPackage = null,
                ipv6Captured = true,
            )?.contains("IPv4") == true
            val ordinaryBypassAccepted = TunnelOptions.validateOptionsPayload(
                """{"split_mode":"off","bypass":["192.168.0.0/16","203.0.113.9/32"]}""",
                selfPackage = null,
                ipv6Captured = true,
            ) == null
            val wireguardDefault = WireGuardConfig.coversDefaultIpv4(
                "AllowedIPs = 0.0.0.0/0, ::/0\n",
            )
            val wireguardPartialExcluded = !WireGuardConfig.coversDefaultIpv4(
                "AllowedIPs = 10.0.0.0/8\n",
            )
            val wireguardFamilyBypassRejected = runCatching {
                TunnelOptions.configure("""{"split_mode":"off","bypass":["0.0.0.0/0"]}""")
                WireGuardConfig.applyTunnelOptions("AllowedIPs = 0.0.0.0/0, ::/0\n")
            }.isFailure
            val multiPeerPrepared = WireGuardConfig.prepare(
                """
                [Interface]
                Address = 10.0.0.2/32
                [Peer]
                PublicKey = first
                Endpoint = 203.0.113.5:51820
                AllowedIPs = 0.0.0.0/0
                [Peer]
                PublicKey = second
                Endpoint = 198.51.100.7:51820
                AllowedIPs = 0.0.0.0/0
                """.trimIndent(),
            )
            val multiPeerAllowed = multiPeerPrepared.lines()
                .filter { it.trim().startsWith("AllowedIPs", ignoreCase = true) }
                .flatMap { line ->
                    line.substringAfter('=').split(',').mapNotNull { value ->
                        CidrRoutes.parse(value.trim())
                    }
                }
            val multiPeerEndpointsExcluded = multiPeerAllowed.isNotEmpty() &&
                CidrRoutes.parse("203.0.113.5")?.let { point ->
                    CidrRoutes.subtract(point, multiPeerAllowed).isNotEmpty()
                } == true &&
                CidrRoutes.parse("198.51.100.7")?.let { point ->
                    CidrRoutes.subtract(point, multiPeerAllowed).isNotEmpty()
                } == true
            val ipsecFlags = IpSecConfig.parse(
                "<vpnprofile><type>ikev2-cert</type><server>2001:db8::1</server><flags>32</flags></vpnprofile>",
            )
            TunnelOptions.configure("""{"split_mode":"off"}""")
            val ok = allBypass && fullBypassRejected && ordinaryBypassAccepted &&
                wireguardDefault && wireguardPartialExcluded && wireguardFamilyBypassRejected &&
                multiPeerEndpointsExcluded &&
                ipsecFlags.type == "ikev2-cert" && ipsecFlags.ipv6Transport &&
                CidrRoutes.coversDefault(split, ipv6 = false) &&
                CidrRoutes.coversDefault(split, ipv6 = true) &&
                !CidrRoutes.coversDefault(partial, ipv6 = false)
            if (ok) {
                Log.i(TAG, "capture-default-ok")
            } else {
                Log.e(TAG, "capture-default-failed")
            }
            return
        }
        val httpUrl = intent.getStringExtra("httpUrl")
        if (httpUrl != null) {
            // Direct request from this app's UID. While a native tunnel owns
            // the default route the VPN must capture it; no SOCKS proxy is
            // involved, so this exercises the same path as ordinary apps.
            val pending = goAsync()
            Thread {
                val started = System.nanoTime()
                var dnsMs = 0L
                try {
                    val target = URL(httpUrl)
                    val dnsStarted = System.nanoTime()
                    val addresses = runCatching { InetAddress.getAllByName(target.host) }.getOrNull()
                    dnsMs = (System.nanoTime() - dnsStarted) / 1_000_000
                    Log.i(
                        TAG,
                        "native-http-dns ${target.host} ms=$dnsMs addresses=" +
                            addresses?.joinToString(",") { it.hostAddress.orEmpty() }.orEmpty(),
                    )
                    val connection = target.openConnection() as HttpURLConnection
                    connection.connectTimeout = 15_000
                    connection.readTimeout = 15_000
                    connection.instanceFollowRedirects = false
                    val connectStarted = System.nanoTime()
                    val code = connection.responseCode
                    val connectMs = (System.nanoTime() - connectStarted) / 1_000_000
                    val elapsed = (System.nanoTime() - started) / 1_000_000
                    Log.i(
                        TAG,
                        "native-http-ok code=$code ms=$elapsed dns_ms=$dnsMs connect_ms=$connectMs url=$httpUrl",
                    )
                    connection.disconnect()
                } catch (error: Throwable) {
                    val elapsed = (System.nanoTime() - started) / 1_000_000
                    Log.e(
                        TAG,
                        "native-http-failed ${error.javaClass.simpleName}: ${error.message}" +
                            " ms=$elapsed dns_ms=$dnsMs url=$httpUrl",
                    )
                } finally {
                    pending.finish()
                }
            }.start()
            return
        }
        if (intent.getBooleanExtra("logBurst", false)) {
            val pending = goAsync()
            Thread {
                try {
                    for (index in 0 until 200) {
                        MainActivity.nativeLog("native-log-burst $index")
                    }
                    // Open a new throttle window so the suppression count is
                    // emitted to logcat for the smoke assertion.
                    Thread.sleep(1100)
                    MainActivity.nativeLog("native-log-burst-end")
                    Log.i(TAG, "native-log-burst-done")
                } finally {
                    pending.finish()
                }
            }.start()
            return
        }
        val path = intent.getStringExtra("path") ?: return
        val rust = intent.getBooleanExtra("rust", false)
        val kind = intent.getStringExtra("kind") ?: "wireguard"
        val username = intent.getStringExtra("username").orEmpty()
        val password = intent.getStringExtra("password").orEmpty()
        val pending = goAsync()
        Thread {
            try {
                val config = runCatching { File(path).readText() }.getOrNull() ?: run {
                    Log.e(TAG, "native-probe-failed cannot read $path")
                    return@Thread
                }
                if (rust) {
                    val result = MainActivity.nativeProbeSmoke(config)
                    if (result.startsWith("ok:")) {
                        Log.i(TAG, "native-probe-rust-ok ms=${result.removePrefix("ok:")}")
                    } else {
                        Log.e(TAG, "native-probe-rust-failed $result")
                    }
                    return@Thread
                }
                val port = if (kind == "openvpn") {
                    val request = JSONObject()
                        .put("config", config)
                        .put("username", username)
                        .put("password", password)
                        .toString()
                    MainActivity.probeOpenVpnConfig(request).toIntOrNull()
                } else {
                    val request = JSONObject().put("config", config).toString()
                    MainActivity.probeNativeConfig(request).toIntOrNull()
                }
                if (port == null) {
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
                    if (kind == "openvpn") {
                        MainActivity.stopOpenVpnProbe()
                    } else {
                        MainActivity.stopNativeProbe(port.toString())
                    }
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
