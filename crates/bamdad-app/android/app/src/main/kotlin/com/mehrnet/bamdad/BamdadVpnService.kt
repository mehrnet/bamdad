package com.mehrnet.bamdad

import android.app.Service
import android.content.Context
import android.content.Intent
import android.net.IpPrefix
import android.net.VpnService
import android.os.Build
import android.os.ParcelFileDescriptor
import android.util.Log
import java.net.InetAddress

/**
 * Android has no general app-level proxy API. To route other apps through the
 * selected core we establish a VpnService TUN and forward it to the core's
 * local SOCKS listener with the in-process hev-socks5-tunnel forwarder.
 */
class BamdadVpnService : VpnService() {
    private var tunFd: ParcelFileDescriptor? = null
    private var socksPort: Int = 10808
    private var socksGeneration: Long = 0L
    private var runningSocksPort: Int = 0
    private var runningGeneration: Long = 0L
    private var runningOptionsRevision: Long = -1L
    private var running = false
    /** This instance is being deliberately stopped/replaced by Bamdad. */
    private var stopping = false

    override fun onCreate() {
        super.onCreate()
        stopping = false
        instance = this
        BamdadNotification.ensureChannel(this)
        Log.i(TAG, "service created")
    }

    override fun onStartCommand(intent: Intent?, flags: Int, startId: Int): Int {
        if (intent?.action == ACTION_STOP) {
            stopping = true
            Log.i(TAG, "stop action received")
            stopTunnel()
            stopSelf()
            return START_NOT_STICKY
        }

        stopping = false
        val requestedPort = intent?.getIntExtra(EXTRA_SOCKS_PORT, 0) ?: 0
        val requestedGeneration = intent?.getLongExtra(EXTRA_GENERATION, 0L) ?: 0L
        // Per-intent extras identify an app-authorized start; a shared boolean
        // could be consumed by an older queued intent and drop the current one.
        val fromApp = requestedPort > 0 && requestedGeneration > 0
        if (!fromApp && !running) {
            // Android's Always-on VPN can start this service with no profile.
            // There is no core to forward to yet, so do not establish an
            // empty blackhole tun that looks connected. The sinkhole service
            // is the correct always-on owner.
            Log.w(TAG, "ignored a start without an app request")
            stopSelf()
            return START_NOT_STICKY
        }
        if (fromApp && !MainActivity.nativeIsCurrentProxyGeneration(requestedGeneration)) {
            Log.i(TAG, "ignoring stale VpnService start generation=$requestedGeneration")
            if (!running) stopSelf()
            return START_NOT_STICKY
        }
        socksPort = if (requestedPort > 0) requestedPort else socksPort
        if (requestedGeneration > 0) socksGeneration = requestedGeneration
        val staleConfig = TunnelOptions.revision != runningOptionsRevision
        if (fromApp && running &&
            (socksPort != runningSocksPort || staleConfig)
        ) {
            stopTunnel()
        }
        if (!startForegroundNotification()) {
            MainActivity.nativeProxyError(
                "Could not start the VPN notification",
                socksGeneration,
            )
            stopTunnel()
            stopSelf()
            return START_NOT_STICKY
        }
        if (!running) {
            startTunnel()
        } else if (fromApp) {
            // A reconnect can reuse the live VpnService/TUN, but the Rust
            // forwarder monitor must be retargeted to this session token. If
            // The forwarder already died; rebuild the TUN instead of reporting
            // a dead forwarder as ready.
            if (HevForwarder.updateGeneration(socksGeneration)) {
                runningGeneration = socksGeneration
                MainActivity.nativeProxyReady(socksPort, socksGeneration)
            } else {
                Log.w(TAG, "traffic forwarder was gone on reuse; rebuilding TUN")
                stopTunnel()
                if (!startForegroundNotification()) {
                    MainActivity.nativeProxyError(
                        "Could not start the VPN notification",
                        socksGeneration,
                    )
                    stopSelf()
                    return START_NOT_STICKY
                }
                startTunnel()
            }
        }
        // Do not resurrect a VPN after the user explicitly disconnects.
        return START_NOT_STICKY
    }

    private fun startTunnel() {
        if (tunFd != null) return

        fun failSetup(message: String) {
            Log.e(TAG, message)
            MainActivity.nativeProxyError(message, socksGeneration)
            stopTunnel()
            stopSelf()
        }

        // IPv4-only by default: many mobile networks advertise IPv6 but the
        // proxy egress cannot reach it, which makes apps hang on AAAA records.
        val builder = Builder()
        try {
            builder
                .setSession("Bamdad")
                .setMtu(MTU)
                .setBlocking(false)
                .addAddress("172.19.0.1", 30)
                // Capture IPv6 as well. Even if the proxy has no IPv6 egress,
                // capturing it prevents apps from leaking over the physical link.
                .addAddress("fdfe:dcba:9876::1", 126)
        } catch (error: Throwable) {
            failSetup("Android VPN setup failed: ${error.message}")
            return
        }
        var setupError: String? = null
        fun track(label: String, action: () -> Unit) {
            try {
                action()
            } catch (error: Throwable) {
                Log.w(TAG, "$label failed: ${error.message}")
                if (setupError == null) setupError = "$label: ${error.message ?: error.javaClass.simpleName}"
            }
        }
        // API 33 can subtract the bypass set directly. Older releases have no
        // excludeRoute, so the complement prefixes are added instead. A country
        // list has thousands of entries; the exclude path keeps the route table
        // small there.
        val bypass = TunnelOptions.bypass
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU && bypass.isNotEmpty()) {
            track("route IPv4") { builder.addRoute(InetAddress.getByName("0.0.0.0"), 0) }
            track("route IPv6") { builder.addRoute(InetAddress.getByName("::"), 0) }
            for (cidr in bypass) {
                track("excludeRoute $cidr") {
                    builder.excludeRoute(IpPrefix(InetAddress.getByName(cidr.address), cidr.prefix))
                }
            }
        } else {
            for (route in TunnelOptions.bypassRoutes("0.0.0.0/0")) {
                track("route ${route.address}/${route.prefix}") {
                    builder.addRoute(InetAddress.getByName(route.address), route.prefix)
                }
            }
            for (route in TunnelOptions.bypassRoutes("::/0")) {
                track("route ${route.address}/${route.prefix}") {
                    builder.addRoute(InetAddress.getByName(route.address), route.prefix)
                }
            }
        }
        if (TunnelOptions.dns.isEmpty()) {
            track("DNS 1.1.1.1") { builder.addDnsServer("1.1.1.1") }
            track("DNS 8.8.8.8") { builder.addDnsServer("8.8.8.8") }
            track("DNS 2606:4700:4700::1111") { builder.addDnsServer("2606:4700:4700::1111") }
        }

        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q) {
            builder.setMetered(false)
        }
        // The core runs under the same UID and must use the physical network,
        // not loop back into the tunnel. In "only these apps" mode the builder
        // cannot mix allowed and disallowed applications - and it does not
        // need to: Bamdad is simply not on the allow list, so it stays
        // outside. Calling addDisallowedApplication first made every
        // addAllowedApplication throw and silently disabled split tunneling.
        val allowOnly = TunnelOptions.splitMode == "allow" &&
            TunnelOptions.splitAppsFor(packageName).isNotEmpty()
        if (!allowOnly) {
            track("exclude Bamdad package") { builder.addDisallowedApplication(packageName) }
        }
        TunnelOptions.apply(builder, packageName)?.let { setupError = setupError ?: it }
        if (setupError != null) {
            failSetup("Android VPN setup failed: $setupError")
            return
        }

        val fd = try {
            builder.establish()
        } catch (error: Exception) {
            Log.e(TAG, "establish failed", error)
            null
        }
        if (fd == null) {
            Log.e(TAG, "VpnService.Builder.establish() returned null")
            failSetup("Android rejected the VPN interface")
            return
        }

        if (!HevForwarder.start(applicationContext, fd.fd, socksPort, socksGeneration)) {
            Log.e(TAG, "tunnel forwarder failed to start")
            fd.close()
            failSetup("Could not start the traffic forwarder")
            return
        }

        tunFd = fd
        running = true
        runningSocksPort = socksPort
        runningGeneration = socksGeneration
        runningOptionsRevision = TunnelOptions.revision
        Log.i(TAG, "VPN tunnel started (socks 127.0.0.1:$socksPort)")
        MainActivity.nativeProxyReady(socksPort, socksGeneration)
    }

    @Synchronized
    private fun stopTunnel() {
        Log.i(TAG, "stopping tunnel")
        if (running) {
            try {
                HevForwarder.stop()
            } catch (error: Throwable) {
                Log.e(TAG, "tunnel forwarder stop failed: ${error.message}")
            }
            running = false
        }
        try {
            tunFd?.close()
        } catch (error: Throwable) {
            Log.w(TAG, "tun fd close failed: ${error.message}")
        }
        tunFd = null
        runningSocksPort = 0
        runningGeneration = 0L
        runningOptionsRevision = -1L
        try {
            stopForeground(STOP_FOREGROUND_REMOVE)
        } catch (error: Throwable) {
            Log.w(TAG, "stopForeground failed: ${error.message}")
        }
        Log.i(TAG, "VPN tunnel stopped")
    }

    override fun onRevoke() {
        Log.i(TAG, "VPN revoked by system (stopping=$stopping)")
        val external = !stopping
        stopping = true
        stopTunnel()
        if (external) {
            MainActivity.nativeVpnRevoked("proxy")
        }
        stopSelf()
        super.onRevoke()
    }

    override fun onDestroy() {
        Log.i(TAG, "service destroyed")
        val unexpected = running && !stopping
        val generation = if (runningGeneration > 0L) runningGeneration else socksGeneration
        if (instance === this) {
            instance = null
        }
        stopTunnel()
        if (unexpected) {
            // The system tore down the forwarding service without a user
            // stop or an onRevoke callback. Report it as an internal proxy
            // failure so Rust reconnects / arms the kill switch instead of
            // treating another VPN as the owner and stopping the sinkhole.
            MainActivity.nativeProxyError(
                "Android VPN service stopped unexpectedly",
                generation,
            )
        }
        super.onDestroy()
    }

    private fun notificationText(): String = "↓ $downText   ↑ $upText"

    private fun startForegroundNotification(): Boolean =
        try {
            BamdadNotification.startForeground(
                this,
                BamdadNotification.TUNNEL_ID,
                activeProfile,
                notificationText(),
                NativeLocale.string(this, R.string.transport_proxy),
                activeAccent,
            )
            true
        } catch (error: Throwable) {
            Log.e(TAG, "could not start the VPN foreground notification", error)
            false
        }

    private fun refreshNotification() {
        BamdadNotification.update(
            this,
            BamdadNotification.TUNNEL_ID,
            activeProfile,
            notificationText(),
            NativeLocale.string(this, R.string.transport_proxy),
            activeAccent,
        )
    }

    companion object {
        private const val TAG = "BamdadVpn"
        private const val MTU = 1400

        const val ACTION_STOP = "com.mehrnet.bamdad.VPN_STOP"
        const val EXTRA_SOCKS_PORT = "socks_port"
        const val EXTRA_GENERATION = "generation"

        @Volatile
        private var instance: BamdadVpnService? = null

        @Volatile
        private var activeProfile: String = ""
        @Volatile
        private var downText: String = "0 B"
        @Volatile
        private var upText: String = "0 B"
        @Volatile
        private var activeAccent: String = "cyan"

        /** Called from Rust with the selected profile and live traffic totals. */
        fun updateStats(profile: String, down: String, up: String, accent: String) {
            if (profile.isNotBlank()) {
                activeProfile = profile
            }
            downText = down
            upText = up
            activeAccent = accent
            instance?.refreshNotification()
        }

        /** True once the service is gone and the VPN slot is free. */
        fun released(): Boolean = instance == null

        /** True while this service owns a live TUN and userspace forwarder. */
        fun isRunning(): Boolean = instance?.running == true

        /** Exclude a probe socket from this live VPN when it owns the slot. */
        fun protectSocket(fd: Int): Boolean = instance?.protect(fd) == true

        fun start(context: Context, socksPort: Int, generation: Long) {
            Log.i(TAG, "start requested (socks $socksPort generation $generation)")
            val intent = Intent(context, BamdadVpnService::class.java)
                .putExtra(EXTRA_SOCKS_PORT, socksPort)
                .putExtra(EXTRA_GENERATION, generation)
            try {
                context.startForegroundService(intent)
            } catch (error: Throwable) {
                // Android 12+ rejects a foreground service started from the
                // background; without this the process simply crashed.
                Log.e(TAG, "could not start the VPN service", error)
                MainActivity.nativeProxyError(
                    "Could not start the VPN service: ${error.message}",
                    generation,
                )
            }
        }

        fun stop(context: Context) {
            Log.i(TAG, "stop requested")
            instance?.let { service ->
                service.stopping = true
                service.stopTunnel()
                service.stopSelf()
            }
            context.stopService(Intent(context, BamdadVpnService::class.java))
        }
    }
}
