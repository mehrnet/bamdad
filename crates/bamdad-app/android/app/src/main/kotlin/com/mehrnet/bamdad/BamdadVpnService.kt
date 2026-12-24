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
 * local SOCKS listener with the bundled tun2socks process.
 */
class BamdadVpnService : VpnService() {
    private var tunFd: ParcelFileDescriptor? = null
    private var socksPort: Int = 10808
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
            startRequested = false
            Log.i(TAG, "stop action received")
            stopTunnel()
            stopSelf()
            return START_NOT_STICKY
        }

        stopping = false
        val requestedPort = intent?.getIntExtra(EXTRA_SOCKS_PORT, 0) ?: 0
        val fromApp = startRequested && requestedPort > 0
        startRequested = false
        if (!fromApp && !running) {
            // Android's Always-on VPN can start this service with no profile.
            // There is no core to forward to yet, so do not establish an
            // empty blackhole tun that looks connected. The sinkhole service
            // is the correct always-on owner.
            Log.w(TAG, "ignored a start without an app request")
            stopSelf()
            return START_NOT_STICKY
        }
        socksPort = if (requestedPort > 0) requestedPort else socksPort
        startForegroundNotification()
        if (!running) {
            startTunnel()
        }
        // Do not resurrect a VPN after the user explicitly disconnects.
        return START_NOT_STICKY
    }

    private fun startTunnel() {
        if (tunFd != null) return

        // IPv4-only by default: many mobile networks advertise IPv6 but the
        // proxy egress cannot reach it, which makes apps hang on AAAA records.
        val builder = Builder()
            .setSession("Bamdad")
            .setMtu(MTU)
            .setBlocking(false)
            .addAddress("172.19.0.1", 30)
            // Capture IPv6 as well. Even if the proxy has no IPv6 egress,
            // capturing it prevents apps from leaking over the physical link.
            .addAddress("fdfe:dcba:9876::1", 126)
        // API 33 can subtract the bypass set directly. Older releases have no
        // excludeRoute, so the complement prefixes are added instead. A country
        // list has thousands of entries; the exclude path keeps the route table
        // small there.
        val bypass = TunnelOptions.bypass
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU && bypass.isNotEmpty()) {
            builder.addRoute(InetAddress.getByName("0.0.0.0"), 0)
            builder.addRoute(InetAddress.getByName("::"), 0)
            for (cidr in bypass) {
                try {
                    builder.excludeRoute(IpPrefix(InetAddress.getByName(cidr.address), cidr.prefix))
                } catch (error: Throwable) {
                    Log.w(TAG, "excludeRoute $cidr failed: ${error.message}")
                }
            }
        } else {
            for (route in TunnelOptions.bypassRoutes("0.0.0.0/0")) {
                builder.addRoute(InetAddress.getByName(route.address), route.prefix)
            }
            for (route in TunnelOptions.bypassRoutes("::/0")) {
                builder.addRoute(InetAddress.getByName(route.address), route.prefix)
            }
        }
        if (TunnelOptions.dns.isEmpty()) {
            builder.addDnsServer("1.1.1.1")
            builder.addDnsServer("8.8.8.8")
            builder.addDnsServer("2606:4700:4700::1111")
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
            try {
                builder.addDisallowedApplication(packageName)
            } catch (error: Exception) {
                Log.w(TAG, "could not exclude $packageName: ${error.message}")
            }
        }
        TunnelOptions.apply(builder, packageName)

        val fd = try {
            builder.establish()
        } catch (error: Exception) {
            Log.e(TAG, "establish failed", error)
            null
        }
        if (fd == null) {
            Log.e(TAG, "VpnService.Builder.establish() returned null")
            MainActivity.nativeProxyError("Android rejected the VPN interface")
            stopTunnel()
            stopSelf()
            return
        }

        if (!MainActivity.startTunnel(fd.fd, socksPort)) {
            Log.e(TAG, "tun2socks failed to start")
            fd.close()
            stopTunnel()
            stopSelf()
            MainActivity.nativeProxyError("Could not start the traffic forwarder")
            return
        }

        tunFd = fd
        running = true
        Log.i(TAG, "VPN tunnel started (socks 127.0.0.1:$socksPort)")
    }

    @Synchronized
    private fun stopTunnel() {
        Log.i(TAG, "stopping tunnel")
        if (running) {
            try {
                MainActivity.stopTunnel()
            } catch (error: Throwable) {
                Log.e(TAG, "tun2socks stop failed: ${error.message}")
            }
            running = false
        }
        try {
            tunFd?.close()
        } catch (error: Throwable) {
            Log.w(TAG, "tun fd close failed: ${error.message}")
        }
        tunFd = null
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
        instance = null
        stopTunnel()
        if (unexpected) {
            // The system tore down the forwarding service without a user
            // stop or an onRevoke callback. Hand the slot state to Rust so the
            // connection machine can report/recover instead of showing stale
            // "connected" state.
            MainActivity.nativeVpnRevoked("proxy-service-destroyed")
        }
        super.onDestroy()
    }

    private fun notificationText(): String = "↓ $downText   ↑ $upText"

    private fun startForegroundNotification() {
        BamdadNotification.startForeground(
            this,
            BamdadNotification.TUNNEL_ID,
            activeProfile,
            notificationText(),
            NativeLocale.string(this, R.string.transport_proxy),
            activeAccent,
        )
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

        @Volatile
        private var instance: BamdadVpnService? = null
        /** A foreground start was requested by the app (not by Always-on VPN). */
        @Volatile
        private var startRequested = false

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

        /** Exclude a probe socket from this live VPN when it owns the slot. */
        fun protectSocket(fd: Int): Boolean = instance?.protect(fd) == true

        fun start(context: Context, socksPort: Int) {
            startRequested = true
            Log.i(TAG, "start requested (socks $socksPort)")
            val intent = Intent(context, BamdadVpnService::class.java)
                .putExtra(EXTRA_SOCKS_PORT, socksPort)
            try {
                context.startForegroundService(intent)
            } catch (error: Throwable) {
                // Android 12+ rejects a foreground service started from the
                // background; without this the process simply crashed.
                Log.e(TAG, "could not start the VPN service", error)
                MainActivity.nativeProxyError(
                    "Could not start the VPN service: ${error.message}",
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
