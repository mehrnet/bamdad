package com.mehrnet.bamdad

import android.content.Context
import android.content.Intent
import android.net.IpPrefix
import android.net.VpnService
import android.os.Build
import android.util.Log
import androidx.annotation.Keep
import org.json.JSONArray
import org.json.JSONObject
import java.net.InetAddress

/**
 * VpnService that owns the tun device for the OpenVPN 3 core.
 *
 * The native client builds the tun configuration (addresses, routes, DNS) and
 * calls [establishTun]; the returned descriptor is used directly by the core,
 * so no tun2socks is involved.
 */
class OpenVpnService : VpnService() {
    companion object {
        private const val TAG = "BamdadOpenVpn"

        const val ACTION_START = "com.mehrnet.bamdad.openvpn.START"
        const val ACTION_STOP = "com.mehrnet.bamdad.openvpn.STOP"
        const val EXTRA_CONFIG = "config"
        const val EXTRA_USERNAME = "username"
        const val EXTRA_PASSWORD = "password"

        @Volatile
        private var status = TunnelStatus(TunnelState.DOWN)

        /**
         * Rust owns reconnect backoff and attempt accounting. The OpenVPN core
         * would otherwise retry forever in a nested loop invisible to the app
         * state machine, so the first transport loss ends this attempt and
         * lets the controller schedule the next one.
         */
        private const val MAX_RECONNECTS = 1

        @Volatile
        private var reconnects = 0
        /** The core lost the transport and is in its own restart cycle. */
        @Volatile
        private var restarting = false
        /** A session was up at least once, so a later loss is not a failed connect. */
        @Volatile
        private var hadConnection = false

        @Volatile
        private var instance: OpenVpnService? = null

        @Volatile
        private var observer: ((TunnelStatus) -> Unit)? = null

        fun setObserver(listener: ((TunnelStatus) -> Unit)?) {
            observer = listener
        }

        fun snapshot(): TunnelStatus = status

        /** True once the service is gone and the VPN slot is free. */
        fun released(): Boolean = instance == null

        /** Exclude a probe socket from this live VPN when it owns the slot. */
        fun protectSocket(fd: Int): Boolean = instance?.protect(fd) == true

        /** Whether the live OpenVPN TUN captures Bamdad's own probe traffic. */
        @JvmStatic
        fun capturesAppTraffic(): Boolean? = instance?.let { it.appTrafficCaptured }

        private fun update(newStatus: TunnelStatus) {
            status = newStatus
            observer?.invoke(newStatus)
        }

        fun start(context: Context, profile: TunnelProfile, username: String = "", password: String = "") {
            reconnects = 0
            restarting = false
            hadConnection = false
            update(TunnelStatus(TunnelState.CONNECTING, endpoint = remoteOf(profile.config)))
            val intent = Intent(context, OpenVpnService::class.java).apply {
                action = ACTION_START
                putExtra(EXTRA_CONFIG, profile.config)
                putExtra(EXTRA_USERNAME, username)
                putExtra(EXTRA_PASSWORD, password)
            }
            context.startService(intent)
        }

        fun stop(context: Context) {
            instance?.stopping = true
            runCatching { OpenVpnNative.nativeStop() }
            // The detached tun fd belongs to the core. Wait for it to close
            // before the service goes away, otherwise the Android VPN can stay
            // "connected" with no notification and no service to stop it.
            runCatching { OpenVpnNative.nativeShutdown() }
            runCatching {
                context.stopService(Intent(context, OpenVpnService::class.java))
            }
            update(TunnelStatus(TunnelState.DOWN, endpoint = status.endpoint))
        }

        fun statistics(): Pair<Long, Long> {
            val text = runCatching { OpenVpnNative.nativeStats() }.getOrNull() ?: return 0L to 0L
            return runCatching {
                val json = JSONObject(text)
                json.optLong("in", 0L) to json.optLong("out", 0L)
            }.getOrDefault(0L to 0L)
        }

        private fun remoteOf(config: String): String {
            for (line in config.lineSequence()) {
                val parts = line.trim().split(Regex("\\s+"))
                if (parts.size >= 2 && parts[0].equals("remote", ignoreCase = true)) {
                    return if (parts.size >= 3) "${parts[1]}:${parts[2]}" else parts[1]
                }
            }
            return ""
        }
    }

    private var established = false
    @Volatile
    private var appTrafficCaptured = false
    @Volatile
    private var starting = false
    /** This instance is being deliberately stopped/replaced by Bamdad. */
    private var stopping = false

    override fun onCreate() {
        super.onCreate()
        instance = this
        // OpenVPN probes share the process-global native core. Abandon any
        // in-flight probe before attaching the live service so the probe's
        // cleanup cannot stop the user's tunnel later.
        OpenVpnProbe.abandonForLiveService()
        try {
            OpenVpnNative.nativeAttach(this)
        } catch (error: Throwable) {
            Log.e(TAG, "could not attach native service", error)
        }
    }

    override fun onStartCommand(intent: Intent?, flags: Int, startId: Int): Int {
        when (intent?.action) {
            ACTION_STOP -> {
                stopping = true
                stopSession()
                return START_NOT_STICKY
            }
            ACTION_START -> {
                stopping = false
                val config = intent.getStringExtra(EXTRA_CONFIG)
                if (config.isNullOrBlank()) {
                    update(TunnelStatus(TunnelState.ERROR, error = "Empty OpenVPN profile"))
                    stopSelf()
                    return START_NOT_STICKY
                }
                val username = intent.getStringExtra(EXTRA_USERNAME).orEmpty()
                val password = intent.getStringExtra(EXTRA_PASSWORD).orEmpty()
                if (starting) {
                    // A second start on the same service would run two cores
                    // against one VpnService and one JNI callback target.
                    Log.w(TAG, "ignoring a duplicate OpenVPN start")
                    return START_NOT_STICKY
                }
                starting = true
                val guiVersion = "Bamdad " + runCatching {
                    packageManager.getPackageInfo(packageName, 0).versionName
                }.getOrNull().orEmpty().ifBlank { "unknown" }
                Thread({
                    try {
                        OpenVpnNative.nativeConnect(config, username, password, "", guiVersion)
                    } catch (error: Throwable) {
                        Log.e(TAG, "native connect failed", error)
                        update(
                            TunnelStatus(
                                TunnelState.ERROR,
                                endpoint = status.endpoint,
                                error = error.message ?: "OpenVPN failed",
                            ),
                        )
                    } finally {
                        starting = false
                    }
                }, "bamdad-openvpn").start()
                return START_NOT_STICKY
            }
        }
        return START_NOT_STICKY
    }

    /**
     * Applies a "not connected" update unless the session already ended in an
     * error. The core calls `teardown` right after a failed TUN setup, and
     * overwriting that error with DOWN made the backend wait for its timeout
     * instead of reporting the real failure.
     */
    private fun updateUnlessFailed(newStatus: TunnelStatus) {
        if (status.state == TunnelState.ERROR) return
        update(newStatus)
    }

    /** State while the core is restarting a previously connected session. */
    private fun restartState(): TunnelState =
        if (hadConnection) TunnelState.RECONNECTING else TunnelState.CONNECTING

    private fun stopSession() {
        runCatching { OpenVpnNative.nativeStop() }
        releaseTun()
        update(TunnelStatus(TunnelState.DOWN, endpoint = status.endpoint))
        stopSelf()
    }

    private fun releaseTun() {
        // The descriptor was detached and handed to the core; it closes it on
        // teardown. Dropping the reference here is only bookkeeping.
        established = false
    }

    // -----------------------------------------------------------------------
    // Called from the native OpenVPN 3 worker
    // -----------------------------------------------------------------------

    @Keep
    fun establishTun(payload: String): Int {
        synchronized(this) {
            if (established) return -1
            val json = runCatching { JSONObject(payload) }.getOrNull() ?: return -1

            val builder = Builder()
                .setSession(json.optString("session").ifBlank { "Bamdad" })
                .setBlocking(false)

            val mtu = json.optInt("mtu", 0)
            if (mtu > 0) builder.setMtu(mtu)
            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q) {
                builder.setMetered(false)
            }
            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.LOLLIPOP_MR1) {
                builder.setUnderlyingNetworks(null)
            }

            var setupError: String? = null
            fun setupFailed(message: String, error: Throwable? = null) {
                Log.w(TAG, message + (error?.let { ": ${it.message}" } ?: ""))
                if (setupError == null) setupError = message
            }

            var localAddress = ""
            var sawIpv6 = false
            val configuredAddresses = mutableListOf<String>()
            val configuredDns = mutableListOf<String>()
            var coreExcludeCount = 0
            val pushedRoutes = mutableListOf<Cidr>()
            val addresses = json.optJSONArray("addresses") ?: JSONArray()
            for (index in 0 until addresses.length()) {
                val entry = addresses.optJSONObject(index) ?: continue
                val address = entry.optString("addr")
                val ipv6 = entry.optBoolean("ipv6") || address.contains(':')
                if (ipv6) sawIpv6 = true
                val prefix = entry.optInt("prefix", if (ipv6) 128 else 32)
                try {
                    builder.addAddress(InetAddress.getByName(address), prefix)
                    configuredAddresses.add("$address/$prefix")
                    if (localAddress.isEmpty()) localAddress = "$address/$prefix"
                } catch (error: Throwable) {
                    setupFailed("addAddress $address/$prefix failed", error)
                }
            }

            val modernExclude = Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU
            val routeEntries = mutableListOf<Triple<String, Int, Boolean>>()
            val routes = json.optJSONArray("routes") ?: JSONArray()
            for (index in 0 until routes.length()) {
                val entry = routes.optJSONObject(index) ?: continue
                val address = entry.optString("addr")
                val ipv6 = entry.optBoolean("ipv6") || address.contains(':')
                if (ipv6) sawIpv6 = true
                val prefix = entry.optInt("prefix", if (ipv6) 128 else 32)
                CidrRoutes.parse("$address/$prefix")?.let { pushedRoutes.add(it) }
                routeEntries.add(Triple(address, prefix, ipv6))
            }

            val pushedDns = mutableListOf<String>()
            if (TunnelOptions.dns.isEmpty()) {
                val dns = json.optJSONArray("dns") ?: JSONArray()
                for (index in 0 until dns.length()) {
                    val address = dns.optString(index)
                    if (address.isBlank()) continue
                    if (!sawIpv6 && address.contains(':')) {
                        Log.w(TAG, "skipping pushed IPv6 DNS $address without an IPv6 route")
                        continue
                    }
                    pushedDns.add(address)
                }
            }
            val effectiveDns = when {
                TunnelOptions.dns.isNotEmpty() -> TunnelOptions.dns
                pushedDns.isNotEmpty() -> pushedDns
                else -> buildList {
                    add("1.1.1.1")
                    add("8.8.8.8")
                    if (sawIpv6) add("2606:4700:4700::1111")
                }
            }
            val dnsCidrs = effectiveDns.mapNotNull { CidrRoutes.parse(it.trim()) }
            fun coversDns(cidr: Cidr): Boolean =
                dnsCidrs.any { address -> CidrRoutes.contains(cidr, address) }
            val bypass = TunnelOptions.bypassKeepingDns(TunnelOptions.bypass, effectiveDns)
            for ((address, prefix, _) in routeEntries) {
                // API 33 subtracts bypass ranges directly. Older releases have
                // no excludeRoute, so every pushed route is cut into its
                // complement prefixes first. Country lists are large, so the
                // exclude path matters for connect time and the route table.
                try {
                    if (modernExclude || bypass.isEmpty()) {
                        builder.addRoute(InetAddress.getByName(address), prefix)
                    } else {
                        for (route in TunnelOptions.bypassRoutes("$address/$prefix", bypass)) {
                            builder.addRoute(InetAddress.getByName(route.address), route.prefix)
                        }
                    }
                } catch (error: Throwable) {
                    setupFailed("addRoute $address/$prefix failed", error)
                }
            }

            if (modernExclude) {
                for (cidr in bypass) {
                    if (cidr.ipv6 && !sawIpv6) continue
                    try {
                        builder.excludeRoute(IpPrefix(InetAddress.getByName(cidr.address), cidr.prefix))
                    } catch (error: Throwable) {
                        setupFailed("excludeRoute $cidr failed", error)
                    }
                }
            }

            val excluded = json.optJSONArray("exclude_routes") ?: JSONArray()
            coreExcludeCount = excluded.length()
            if (modernExclude) {
                for (index in 0 until excluded.length()) {
                    val entry = excluded.optJSONObject(index) ?: continue
                    val address = entry.optString("addr")
                    val ipv6 = entry.optBoolean("ipv6")
                    val prefix = entry.optInt("prefix", if (ipv6) 128 else 32)
                    val cidr = CidrRoutes.parse("$address/$prefix")
                    if (cidr != null && coversDns(cidr)) {
                        Log.i(TAG, "keeping core exclude $cidr inside tunnel for DNS")
                        continue
                    }
                    try {
                        builder.excludeRoute(IpPrefix(InetAddress.getByName(address), prefix))
                    } catch (error: Throwable) {
                        setupFailed("excludeRoute $address/$prefix failed", error)
                    }
                }
            }

            var dnsConfigured = false
            if (TunnelOptions.dns.isEmpty()) {
                for (address in pushedDns) {
                    try {
                        builder.addDnsServer(InetAddress.getByName(address))
                        configuredDns.add(address)
                        dnsConfigured = true
                    } catch (error: Throwable) {
                        setupFailed("addDnsServer $address failed", error)
                    }
                }
            }
            if (TunnelOptions.dns.isNotEmpty()) {
                configuredDns.addAll(TunnelOptions.dns)
            }
            TunnelOptions.apply(builder, packageName, sawIpv6)?.let {
                setupFailed("VPN options $it")
            }
            if (TunnelOptions.dns.isEmpty() && !dnsConfigured) {
                TunnelOptions.addFallbackDns(builder, sawIpv6)?.let {
                    setupFailed("DNS options $it")
                }
                configuredDns.addAll(listOf("1.1.1.1", "8.8.8.8"))
                if (sawIpv6) configuredDns.add("2606:4700:4700::1111")
            }
            if (setupError != null) {
                MainActivity.nativeLog("BamdadOpenVpn: setup failed: $setupError")
                update(
                    TunnelStatus(
                        TunnelState.ERROR,
                        endpoint = status.endpoint,
                        error = "Android VPN setup failed: $setupError",
                    ),
                )
                return -1
            }

            val fd = try {
                builder.establish()
            } catch (error: Throwable) {
                Log.e(TAG, "establish failed", error)
                null
            }
            if (fd == null) {
                update(
                    TunnelStatus(
                        TunnelState.ERROR,
                        endpoint = status.endpoint,
                        error = "Android rejected the VPN interface",
                    ),
                )
                return -1
            }

            established = true
            appTrafficCaptured =
                CidrRoutes.coversDefault(pushedRoutes, ipv6 = false) &&
                    TunnelOptions.appIsCaptured(packageName)
            val summary = buildString {
                append("addr=").append(configuredAddresses.joinToString(",").ifEmpty { "-" })
                append(" routes=").append(pushedRoutes.size)
                append(" routeDefault=").append(CidrRoutes.coversDefault(pushedRoutes, ipv6 = false))
                append(" excludes=").append(coreExcludeCount)
                append(" bypass=").append(TunnelOptions.bypass.size)
                append(" bypassActive=").append(bypass.size)
                append(" dns=").append(configuredDns.joinToString(",").ifEmpty { "-" })
                append(" split=").append(TunnelOptions.splitMode)
                append('/').append(TunnelOptions.splitAppsFor(packageName).size)
                append(" selfCaptured=").append(appTrafficCaptured)
            }
            MainActivity.nativeLog("BamdadOpenVpn: tun $summary")
            update(status.copy(localAddress = localAddress))
            Log.i(TAG, "tun established local=$localAddress mtu=$mtu $summary")
            return fd.detachFd()
        }
    }

    @Keep
    fun teardown(disconnect: Boolean) {
        Log.i(TAG, "tun teardown (disconnect=$disconnect)")
        releaseTun()
        if (disconnect) {
            updateUnlessFailed(TunnelStatus(TunnelState.DOWN, endpoint = status.endpoint))
            stopSelf()
        } else if (status.state != TunnelState.ERROR) {
            // The core is still tearing down mid-connect; keep the connecting
            // state until the controller owns the next attempt.
            update(
                TunnelStatus(
                    restartState(),
                    endpoint = status.endpoint,
                ),
            )
        }
    }

    @Keep
    fun onEvent(payload: String) {
        val event = runCatching { JSONObject(payload) }.getOrNull() ?: return
        val name = event.optString("name")
        val info = event.optString("info")
        // `fatal` marks a terminal event from the core. Transport/tun errors
        // are also terminal for this attempt because Rust owns the reconnect
        // policy and backoff.
        val fatal = event.optBoolean("fatal")
        MainActivity.nativeLog("BamdadOpenVpn: event $name${if (info.isNotBlank()) " $info" else ""}")

        // Once stopped or terminal, later core events must not paint
        // Connected/Connecting over the error or a new session.
        if (stopping || status.state == TunnelState.ERROR) return
        val terminal = false
        when (name) {
            "CONNECTED" -> {
                reconnects = 0
                restarting = false
                hadConnection = true
                update(TunnelStatus(TunnelState.UP, endpoint = status.endpoint, localAddress = status.localAddress))
            }
            "TRANSPORT_ERROR", "TUN_ERROR", "TUN_IFACE_DISABLED" -> {
                // The controller owns the retry loop. Report the first
                // transport failure as terminal so there is never an inner
                // OpenVPN retry running alongside the Rust backoff timer.
                restarting = false
                if (!terminal) {
                    update(
                        TunnelStatus(
                            TunnelState.ERROR,
                            endpoint = status.endpoint,
                            error = if (hadConnection) {
                                "OpenVPN connection lost"
                            } else {
                                "OpenVPN could not connect"
                            },
                        ),
                    )
                }
            }
            "CLIENT_RESTART" -> {
                // Informational; the transport error event that follows owns
                // the terminal transition.
                restarting = true
                if (!terminal && status.state != TunnelState.UP) {
                    update(
                        TunnelStatus(
                            restartState(),
                            endpoint = status.endpoint,
                        ),
                    )
                }
            }
            "DISCONNECTED" -> {
                updateUnlessFailed(TunnelStatus(TunnelState.DOWN, endpoint = status.endpoint))
            }
            "RECONNECTING" -> {
                reconnects++
                restarting = true
                if (!terminal) {
                    if (reconnects >= MAX_RECONNECTS) {
                        // The core retries transport failures forever. Report
                        // the failure so the backend (and the bar) can stop
                        // waiting and the retry loop can be shut down.
                        update(
                            TunnelStatus(
                                TunnelState.ERROR,
                                endpoint = status.endpoint,
                                error = if (hadConnection) {
                                    "OpenVPN connection lost"
                                } else {
                                    "OpenVPN could not connect"
                                },
                            ),
                        )
                    } else {
                        update(
                            TunnelStatus(
                                restartState(),
                                endpoint = status.endpoint,
                            ),
                        )
                    }
                }
            }
            "CONNECTING", "RESOLVE", "WAIT", "WAIT_PROXY", "AUTH", "AUTH_PENDING", "GET_CONFIG",
            "ASSIGN_IP", "ADD_ROUTES", "RESUME", "RELAY",
            -> if (!terminal && status.state != TunnelState.UP) {
                val next =
                    if (restarting || status.state == TunnelState.RECONNECTING) {
                        restartState()
                    } else {
                        TunnelState.CONNECTING
                    }
                update(TunnelStatus(next, endpoint = status.endpoint))
            }
            else -> if (fatal) {
                restarting = false
                update(
                    TunnelStatus(
                        TunnelState.ERROR,
                        endpoint = status.endpoint,
                        error = if (info.isNotBlank()) info else name,
                    ),
                )
            }
        }
    }

    @Keep
    fun onLog(line: String) {
        Log.d(TAG, line)
        MainActivity.nativeLog("BamdadOpenVpn: $line")
    }

    override fun onRevoke() {
        Log.i(TAG, "VPN revoked by the system")
        runCatching { OpenVpnNative.nativeStop() }
        runCatching { OpenVpnNative.nativeShutdown() }
        releaseTun()
        update(TunnelStatus(TunnelState.DOWN, endpoint = status.endpoint))
        if (!stopping) {
            MainActivity.nativeVpnRevoked("openvpn")
        }
        stopSelf()
        super.onRevoke()
    }

    override fun onDestroy() {
        runCatching { OpenVpnNative.nativeStop() }
        // Wait (bounded) for the worker to release the detached TUN fd before
        // the service disappears; otherwise Android can keep a "connected" VPN
        // with no notification/service.
        runCatching { OpenVpnNative.nativeShutdown() }
        runCatching { OpenVpnNative.nativeDetach() }
        starting = false
        appTrafficCaptured = false
        releaseTun()
        updateUnlessFailed(TunnelStatus(TunnelState.DOWN, endpoint = status.endpoint))
        if (instance === this) {
            instance = null
        }
        super.onDestroy()
    }
}
