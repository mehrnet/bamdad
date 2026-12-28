package com.mehrnet.bamdad

import android.content.Context
import android.os.Build
import android.util.Log
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.withContext
import org.amnezia.awg.backend.GoBackend
import org.amnezia.awg.backend.Tunnel
import org.amnezia.awg.config.Config
import java.io.BufferedReader
import java.io.StringReader
import java.net.DatagramPacket
import java.net.DatagramSocket
import java.net.Inet4Address
import java.net.InetAddress

/**
 * WireGuard and AmneziaWG through the userspace Go backend. The backend owns
 * its own Android VpnService; no SOCKS or tun2socks is involved.
 */
class AmneziaWgBackend(private val context: Context) : TunnelBackend {
    companion object {
        private const val TAG = "BamdadAmnezia"
        private const val TUNNEL_NAME = "bamdad0"

        @Volatile
        private var activePeerIdentity: String? = null

        private fun peerIdentity(config: Config): String? {
            // Public key, not private key material: the server maps peers by
            // public key, so this is sufficient to detect a conflicting probe.
            val key = runCatching {
                config.`interface`.keyPair.publicKey.toHex()
            }.getOrNull() ?: return null
            val endpoints = config.peers.mapNotNull { peer ->
                peer.endpoint.orElse(null)?.resolved?.orElse(null)?.toString()
            }.sorted().joinToString(",")
            return if (endpoints.isEmpty()) null else "$key@$endpoints"
        }

        /**
         * True when a userspace probe uses the same private key and server
         * endpoint as the live tunnel. Two WireGuard peers sharing that
         * identity would fight over the server's endpoint mapping.
         */
        fun probeConflictsWithActive(candidate: Config): Boolean {
            val active = activePeerIdentity ?: return false
            return active == peerIdentity(candidate)
        }

        /**
         * GoBackend keeps its VpnService instance in a static future and
         * resets it in `VpnService.onDestroy`, so observing `isDone()` gives
         * the real slot-release signal instead of the fixed 800 ms fallback.
         * Release builds do not minify, so the field name is stable.
         */
        private val vpnServiceField: java.lang.reflect.Field? by lazy {
            runCatching {
                GoBackend::class.java.getDeclaredField("vpnService").apply {
                    isAccessible = true
                }
            }.getOrNull()
        }
    }

    override val transport: TunnelTransport = TunnelTransport.AMNEZIAWG
    override var onStatus: ((TunnelStatus) -> Unit)? = null

    private val backend = GoBackend(context)
    @Volatile
    private var config: Config? = null
    @Volatile
    private var state: Tunnel.State = Tunnel.State.DOWN
    @Volatile
    private var connectedSince: Long = 0L
    @Volatile
    private var lastHandshake: Long = 0L
    @Volatile
    private var connecting = false
    @Volatile
    private var appTrafficCaptured = false

    private val tunnel = object : Tunnel {
        override fun getName(): String = TUNNEL_NAME

        override fun onStateChange(newState: Tunnel.State) {
            Log.i(TAG, "tunnel state: ${state} -> ${newState}")
            state = newState
            connectedSince = if (newState == Tunnel.State.UP) {
                System.currentTimeMillis()
            } else {
                0L
            }
            if (newState != Tunnel.State.UP) {
                lastHandshake = 0L
                activePeerIdentity = null
            }
            publish()
        }
    }

    override suspend fun connect(profile: TunnelProfile) {
        withContext(Dispatchers.IO) {
            connecting = true
            state = Tunnel.State.DOWN
            publish()
            val clean = profile.config.trimStart { it.isWhitespace() || it == '\uFEFF' || it == '\u200B' }
            val capturesDefaultRoute = WireGuardConfig.coversDefaultIpv4(clean)
            val capturesDefaultIpv6 = WireGuardConfig.coversDefaultIpv6(clean)
            val profileHasIpv6Route = WireGuardConfig.hasIpv6AllowedIps(clean)
            val profileHasIpv6Address = WireGuardConfig.hasIpv6Address(clean)
            val options = WireGuardConfig.applyTunnelOptions(clean, context.packageName)
            val resolved = WireGuardConfig.prepare(options)
            val parsed = Config.parse(BufferedReader(StringReader(resolved)))
            config = parsed
            backend.setFullTunnelSinglePeer(
                (capturesDefaultRoute || capturesDefaultIpv6) && parsed.peers.size == 1,
            )
            val effectiveDns = parsed.`interface`.dnsServers
                .mapNotNull { it.hostAddress }
                .filter { it.isNotEmpty() }
            val routeExcludes = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU) {
                TunnelOptions.bypassKeepingDns(TunnelOptions.bypass, effectiveDns)
                    .map { it.toString() }
            } else {
                emptyList()
            }
            backend.setRouteEmulation(capturesDefaultRoute, routeExcludes)
            appTrafficCaptured = capturesProfileApp(
                parsed,
                context.packageName,
                capturesDefaultRoute,
            )
            val endpoint = parsed.peers.firstOrNull()?.endpoint?.orElse(null)
            val address = parsed.`interface`.addresses.joinToString(", ")
            val routeCount = parsed.peers.sumOf { it.allowedIps.size }
            val dns = parsed.`interface`.dnsServers.joinToString(",") { it.hostAddress.orEmpty() }
            MainActivity.nativeLog(
                "BamdadAmnezia: parsed ${profile.name} endpoint=$endpoint address=${address.ifEmpty { "-" }}" +
                    " routes=$routeCount dns=${dns.ifEmpty { "-" }}" +
                    " bypass=${TunnelOptions.bypass.size} split=${TunnelOptions.splitMode}/" +
                    TunnelOptions.splitAppsFor(context.packageName).size +
                    " ipv6Address=$profileHasIpv6Address ipv6Route=$profileHasIpv6Route" +
                    " selfCaptured=$appTrafficCaptured",
            )
            try {
                backend.setState(tunnel, Tunnel.State.UP, parsed)
                if (state == Tunnel.State.UP) {
                    activePeerIdentity = peerIdentity(parsed)
                }
            } finally {
                connecting = false
            }
            publish()
        }
    }

    override suspend fun disconnect() {
        withContext(Dispatchers.IO) {
            try {
                backend.setState(tunnel, Tunnel.State.DOWN, null)
            } catch (error: Throwable) {
                Log.w(TAG, "disconnect failed: ${error.message}")
            }
            config = null
            connecting = false
            state = Tunnel.State.DOWN
            connectedSince = 0L
            lastHandshake = 0L
            appTrafficCaptured = false
            activePeerIdentity = null
            // No status event: Rust owns the bar during a stop/switch, and a
            // late DOWN would close the next attempt's event gate.
        }
    }

    override fun capturesAppTraffic(): Boolean? = appTrafficCaptured

    /**
     * GoBackend reports Tunnel.State.UP before any peer handshake. WireGuard
     * initiates a handshake only when a packet enters the TUN, so an idle
     * tunnel could sit in CONNECTING until the user happened to open an app.
     * Send a tiny UDP datagram to a destination covered by AllowedIPs; when
     * Android captures Bamdad's own traffic that packet enters the TUN and
     * drives the real protocol handshake we gate Connected on. When the
     * profile excludes Bamdad the packet simply leaves physically and the
     * watchdog keeps waiting for selected-app traffic.
     */
    override fun kickHandshake() {
        val active = config ?: return
        if (state != Tunnel.State.UP) return
        val targets = LinkedHashSet<InetAddress>()
        for (peer in active.peers) {
            for (network in peer.allowedIps) {
                val address = network.address
                if (network.mask == 0 || address.isAnyLocalAddress()) {
                    if (address is Inet4Address) {
                        runCatching { InetAddress.getByName("1.1.1.1") }
                            .getOrNull()?.let(targets::add)
                    } else {
                        runCatching { InetAddress.getByName("2606:4700:4700::1111") }
                            .getOrNull()?.let(targets::add)
                    }
                } else if (!address.isLoopbackAddress() && !address.isMulticastAddress()) {
                    targets.add(address)
                }
                if (targets.size >= 3) break
            }
            if (targets.size >= 3) break
        }
        if (targets.isEmpty()) return
        for (address in targets.take(3)) {
            runCatching {
                DatagramSocket().use { socket ->
                    socket.send(DatagramPacket(ByteArray(1), 0, 1, address, 53))
                }
            }.onFailure { Log.d(TAG, "handshake kick failed: ${it.message}") }
        }
    }

    /**
     * A profile can exclude Bamdad itself or route only selected AllowedIPs.
     * A probe from this UID then leaves physically and must not be treated as
     * tunnel health. Only a default route plus app inclusion is captured.
     */
    private fun capturesProfileApp(
        parsed: Config,
        packageName: String,
        capturesDefaultRoute: Boolean,
    ): Boolean {
        val included = parsed.`interface`.includedApplications
        val excluded = parsed.`interface`.excludedApplications
        if (included.isNotEmpty() && packageName !in included) return false
        if (packageName in excluded) return false
        if (!TunnelOptions.appIsCaptured(packageName)) return false
        return capturesDefaultRoute
    }

    override fun released(): Boolean? {
        val field = vpnServiceField ?: return null
        return runCatching {
            val future = field.get(null) ?: return@runCatching null
            val method = future.javaClass
                .getDeclaredMethod("isDone")
                .apply { isAccessible = true }
            !(method.invoke(future) as Boolean)
        }.getOrNull()
    }

    override fun status(): TunnelStatus {
        val active = config
        val stats = if (state == Tunnel.State.UP && active != null) {
            runCatching { backend.getStatistics(tunnel) }.getOrNull()
        } else {
            null
        }
        var rx = 0L
        var tx = 0L
        var handshake = 0L
        if (stats != null && active != null) {
            for (peer in active.peers) {
                val peerStats = stats.peer(peer.publicKey)
                if (peerStats != null) {
                    rx += peerStats.rxBytes
                    tx += peerStats.txBytes
                    handshake = maxOf(handshake, peerStats.latestHandshakeEpochMillis)
                }
            }
        }
        val endpoint = active?.peers?.firstOrNull()?.endpoint?.orElse(null)?.toString().orEmpty()
        val address = active?.`interface`?.addresses?.joinToString(", ") { it.toString() }.orEmpty()
        if (state == Tunnel.State.UP && handshake > 0) {
            lastHandshake = handshake
        }
        val observedHandshake =
            if (state == Tunnel.State.UP) maxOf(handshake, lastHandshake) else handshake
        // GoBackend reports Tunnel.State.UP as soon as the local interface is
        // configured, before any peer handshake has succeeded. Keep reporting
        // CONNECTING until traffic has actually traversed the tunnel; the
        // service's 30 s watchdog owns the no-handshake timeout. Keep the last
        // observed handshake while the interface remains UP so a transient
        // statistics failure cannot flap an established tunnel back to yellow.
        val wireState = when {
            state == Tunnel.State.UP && observedHandshake > 0 -> TunnelState.UP
            state == Tunnel.State.UP || connecting -> TunnelState.CONNECTING
            else -> TunnelState.DOWN
        }
        return TunnelStatus(
            state = wireState,
            rxBytes = rx,
            txBytes = tx,
            endpoint = endpoint,
            localAddress = address,
            lastHandshake = observedHandshake,
        )
    }

    private fun publish() {
        onStatus?.invoke(status())
    }
}
