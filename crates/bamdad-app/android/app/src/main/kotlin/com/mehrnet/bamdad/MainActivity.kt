package com.mehrnet.bamdad

import android.Manifest
import android.app.Activity
import android.app.AlertDialog
import android.app.NativeActivity
import android.content.BroadcastReceiver
import android.content.ClipData
import android.content.ClipboardManager
import android.content.Context
import android.content.IntentFilter
import android.content.Intent
import android.content.pm.ApplicationInfo
import android.content.pm.PackageManager
import android.content.res.Configuration
import android.net.ConnectivityManager
import android.net.Network
import android.net.NetworkCapabilities
import android.net.Uri
import android.net.VpnService
import android.os.Build
import android.os.Bundle
import android.os.Handler
import android.os.Looper
import android.os.LocaleList
import android.os.ParcelFileDescriptor
import android.util.Log
import android.widget.Toast
import androidx.core.content.FileProvider
import com.google.zxing.integration.android.IntentIntegrator
import org.amnezia.awg.config.Config
import org.json.JSONObject
import org.strongswan.android.logic.CharonVpnService
import java.io.BufferedReader
import java.io.ByteArrayOutputStream
import java.io.File
import java.io.IOException
import java.io.StringReader
import java.text.SimpleDateFormat
import java.util.Date
import java.util.Locale

class MainActivity : NativeActivity() {
    private var e2eReceiver: BroadcastReceiver? = null
    private var networkCallback: ConnectivityManager.NetworkCallback? = null
    @Volatile
    private var lastNetworkOnline: Boolean? = null

    override fun onCreate(savedInstanceState: Bundle?) {
        instance = this
        appContext = applicationContext
        CrashLog.install(this)
        Log.i(TAG, "onCreate")
        super.onCreate(savedInstanceState)
        // geoip/geosite can be tens of megabytes on first launch. Copying
        // them before super.onCreate blocked the Android main thread long
        // enough to look like an ANR. The debug APK can request a simulated
        // slow copy so CI proves the UI stays responsive.
        val slowGeo = (applicationInfo.flags and ApplicationInfo.FLAG_DEBUGGABLE) != 0 &&
            intent?.getBooleanExtra("bamdad_slow_geo", false) == true
        Thread({
            ensureGeoAssets(slowGeo)
        }, "bamdad-geo-assets").apply { isDaemon = true }.start()
        startNetworkMonitor()
        if ((applicationInfo.flags and ApplicationInfo.FLAG_DEBUGGABLE) != 0) {
            val receiver = object : BroadcastReceiver() {
                override fun onReceive(context: Context?, intent: Intent?) {
                    if (intent?.getStringExtra("action") == "disconnect") {
                        nativeE2EDisconnect()
                    } else {
                        intent?.getStringExtra("id")?.let { nativeE2EConnect(it) }
                    }
                }
            }
            val filter = IntentFilter("com.mehrnet.bamdad.E2E_CONNECT")
            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU) {
                registerReceiver(receiver, filter, Context.RECEIVER_EXPORTED)
            } else {
                registerReceiver(receiver, filter)
            }
            e2eReceiver = receiver
        }
    }

    override fun onConfigurationChanged(newConfig: Configuration) {
        super.onConfigurationChanged(newConfig)
        runCatching { nativeLocaleChanged() }
    }

    override fun onResume() {
        super.onResume()
        // Android pauses/parks the native activity while the user is away.
        // A tunnel or proxy handoff that finished in the background may have
        // posted its UI event while the Slint event loop was paused, leaving
        // the repainted window on Connecting. Force a fresh backend status and
        // reconcile the UI from the shared session snapshot on every resume.
        runCatching { nativeUiResumed() }
        runCatching { TunnelService.republishCurrent() }
    }

    override fun onDestroy() {
        stopNetworkMonitor()
        e2eReceiver?.let { runCatching { unregisterReceiver(it) } }
        e2eReceiver = null
        pendingNativeTunnel = null
        pendingNativeSession = 0L
        val killGeneration = pendingKillSwitchGeneration
        pendingKillSwitchGeneration = 0L
        if (killGeneration > 0L) {
            nativeKillSwitchFailed(
                killGeneration,
                "VPN consent dialog was closed before the kill switch could start",
                true,
            )
        }
        if (instance === this) {
            instance = null
        }
        super.onDestroy()
    }

    private fun readBackupText(uri: Uri): String {
        val stream = contentResolver.openInputStream(uri)
            ?: throw IOException("could not open backup file")
        stream.use { input ->
            val output = ByteArrayOutputStream()
            val buffer = ByteArray(64 * 1024)
            var total = 0
            while (true) {
                val read = input.read(buffer)
                if (read < 0) break
                total += read
                if (total > MAX_BACKUP_BYTES) {
                    throw IOException("backup file is larger than 16 MB")
                }
                output.write(buffer, 0, read)
            }
            return output.toByteArray().toString(Charsets.UTF_8)
        }
    }

    private fun startNetworkMonitor() {
        val manager =
            applicationContext.getSystemService(Context.CONNECTIVITY_SERVICE) as ConnectivityManager
        val callback = object : ConnectivityManager.NetworkCallback() {
            private fun changed() {
                notifyNetworkState()
            }

            override fun onAvailable(network: Network) = changed()
            override fun onLost(network: Network) = changed()
            override fun onCapabilitiesChanged(network: Network, caps: NetworkCapabilities) = changed()
        }
        runCatching {
            manager.registerDefaultNetworkCallback(callback)
            networkCallback = callback
        }.onFailure {
            Log.w(TAG, "network monitor failed: ${it.message}")
        }
    }

    private fun stopNetworkMonitor() {
        val callback = networkCallback ?: return
        networkCallback = null
        runCatching {
            val manager =
                applicationContext.getSystemService(Context.CONNECTIVITY_SERVICE) as ConnectivityManager
            manager.unregisterNetworkCallback(callback)
        }
    }

    private fun notifyNetworkState() {
        val online = networkAvailable()
        if (lastNetworkOnline == online) return
        lastNetworkOnline = online
        runCatching { nativeNetworkChanged(online) }
    }

    /** Xray reads geodata from <data>/assets. The APK ships the files under
     * assets/geo; copy them once so custom routing rules using geosite/geoip
     * and ext: geoip files can load. */
    private fun ensureGeoAssets(slow: Boolean = false) {
        try {
            if (slow) {
                Log.w(TAG, "simulating a slow geo asset copy")
                runCatching { Thread.sleep(20_000) }
            }
            val target = File(filesDir, "assets")
            target.mkdirs()
            var copied = 0
            for (name in GEO_FILES) {
                val out = File(target, name)
                if (out.isFile && out.length() > 0) continue
                assets.open("geo/$name").use { input ->
                    val temp = File(target, "$name.tmp")
                    temp.outputStream().use { output -> input.copyTo(output) }
                    if (!temp.renameTo(out)) {
                        temp.copyTo(out, overwrite = true)
                        temp.delete()
                    }
                }
                copied++
            }
            Log.i(TAG, "geo assets ready ($copied copied, ${GEO_FILES.size} total)")
        } catch (error: Throwable) {
            Log.e(TAG, "could not install geo assets", error)
        }
    }

    override fun onActivityResult(requestCode: Int, resultCode: Int, data: Intent?) {
        if (requestCode == BACKUP_CREATE_REQUEST) {
            val json = pendingBackup
            pendingBackup = null
            if (resultCode == RESULT_OK && json != null) {
                data?.data?.let { uri ->
                    runCatching {
                        contentResolver.openOutputStream(uri)?.bufferedWriter()?.use { it.write(json) }
                    }.onSuccess {
                        Toast.makeText(this, NativeLocale.string(this, R.string.backup_exported), Toast.LENGTH_SHORT).show()
                    }.onFailure { error ->
                        Log.e(TAG, "backup export failed", error)
                        Toast.makeText(this, NativeLocale.string(this, R.string.backup_export_failed), Toast.LENGTH_SHORT).show()
                    }
                }
            }
            return
        }
        if (requestCode == BACKUP_OPEN_REQUEST) {
            Log.i(TAG, "backup import picker result=$resultCode hasData=${data?.data != null}")
            if (resultCode != RESULT_OK) {
                Log.i(TAG, "backup import: picker cancelled")
                return
            }
            val uri = data?.data
            if (uri == null) {
                Log.w(TAG, "backup import: picker returned no URI")
                Toast.makeText(this, NativeLocale.string(this, R.string.backup_import_failed), Toast.LENGTH_SHORT).show()
                return
            }
            // Content providers can block on a cloud download; read off the UI
            // thread and only enter Slint/JNI on the main looper.
            Thread({
                val result = runCatching { readBackupText(uri) }
                Handler(Looper.getMainLooper()).post {
                    result.onSuccess { text ->
                        Log.i(TAG, "backup import: read ${text.length} chars")
                        if (text.isBlank()) {
                            Log.w(TAG, "backup import: selected file is empty")
                            Toast.makeText(
                                this,
                                NativeLocale.string(this, R.string.backup_import_failed),
                                Toast.LENGTH_SHORT,
                            ).show()
                        } else {
                            nativeImportBackup(text)
                        }
                    }.onFailure { error ->
                        Log.e(TAG, "backup import read failed", error)
                        Toast.makeText(
                            this,
                            NativeLocale.string(this, R.string.backup_import_failed),
                            Toast.LENGTH_SHORT,
                        ).show()
                    }
                }
            }, "bamdad-backup-read").start()
            return
        }
        val qr = runCatching { IntentIntegrator.parseActivityResult(requestCode, resultCode, data) }
            .getOrNull()
        if (qr != null) {
            val contents = qr.contents
            if (contents.isNullOrBlank()) {
                Log.w(TAG, "QR scan cancelled")
            } else {
                nativeQrResult(contents)
            }
            return
        }
        if (requestCode == VPN_REQUEST) {
            if (resultCode == RESULT_OK) {
                val generation = pendingVpnGeneration
                if (!nativeIsCurrentProxyGeneration(generation)) {
                    Log.i(TAG, "ignoring stale VPN consent result generation=$generation")
                } else {
                    releaseKillSwitch(this)
                    awaitVpnSlot(includeNative = true, allowProxyReuse = true) {
                        if (nativeIsCurrentProxyGeneration(generation)) {
                            startVpnService(this, pendingVpnPort, generation)
                        }
                    }
                }
            } else {
                Log.w(TAG, "VPN consent denied")
                nativeProxyError("VPN permission denied", pendingVpnGeneration)
            }
        } else if (requestCode == IMPORT_FILE_REQUEST) {
            if (resultCode == RESULT_OK) {
                data?.data?.let { FileImporter.handle(this, it) }
            }
        } else if (requestCode == VPN_REQUEST_KILL) {
            val generation = pendingKillSwitchGeneration
            pendingKillSwitchGeneration = 0L
            if (resultCode == RESULT_OK) {
                if (generation > 0L && nativeIsCurrentKillSwitchGeneration(generation)) {
                    KillSwitchService.start(this, generation)
                } else {
                    Log.i(TAG, "ignoring stale kill-switch VPN consent result generation=$generation")
                }
            } else {
                Log.w(TAG, "kill switch VPN consent denied")
                if (generation > 0L) {
                    nativeKillSwitchFailed(
                        generation,
                        "VPN permission denied for the kill switch",
                        false,
                    )
                }
            }
        } else if (requestCode == VPN_REQUEST_NATIVE) {
            val json = pendingNativeTunnel
            val session = pendingNativeSession
            pendingNativeTunnel = null
            pendingNativeSession = 0L
            if (resultCode == RESULT_OK && json != null && session > 0L) {
                if (!nativeIsCurrentNativeSession(session)) {
                    Log.i(TAG, "ignoring stale native VPN consent result session=$session")
                } else {
                    releaseKillSwitch(this)
                    awaitVpnSlot {
                        if (nativeIsCurrentNativeSession(session)) {
                            startNativeTunnelService(this, json)
                        }
                    }
                }
            } else if (resultCode == RESULT_OK) {
                Log.w(TAG, "native VPN consent missing session/profile")
            } else {
                Log.w(TAG, "native VPN consent denied")
                nativeTunnelEvent(
                    nativeErrorJson("VPN permission denied", session),
                )
            }
        }
        super.onActivityResult(requestCode, resultCode, data)
    }

    companion object {
        private const val TAG = "Bamdad"
        private const val VPN_REQUEST = 1001
        private const val NOTIFICATION_REQUEST = 1002
        private const val VPN_REQUEST_NATIVE = 1003
        private const val VPN_REQUEST_KILL = 1005
        private const val BACKUP_CREATE_REQUEST = 1006
        private const val BACKUP_OPEN_REQUEST = 1007
        private const val MAX_BACKUP_BYTES = 16 * 1024 * 1024
        const val IMPORT_FILE_REQUEST = 1004

        @Volatile
        private var instance: MainActivity? = null

        @Volatile
        private var appContext: Context? = null

        @Volatile
        private var pendingVpnPort: Int = 10808

        @Volatile
        private var pendingVpnGeneration: Long = 0L

        @Volatile
        private var pendingNativeTunnel: String? = null

        @Volatile
        private var pendingNativeSession: Long = 0L

        @Volatile
        private var pendingKillSwitchGeneration: Long = 0L

        @Volatile
        private var pendingBackup: String? = null

        private val GEO_FILES = listOf(
            "geosite.dat",
            "geoip.dat",
            "geoip-only-cn-private.dat",
        )

        private const val SLOT_TIMEOUT_MS = 3_000L
        private const val SLOT_POLL_MS = 50L

        /**
         * Runs [then] once the previous VPN owner has released the single
         * Android slot. Guessing with a fixed delay either failed establish()
         * on a slow teardown or made a quick switch needlessly slow.
         *
         * [includeNative] also waits for the WireGuard/OpenVPN/IPSec backend.
         * A native-to-native switch does not need it: the TunnelService
         * performs that handover itself.
         */
        private fun awaitVpnSlot(
            includeNative: Boolean = false,
            includeKillSwitch: Boolean = true,
            allowProxyReuse: Boolean = false,
            waited: Long = 0,
            then: () -> Unit,
        ) {
            val proxySlotFree = (allowProxyReuse && BamdadVpnService.isRunning()) ||
                BamdadVpnService.released()
            val free = proxySlotFree &&
                OpenVpnService.released() &&
                CharonVpnService.released() &&
                (!includeKillSwitch || !KillSwitchService.isActive()) &&
                (!includeNative || (TunnelController.released() ?: true))
            if (!free && waited < SLOT_TIMEOUT_MS) {
                Handler(Looper.getMainLooper()).postDelayed(
                    {
                        awaitVpnSlot(
                            includeNative,
                            includeKillSwitch,
                            allowProxyReuse,
                            waited + SLOT_POLL_MS,
                            then,
                        )
                    },
                    SLOT_POLL_MS,
                )
                return
            }
            if (!free) {
                Log.w(TAG, "VPN slot still busy after ${waited}ms; starting anyway")
            }
            then()
        }

        /**
         * Releases the no-leak sinkhole only at the final handover point,
         * after VPN consent has been granted (and not while its dialog is
         * still on screen). A Start/Stop pair on the main looper is ordered,
         * and awaitVpnSlot waits for the sinkhole service to actually go away.
         */
        private fun releaseKillSwitch(context: Context) {
            // Stop even a still-starting sinkhole: it must not become active
            // after the real tunnel has claimed the VPN slot.
            KillSwitchService.stop(context)
        }

        /** Registered by Rust; forwards native backend state into the session. */
        @JvmStatic
        external fun nativeTunnelEvent(json: String)

        /** Registered by Rust; receives the split-tunneling app selection. */
        @JvmStatic
        external fun nativeSplitAppsSelected(csv: String, details: String)

        /** Registered by Rust; resyncs the attached UI after Activity resume. */
        @JvmStatic
        external fun nativeUiResumed()

        /** Registered by Rust; true while a kill-switch request is still current. */
        @JvmStatic
        external fun nativeIsCurrentKillSwitchGeneration(generation: Long): Boolean

        /** Registered by Rust; the kill-switch sinkhole established its TUN. */
        @JvmStatic
        external fun nativeKillSwitchStarted(generation: Long)

        /** Registered by Rust; the kill-switch sinkhole failed to arm. */
        @JvmStatic
        external fun nativeKillSwitchFailed(
            generation: Long,
            message: String,
            retryable: Boolean,
        )

        /** Registered by Rust; reports a proxy VpnService that could not start. */
        @JvmStatic
        external fun nativeProxyError(message: String, generation: Long)

        /** Registered by Rust; reports that the proxy VpnService TUN and forwarder are live. */
        @JvmStatic
        external fun nativeProxyReady(socksPort: Int, generation: Long)

        /** Registered by Rust; true when a proxy start attempt is still current. */
        @JvmStatic
        external fun nativeIsCurrentProxyGeneration(generation: Long): Boolean

        /** Registered by Rust; true when a native tunnel start is still current. */
        @JvmStatic
        external fun nativeIsCurrentNativeSession(generation: Long): Boolean

        /** Registered by Rust; retargets the live tun2socks monitor after reuse. */
        @JvmStatic
        external fun updateTunnelGenerationNative(generation: Long): Boolean

        /** Registered by Rust; starts the userspace forwarder for a session. */
        @JvmStatic
        external fun startTunnelNative(fd: Int, socksPort: Int, generation: Long): Boolean

        /** Registered by Rust; stops the userspace forwarder. */
        @JvmStatic
        external fun stopTunnelNative()

        /** Registered by Rust; imports one or more config bodies. */
        @JvmStatic
        external fun nativeImportConfigs(group: String, filesJson: String)

        /** Registered by Rust; adds a native transport log line to the app log. */
        @JvmStatic
        external fun nativeLog(line: String)

        /** Registered by Rust; receives the text scanned from a QR code. */
        @JvmStatic
        external fun nativeQrResult(text: String)

        /** Registered by Rust; a system VPN revoke hands the slot to another app. */
        @JvmStatic
        external fun nativeVpnRevoked(reason: String)

        /** Registered by Rust; applies a full-store backup. */
        @JvmStatic
        external fun nativeImportBackup(text: String)

        /** Registered by Rust; validates and applies the native editor's body. */
        @JvmStatic
        external fun nativeConfigEdited(id: String, text: String): Boolean

        /** Debug-only smoke hook: confirm the currently open Slint warning. */
        @JvmStatic
        external fun nativeDebugConfirmWarning()

        /** Debug-only e2e hooks used by the protocol matrix smoke. */
        @JvmStatic
        external fun nativeE2EConnect(id: String)

        @JvmStatic
        external fun nativeE2EDisconnect()

        /** Debug-only smoke hook: run the production Rust userspace probe. */
        @JvmStatic
        external fun nativeProbeSmoke(config: String): String

        /** Registered by Rust; the OS/app locale list changed at runtime. */
        @JvmStatic
        external fun nativeLocaleChanged()

        /** Registered by Rust; the default network became available or lost. */
        @JvmStatic
        external fun nativeNetworkChanged(online: Boolean)

        /** Whether Android currently has a usable default internet network. */
        @JvmStatic
        fun networkAvailable(): Boolean {
            val context = appContext ?: return true
            return try {
                val manager =
                    context.getSystemService(Context.CONNECTIVITY_SERVICE) as ConnectivityManager
                val active = manager.activeNetwork ?: return false
                val caps = manager.getNetworkCapabilities(active) ?: return false
                caps.hasCapability(NetworkCapabilities.NET_CAPABILITY_INTERNET) &&
                    (caps.hasCapability(NetworkCapabilities.NET_CAPABILITY_VALIDATED) ||
                        caps.hasTransport(NetworkCapabilities.TRANSPORT_VPN))
            } catch (error: Throwable) {
                Log.w(TAG, "could not inspect network availability: ${error.message}")
                true
            }
        }

        /** Resolved UI language from Rust, for native dialogs/toasts/notifications. */
        @JvmStatic
        fun setNativeLocale(tag: String): String {
            NativeLocale.update(tag)
            return tag
        }

        @JvmStatic
        fun nativeLibraryDir(): String =
            instance?.applicationInfo?.nativeLibraryDir ?: ""

        /**
         * Binds a probe socket to the physical network under the active VPN so
         * latency checks measure the raw path, not the tunnel.
         */
        @JvmStatic
        fun bindSocketToPhysicalNetwork(fd: Int): Boolean {
            val context = instance ?: appContext ?: return false
            return try {
                val manager =
                    context.getSystemService(Context.CONNECTIVITY_SERVICE) as ConnectivityManager
                val active = manager.activeNetwork ?: return false
                val activeCaps = manager.getNetworkCapabilities(active)
                val vpnActive =
                    activeCaps?.hasTransport(NetworkCapabilities.TRANSPORT_VPN) == true
                val target =
                    if (!vpnActive) {
                        active
                    } else {
                        val candidates = manager.allNetworks.filter { network ->
                            val caps = manager.getNetworkCapabilities(network) ?: return@filter false
                            caps.hasCapability(NetworkCapabilities.NET_CAPABILITY_INTERNET) &&
                                !caps.hasTransport(NetworkCapabilities.TRANSPORT_VPN)
                        }
                        candidates.firstOrNull { network ->
                            manager.getNetworkCapabilities(network)
                                ?.hasCapability(NetworkCapabilities.NET_CAPABILITY_VALIDATED) == true
                        } ?: candidates.firstOrNull() ?: run {
                            Log.w(TAG, "no non-VPN physical network available for probe binding")
                            return false
                        }
                    }
                val descriptor = ParcelFileDescriptor.fromFd(fd)
                try {
                    target.bindSocket(descriptor.fileDescriptor)
                    true
                } finally {
                    descriptor.close()
                }
            } catch (error: Throwable) {
                Log.w(TAG, "could not bind socket $fd to the physical network: ${error.message}")
                false
            }
        }

        /**
         * True only when Android's active network is a VPN that captures this
         * app's own traffic. Split tunneling can exclude Bamdad itself (most
         * notably in allow-only mode), in which case a direct exit-IP probe
         * would report the physical user address instead of the tunnel exit.
         */
        @JvmStatic
        fun vpnCapturesAppTraffic(): Boolean {
            val context = instance ?: appContext ?: return false
            return try {
                val manager =
                    context.getSystemService(Context.CONNECTIVITY_SERVICE) as ConnectivityManager
                val active = manager.activeNetwork ?: return false
                val caps = manager.getNetworkCapabilities(active) ?: return false
                if (!caps.hasTransport(NetworkCapabilities.TRANSPORT_VPN)) return false
                val backendCapture = TunnelController.current()?.capturesAppTraffic()
                if (backendCapture != null) return backendCapture
                TunnelOptions.appIsCaptured(context.packageName)
            } catch (error: Throwable) {
                Log.w(TAG, "could not inspect the active VPN network: ${error.message}")
                false
            }
        }

        @Volatile
        private var cachedWireGuardVersion: String? = null
        @Volatile
        private var cachedOpenVpnVersion: String? = null

        /** Version of the bundled WireGuard/AmneziaWG userspace backend. */
        @JvmStatic
        fun wireGuardVersion(): String {
            cachedWireGuardVersion?.let { return it }
            val value = try {
                val context = instance ?: appContext
                context?.let { org.amnezia.awg.backend.GoBackend(it).version } ?: "unavailable"
            } catch (error: Throwable) {
                Log.w(TAG, "could not read the WireGuard version", error)
                "unavailable"
            }
            cachedWireGuardVersion = value
            return value
        }

        /** Version of the bundled OpenVPN 3 core library. */
        @JvmStatic
        fun openVpnVersion(): String {
            cachedOpenVpnVersion?.let { return it }
            val value = try {
                OpenVpnNative.nativeVersion()
            } catch (error: Throwable) {
                Log.w(TAG, "could not read the OpenVPN version", error)
                "unavailable"
            }
            cachedOpenVpnVersion = value
            return value
        }

        @JvmStatic
        fun contentReady() {
            instance?.reportFullyDrawn()
            Log.i(TAG, "content ready")
        }

        /**
         * Called from Rust when the core reaches Running. Handles the
         * VpnService consent flow on the main thread, then starts the tunnel.
         */
        @JvmStatic
        fun startVpn(socksPort: Int, generation: Long) {
            if (instance == null) {
                nativeProxyError("VPN could not start: the app window is gone", generation)
                return
            }
            Handler(Looper.getMainLooper()).post {
                pendingVpnPort = socksPort
                pendingVpnGeneration = generation
                val activity = instance ?: run {
                    nativeProxyError("VPN could not start: the app window is gone", generation)
                    return@post
                }
                requestNotificationPermission(activity)
                val consent = VpnService.prepare(activity)
                if (consent != null) {
                    activity.startActivityForResult(consent, VPN_REQUEST)
                } else {
                    releaseKillSwitch(activity)
                    awaitVpnSlot(includeNative = true, allowProxyReuse = true) {
                        if (nativeIsCurrentProxyGeneration(generation)) {
                            startVpnService(activity, socksPort, generation)
                        }
                    }
                }
            }
        }

        @JvmStatic
        fun stopVpn() {
            val context = instance ?: appContext ?: return
            Log.i(TAG, "stopVpn requested")
            Handler(Looper.getMainLooper()).post {
                BamdadVpnService.stop(context)
            }
        }

        /**
         * Starts a userspace WireGuard/AmneziaWG config for an HTTP TTFB
         * probe and returns the loopback SOCKS5 port, or "" on failure.
         * This never touches the VpnService slot.
         */
        @JvmStatic
        fun probeNativeConfig(request: String): String {
            return try {
                val json = JSONObject(request)
                val raw = json.getString("config")
                val dnsOverride = json.optString("dns")
                val clean = raw.trimStart { it.isWhitespace() || it == '\uFEFF' || it == '\u200B' }
                val options = WireGuardConfig.applyTunnelOptions(
                    clean,
                    instance?.packageName ?: appContext?.packageName ?: "",
                    dnsOverride,
                )
                val resolved = WireGuardConfig.prepare(options)
                val parsed = Config.parse(BufferedReader(StringReader(resolved)))
                if (AmneziaWgBackend.probeConflictsWithActive(parsed)) {
                    Log.w(TAG, "native probe skipped: same WireGuard peer identity as the live tunnel")
                    return ""
                }
                val addresses = parsed.`interface`.addresses
                    .joinToString(",") { it.address.hostAddress }
                val dns = parsed.`interface`.dnsServers
                    .joinToString(",") { it.hostAddress }
                val mtu = parsed.`interface`.mtu.orElse(1280)
                NativeProbe.load()
                val port = NativeProbe.awgProbeStart(
                    parsed.toAwgUserspaceString(),
                    addresses,
                    dns,
                    mtu,
                )
                if (port > 0) port.toString() else ""
            } catch (error: Throwable) {
                Log.w(TAG, "native probe start failed: ${error.message}")
                ""
            }
        }

        @JvmStatic
        fun stopNativeProbe(port: String) {
            val value = port.toIntOrNull() ?: return
            runCatching { NativeProbe.awgProbeStop(value) }
                .onFailure { Log.w(TAG, "native probe stop failed: ${it.message}") }
        }

        /**
         * Starts a userspace OpenVPN session and returns the loopback SOCKS5
         * port, or "" when the profile cannot be brought up. This never takes
         * the VpnService slot.
         */
        @JvmStatic
        fun probeOpenVpnConfig(request: String): String {
            if (!OpenVpnService.released()) {
                Log.w(TAG, "OpenVPN probe skipped: a live OpenVPN service owns the native core")
                return ""
            }
            return try {
                val json = JSONObject(request)
                val config = json.optString("config")
                if (config.isBlank()) return ""
                val username = json.optString("username")
                val password = json.optString("password")
                val port = OpenVpnProbe.probe(config, username, password)
                if (port > 0) port.toString() else ""
            } catch (error: Throwable) {
                Log.w(TAG, "OpenVPN probe failed: ${error.message}")
                ""
            }
        }

        @JvmStatic
        fun stopOpenVpnProbe() {
            runCatching { OpenVpnProbe.stop() }
                .onFailure { Log.w(TAG, "OpenVPN probe stop failed: ${it.message}") }
        }

        /**
         * Starts a native WireGuard/AmneziaWG backend. The backend owns its
         * own VpnService; the existing proxy VpnService must already be
         * stopped by Rust.
         */
        private fun nativeErrorJson(message: String, session: Long): String =
            JSONObject().apply {
                put("state", "error")
                put("error", message)
                if (session != 0L) put("session", session)
            }.toString()

        @JvmStatic
        fun startNativeTunnel(json: String) {
            val session = runCatching { JSONObject(json).optLong("session", 0L) }
                .getOrDefault(0L)
            if (session <= 0L || !nativeIsCurrentNativeSession(session)) {
                Log.i(TAG, "ignoring stale native tunnel start session=$session")
                return
            }
            if (instance == null) {
                nativeTunnelEvent(
                    nativeErrorJson("VPN could not start: the app window is gone", session),
                )
                return
            }
            Handler(Looper.getMainLooper()).post {
                val activity = instance ?: run {
                    nativeTunnelEvent(
                        nativeErrorJson("VPN could not start: the app window is gone", session),
                    )
                    return@post
                }
                if (!nativeIsCurrentNativeSession(session)) return@post
                requestNotificationPermission(activity)
                val consent = VpnService.prepare(activity)
                if (consent != null) {
                    pendingNativeTunnel = json
                    pendingNativeSession = session
                    activity.startActivityForResult(consent, VPN_REQUEST_NATIVE)
                } else {
                    releaseKillSwitch(activity)
                    awaitVpnSlot {
                        if (nativeIsCurrentNativeSession(session)) {
                            startNativeTunnelService(activity, json)
                        }
                    }
                }
            }
        }

        @JvmStatic
        fun exportBackup(json: String) {
            val activity = instance ?: return
            pendingBackup = json
            Handler(Looper.getMainLooper()).post {
                val intent = Intent(Intent.ACTION_CREATE_DOCUMENT).apply {
                    addCategory(Intent.CATEGORY_OPENABLE)
                    type = "application/json"
                    putExtra(Intent.EXTRA_TITLE, "bamdad-backup.json")
                }
                activity.startActivityForResult(intent, BACKUP_CREATE_REQUEST)
            }
        }

        @JvmStatic
        fun openBackupFile() {
            val activity = instance ?: return
            Handler(Looper.getMainLooper()).post {
                val intent = Intent(Intent.ACTION_OPEN_DOCUMENT).apply {
                    addCategory(Intent.CATEGORY_OPENABLE)
                    // Chat/download providers often report `.json` files as
                    // text/plain or application/octet-stream. Filtering by
                    // application/json hid the backup completely on some
                    // devices, so show all openable documents and validate the
                    // contents in Rust.
                    type = "*/*"
                }
                Log.i(TAG, "backup import: opening document picker")
                activity.startActivityForResult(intent, BACKUP_OPEN_REQUEST)
            }
        }

        /** Debug-only smoke hook: deliver a URI to the normal result path. */
        @JvmStatic
        fun debugImportBackupUri(uri: String) {
            val activity = instance ?: return
            Handler(Looper.getMainLooper()).post {
                activity.onActivityResult(
                    BACKUP_OPEN_REQUEST,
                    Activity.RESULT_OK,
                    Intent().setData(Uri.parse(uri)),
                )
            }
        }

        @JvmStatic
        fun openImportFile() {
            val activity = instance ?: return
            Handler(Looper.getMainLooper()).post {
                FileImporter.pick(activity)
            }
        }

        /** Opens the embedded ZXing scanner. The result comes back through
         * onActivityResult and is forwarded to Rust as nativeQrResult. */
        @JvmStatic
        fun scanQr() {
            val activity = instance ?: return
            Handler(Looper.getMainLooper()).post {
                IntentIntegrator(activity)
                    .setDesiredBarcodeFormats(IntentIntegrator.QR_CODE)
                    .setPrompt("Scan a Bamdad config or subscription")
                    .setBeepEnabled(false)
                    .setOrientationLocked(false)
                    .initiateScan()
            }
        }

        /** Metadata for an existing split-apps selection (startup repaint). */
        @JvmStatic
        fun appDetails(csv: String): String {
            val activity = instance ?: return "[]"
            val selected = csv.split(',')
                .map { it.trim() }
                .filter { it.isNotEmpty() }
                .toSet()
            return SplitAppsDialog.details(activity, selected)
        }

        /** Native Android config editor: live highlighting, wrapping, line numbers. */
        @JvmStatic
        fun editConfig(payload: String) {
            val activity = instance ?: return
            val json = runCatching { JSONObject(payload) }.getOrNull() ?: return
            val id = json.optString("id")
            val name = json.optString("name", "config")
            val text = json.optString("text")
            val accent = json.optString("accent", "cyan")
            val theme = json.optString("theme", "dark")
            Handler(Looper.getMainLooper()).post {
                ConfigEditorDialog.show(activity, id, name, text, accent, theme)
            }
        }

        /** Native picker for split-tunneling apps (search, icons, sorting). */
        @JvmStatic
        fun pickSplitApps(payload: String) {
            val activity = instance ?: return
            val json = runCatching { JSONObject(payload) }.getOrNull() ?: return
            val current = json.optString("current")
            val accent = json.optString("accent", "cyan")
            val theme = json.optString("theme", "dark")
            Handler(Looper.getMainLooper()).post {
                SplitAppsDialog.show(activity, current, accent, theme)
            }
        }

        @JvmStatic
        fun configureTunnel(json: String) {
            TunnelOptions.configure(json)
        }

        /** Debug smoke hook: applies tunnel options and returns the split validation. */
        @JvmStatic
        fun debugValidateSplitOptions(json: String): String {
            val selfPackage = appContext?.packageName ?: instance?.packageName ?: "com.mehrnet.bamdad"
            return TunnelOptions.validateOptionsPayload(json, selfPackage, ipv6Captured = true)
                ?: "ok"
        }

        /** True while any Bamdad VPN service still holds the Android VPN slot. */
        @JvmStatic
        fun vpnSlotBusy(): Boolean =
            !BamdadVpnService.released() ||
                !OpenVpnService.released() ||
                CharonVpnService.released() == false ||
                KillSwitchService.isActive() ||
                TunnelController.released() == false

        /** Opens provider/support links from the subscription cards. */
        @JvmStatic
        fun openUrl(url: String) {
            val activity = instance ?: return
            Handler(Looper.getMainLooper()).post {
                runCatching {
                    activity.startActivity(Intent(Intent.ACTION_VIEW, Uri.parse(url)))
                }.onFailure { Log.w(TAG, "openUrl failed: $it") }
            }
        }

        @JvmStatic
        fun startKillSwitch(generation: Long) {
            if (generation <= 0L || !nativeIsCurrentKillSwitchGeneration(generation)) {
                Log.i(TAG, "ignoring stale kill-switch start generation=$generation")
                return
            }
            if (instance == null && appContext == null) {
                Log.w(TAG, "startKillSwitch: no context available")
                nativeKillSwitchFailed(generation, "Kill switch could not start: no Android context", true)
                return
            }
            Handler(Looper.getMainLooper()).post {
                if (!nativeIsCurrentKillSwitchGeneration(generation)) return@post
                awaitVpnSlot(includeNative = true, includeKillSwitch = false) {
                    if (!nativeIsCurrentKillSwitchGeneration(generation)) return@awaitVpnSlot
                    val context = instance ?: appContext ?: run {
                        nativeKillSwitchFailed(
                            generation,
                            "Kill switch could not start: no Android context",
                            true,
                        )
                        return@awaitVpnSlot
                    }
                    val activity = instance
                    val consent = VpnService.prepare(context)
                    Log.i(TAG, "startKillSwitch: consent=${consent != null}")
                    if (consent != null) {
                        if (activity == null || activity.isFinishing || activity.isDestroyed) {
                            nativeKillSwitchFailed(
                                generation,
                                "Kill switch needs the app window to grant VPN permission",
                                true,
                            )
                        } else {
                            pendingKillSwitchGeneration = generation
                            activity.startActivityForResult(consent, VPN_REQUEST_KILL)
                        }
                    } else {
                        KillSwitchService.start(context, generation)
                    }
                }
            }
        }

        @JvmStatic
        fun stopKillSwitch() {
            val context = instance ?: appContext ?: return
            Handler(Looper.getMainLooper()).post {
                KillSwitchService.stop(context)
            }
        }

        /** Re-emits the live native backend status (debug/UI resync helper). */
        @JvmStatic
        fun refreshTunnelStatus() {
            TunnelService.republishCurrent()
        }

        @JvmStatic
        fun stopNativeTunnel() {
            pendingNativeTunnel = null
            pendingNativeSession = 0L
            val context = instance ?: appContext ?: return
            Handler(Looper.getMainLooper()).post {
                val intent = Intent(context, TunnelService::class.java).apply {
                    action = TunnelService.ACTION_STOP
                }
                runCatching { context.startService(intent) }
                    .onFailure { error ->
                        Log.w(TAG, "stopNativeTunnel failed: ${error.message}")
                        // A background start restriction must not leave the
                        // native tunnel service running; stopService is allowed.
                        runCatching {
                            context.stopService(Intent(context, TunnelService::class.java))
                        }
                    }
            }
        }

        /** Forwards Rust tunnel output to logcat. */
        @JvmStatic
        fun logLine(line: String) {
            Log.i("BamdadTunnel", line)
        }

        /** Enables the launcher alias for the active accent. Safe because the
         * aliases target the short-lived LauncherActivity shim, not this
         * NativeActivity. */
        @JvmStatic
        fun applyLauncherAccent(accent: String) {
            val context = instance?.applicationContext ?: appContext ?: return
            val prefs = context.getSharedPreferences("bamdad_launcher", Context.MODE_PRIVATE)
            if (prefs.getBoolean("applied", false) && prefs.getString("accent", null) == accent) {
                return
            }
            // Nine PackageManager binder writes on the main thread slowed every
            // cold start. Apply the alias change once per accent change on a
            // background thread instead.
            Thread({
                val pkg = context.packageName
                val aliases = mapOf(
                    "cyan" to "$pkg.LauncherCyan",
                    "blue" to "$pkg.LauncherBlue",
                    "red" to "$pkg.LauncherRed",
                    "green" to "$pkg.LauncherGreen",
                    "purple" to "$pkg.LauncherPurple",
                    "orange" to "$pkg.LauncherOrange",
                    "pink" to "$pkg.LauncherPink",
                    "gray" to "$pkg.LauncherGray",
                )
                val chosen = aliases[accent] ?: aliases["cyan"]!!
                var ok = true
                for ((_, component) in aliases) {
                    val state = if (component == chosen) {
                        android.content.pm.PackageManager.COMPONENT_ENABLED_STATE_ENABLED
                    } else {
                        android.content.pm.PackageManager.COMPONENT_ENABLED_STATE_DISABLED
                    }
                    try {
                        val name = android.content.ComponentName(pkg, component)
                        if (context.packageManager.getComponentEnabledSetting(name) != state) {
                            context.packageManager.setComponentEnabledSetting(
                                name,
                                state,
                                android.content.pm.PackageManager.DONT_KILL_APP,
                            )
                        }
                    } catch (error: Throwable) {
                        ok = false
                        Log.w(TAG, "launcher icon update failed: ${error.message}")
                    }
                }
                if (ok) {
                    prefs.edit().putString("accent", accent).putBoolean("applied", true).apply()
                }
            }, "bamdad-launcher-accent").start()
        }

        /** Updates the foreground VPN notification with the active config and totals. */
        @JvmStatic
        fun updateVpnNotification(profile: String, down: String, up: String, accent: String) {
            BamdadVpnService.updateStats(profile, down, up, accent)
        }

        /** Android's accessibility font scale, used to size Slint text. */
        @JvmStatic
        fun fontScale(): Float =
            instance?.resources?.configuration?.fontScale ?: 1f

        /** Ordered BCP 47 locales for the app, including system/per-app choices. */
        @JvmStatic
        fun preferredLocales(): String =
            LocaleList.getDefault().toLanguageTags()

        /** Opens the downloaded APK in the system package installer. */
        @JvmStatic
        fun installUpdate(path: String): String {
            val activity = instance ?: return "the app window is gone"
            return try {
                val file = File(path)
                if (!file.isFile) return NativeLocale.string(activity, R.string.downloaded_apk_missing)
                val uri = FileProvider.getUriForFile(
                    activity,
                    "${activity.packageName}.fileprovider",
                    file,
                )
                val intent = Intent(Intent.ACTION_VIEW).apply {
                    setDataAndType(uri, "application/vnd.android.package-archive")
                    addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION)
                    addFlags(Intent.FLAG_ACTIVITY_NEW_TASK)
                }
                activity.startActivity(intent)
                ""
            } catch (error: Throwable) {
                Log.e(TAG, "could not open the package installer", error)
                NativeLocale.string(activity, R.string.package_installer_could_not_open, error.message)
            }
        }

        /** Resolves the current Android system theme for the appearance setting. */
        @JvmStatic
        fun systemTheme(): String {
            val uiMode = instance?.resources?.configuration?.uiMode ?: 0
            return if ((uiMode and Configuration.UI_MODE_NIGHT_MASK) ==
                Configuration.UI_MODE_NIGHT_YES) "dark" else "light"
        }

        /** Reads plain text from the clipboard for the import dialog. */
        @JvmStatic
        fun readClipboard(): String {
            val activity = instance ?: return ""
            return try {
                val clipboard =
                    activity.getSystemService(Context.CLIPBOARD_SERVICE) as ClipboardManager
                val clip = clipboard.primaryClip ?: return ""
                if (clip.itemCount == 0) return ""
                clip.getItemAt(0).coerceToText(activity).toString()
            } catch (error: Throwable) {
                Log.w(TAG, "readClipboard failed", error)
                ""
            }
        }

        /** Copies the current Settings log to the clipboard. */
        @JvmStatic
        fun copyLogs(text: String) {
            val activity = instance ?: return
            Handler(Looper.getMainLooper()).post {
                val clipboard =
                    activity.getSystemService(Context.CLIPBOARD_SERVICE) as ClipboardManager
                clipboard.setPrimaryClip(ClipData.newPlainText(NativeLocale.string(activity, R.string.bamdad_logs), text))
                Toast.makeText(activity, NativeLocale.string(activity, R.string.bamdad_logs_copied), Toast.LENGTH_SHORT).show()
            }
        }

        /** Opens the Android share sheet with a real bamdad-log-*.txt document. */
        @JvmStatic
        fun shareLogs(text: String) {
            val activity = instance ?: return
            Handler(Looper.getMainLooper()).post {
                try {
                    val directory = File(activity.cacheDir, "shared-logs").apply { mkdirs() }
                    val stamp = SimpleDateFormat("yyyyMMdd-HHmmss", Locale.US).format(Date())
                    val file = File(directory, "bamdad-log-$stamp.txt")
                    file.writeText(text)
                    val uri = FileProvider.getUriForFile(
                        activity,
                        "${activity.packageName}.fileprovider",
                        file,
                    )
                    val intent = Intent(Intent.ACTION_SEND).apply {
                        type = "text/plain"
                        putExtra(Intent.EXTRA_SUBJECT, NativeLocale.string(activity, R.string.bamdad_logs))
                        putExtra(Intent.EXTRA_STREAM, uri)
                        clipData = ClipData.newRawUri(NativeLocale.string(activity, R.string.bamdad_logs), uri)
                        addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION)
                    }
                    activity.startActivity(
                        Intent.createChooser(intent, NativeLocale.string(activity, R.string.share_logs_chooser)),
                    )
                } catch (error: Throwable) {
                    Log.e(TAG, "shareLogs failed", error)
                    Toast.makeText(activity, NativeLocale.string(activity, R.string.could_not_share_logs), Toast.LENGTH_SHORT).show()
                }
            }
        }

        /** Shares the config body as text, not as a file attachment. */
        @JvmStatic
        fun shareConfig(payload: String) {
            val activity = instance ?: return
            val json = runCatching { JSONObject(payload) }.getOrNull() ?: return
            val name = json.optString("name", NativeLocale.string(activity, R.string.bamdad_config))
            val text = json.optString("text")
            if (text.isBlank()) return
            Handler(Looper.getMainLooper()).post {
                try {
                    val intent = Intent(Intent.ACTION_SEND).apply {
                        type = "text/plain"
                        putExtra(Intent.EXTRA_SUBJECT, name)
                        putExtra(Intent.EXTRA_TEXT, text)
                    }
                    Log.i(TAG, "share config text: $name")
                    activity.startActivity(
                        Intent.createChooser(intent, NativeLocale.string(activity, R.string.share_config_chooser)),
                    )
                } catch (error: Throwable) {
                    Log.e(TAG, "shareConfig failed", error)
                    Toast.makeText(activity, NativeLocale.string(activity, R.string.could_not_share_config), Toast.LENGTH_SHORT).show()
                }
            }
        }

        /** Starts tun2socks against the VpnService descriptor (Rust native). */
        @JvmStatic
        fun startTunnel(fd: Int, socksPort: Int, generation: Long): Boolean =
            try {
                startTunnelNative(fd, socksPort, generation)
            } catch (error: Throwable) {
                Log.e(TAG, "native startTunnel failed", error)
                false
            }

        /** Stops the tun2socks child process (Rust native). */
        @JvmStatic
        fun stopTunnel() {
            try {
                stopTunnelNative()
            } catch (error: Throwable) {
                Log.e(TAG, "native stopTunnel failed", error)
            }
        }

        private fun startVpnService(context: Context, socksPort: Int, generation: Long) {
            BamdadVpnService.start(context, socksPort, generation)
        }

        private fun startNativeTunnelService(context: Context, json: String) {
            val intent = Intent(context, TunnelService::class.java).apply {
                action = TunnelService.ACTION_START
                putExtra(TunnelService.EXTRA_PROFILE, json)
            }
            try {
                if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.O) {
                    context.startForegroundService(intent)
                } else {
                    context.startService(intent)
                }
            } catch (error: Throwable) {
                Log.e(TAG, "could not start native tunnel service", error)
                nativeLog("BamdadTunnel: could not start service: ${error.message}")
                val session = runCatching { JSONObject(json).optLong("session", 0L) }
                    .getOrDefault(0L)
                nativeTunnelEvent(
                    nativeErrorJson("Could not start the tunnel service", session),
                )
            }
        }

        private fun requestNotificationPermission(activity: MainActivity) {
            if (
                Build.VERSION.SDK_INT >= 33 &&
                activity.checkSelfPermission(Manifest.permission.POST_NOTIFICATIONS) !=
                PackageManager.PERMISSION_GRANTED
            ) {
                activity.requestPermissions(
                    arrayOf(Manifest.permission.POST_NOTIFICATIONS),
                    NOTIFICATION_REQUEST,
                )
            }
        }
    }
}
