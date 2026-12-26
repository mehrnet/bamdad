package org.strongswan.android.logic

import android.app.PendingIntent
import android.content.Context
import android.content.Intent
import android.net.IpPrefix
import android.net.VpnService
import android.os.Build
import android.os.ParcelFileDescriptor
import android.util.Base64
import android.util.Log
import com.mehrnet.bamdad.Cidr
import com.mehrnet.bamdad.CidrRoutes
import com.mehrnet.bamdad.IpSecConfig
import com.mehrnet.bamdad.MainActivity
import com.mehrnet.bamdad.TunnelOptions
import com.mehrnet.bamdad.TunnelState
import java.io.ByteArrayInputStream
import java.io.File
import java.net.InetAddress
import java.security.KeyFactory
import java.security.PrivateKey
import java.security.cert.CertificateFactory
import java.security.spec.PKCS8EncodedKeySpec

/**
 * Host for the vendored strongSwan charon daemon.
 *
 * The native bridge (`libandroidbridge.so`) resolves this exact class name and
 * the `BuilderAdapter` nested class, so it lives in strongSwan's package. Only
 * the surface the native code calls is implemented: the upstream UI, profile
 * database, and notification code are not used.
 *
 * The service owns the VpnService slot for IPSec/IKEv2. Charon builds the tun
 * device through [BuilderAdapter] once the first CHILD_SA comes up, and reports
 * progress through [updateStatus].
 */
class CharonVpnService : VpnService() {
    companion object {
        private const val TAG = "BamdadCharon"
        private const val ACTION_CONNECT = "com.mehrnet.bamdad.ipsec.CONNECT"
        private const val ACTION_STOP = "com.mehrnet.bamdad.ipsec.STOP"
        private const val EXTRA_NAME = "name"
        private const val EXTRA_ACCENT = "accent"
        private const val EXTRA_CONFIG = "config"
        private const val EXTRA_USER = "user"
        private const val EXTRA_PASS = "pass"

        // strongSwan state codes (see charonservice.h).
        private const val CHILD_SA_UP = 1
        private const val CHILD_SA_DOWN = 2
        private const val AUTH_ERROR = 3
        private const val PEER_AUTH_ERROR = 4
        private const val LOOKUP_ERROR = 5
        private const val UNREACHABLE_ERROR = 6
        private const val CERTIFICATE_UNAVAILABLE = 7
        private const val GENERIC_ERROR = 8

        init {
            System.loadLibrary("androidbridge")
        }

        @Volatile
        private var instance: CharonVpnService? = null


        /**
         * charon is a process-wide singleton. The asynchronous teardown after a
         * disconnect must never overlap the next `initializeCharon`, or the
         * native libraries get deinitialized underneath the new session.
         */
        private val charonLock = Any()

        /** Latest connection state, polled by [com.mehrnet.bamdad.IpSecBackend]. */
        @Volatile
        var state: TunnelState = TunnelState.DOWN
            private set

        @Volatile
        var error: String? = null
            private set

        @Volatile
        private var hadConnection = false

        @Volatile
        private var observer: ((TunnelState, String?) -> Unit)? = null

        @Volatile
        private var appTrafficCaptured = false

        fun capturesAppTraffic(): Boolean? = instance?.let { appTrafficCaptured }

        fun setObserver(listener: ((TunnelState, String?) -> Unit)?) {
            observer = listener
        }

        @JvmStatic
        fun getAndroidVersion(): String = Build.VERSION.RELEASE ?: "unknown"

        @JvmStatic
        fun getDeviceString(): String =
            listOf(Build.MANUFACTURER, Build.MODEL)
                .filter { !it.isNullOrBlank() }
                .joinToString(" ")

        fun start(
            context: Context,
            name: String,
            accent: String,
            config: String,
            user: String,
            pass: String,
        ) {
            state = TunnelState.CONNECTING
            hadConnection = false
            error = null
            appTrafficCaptured = false
            val intent = Intent(context, CharonVpnService::class.java)
                .setAction(ACTION_CONNECT)
                .putExtra(EXTRA_NAME, name)
                .putExtra(EXTRA_ACCENT, accent)
                .putExtra(EXTRA_CONFIG, config)
                .putExtra(EXTRA_USER, user)
                .putExtra(EXTRA_PASS, pass)
            // TunnelService already keeps the process in the foreground (and
            // owns the notification), so this service does not need its own.
            context.startService(intent)
        }

        /**
         * True once the service is gone and any asynchronous charon teardown
         * has completed, so a new initializeCharon cannot race a late deinit.
         */
        @Volatile
        private var deinitPending = false

        fun released(): Boolean = instance == null && !deinitPending

        fun stop(context: Context) {
            appTrafficCaptured = false
            instance?.let { service ->
                service.stopping = true
                service.shutdown()
                service.publish(TunnelState.DOWN)
                service.stopSelf()
            }
            runCatching {
                context.stopService(Intent(context, CharonVpnService::class.java))
            }
            if (instance == null) {
                state = TunnelState.DOWN
                error = null
            }
        }
    }

    private var profileName = "IPSec"
    private var initialized = false
    /** This instance is being deliberately stopped/replaced by Bamdad. */
    private var stopping = false
    private var connecting = false
    private var trusted: Array<ByteArray> = emptyArray()
    private var userCertificate: Array<ByteArray> = emptyArray()
    private var userKey: PrivateKey? = null

    override fun onCreate() {
        super.onCreate()
        instance = this
    }

    override fun onStartCommand(intent: Intent?, flags: Int, startId: Int): Int {
        when (intent?.action) {
            ACTION_STOP -> {
                stopping = true
                shutdown()
                publish(TunnelState.DOWN)
                stopSelf()
                return START_NOT_STICKY
            }
            ACTION_CONNECT -> {
                stopping = false
                profileName = intent.getStringExtra(EXTRA_NAME).orEmpty().ifBlank { "IPSec" }
                val config = intent.getStringExtra(EXTRA_CONFIG).orEmpty()
                val user = intent.getStringExtra(EXTRA_USER).orEmpty()
                val pass = intent.getStringExtra(EXTRA_PASS).orEmpty()
                if (!connecting) {
                    connecting = true
                    Thread { connect(config, user, pass) }.start()
                }
                return START_NOT_STICKY
            }
        }
        return START_NOT_STICKY
    }

    override fun onRevoke() {
        Log.i(TAG, "VPN revoked by the system")
        val external = !stopping
        shutdown()
        publish(TunnelState.DOWN)
        if (external) {
            com.mehrnet.bamdad.MainActivity.nativeVpnRevoked("ipsec")
        }
        stopSelf()
        super.onRevoke()
    }

    override fun onDestroy() {
        shutdown()
        if (state != TunnelState.ERROR) {
            publish(TunnelState.DOWN)
        }
        if (instance === this) {
            instance = null
            appTrafficCaptured = false
        }
        super.onDestroy()
    }

    // --------------------------------------------------------------- connect

    private fun connect(xml: String, fallbackUser: String, fallbackPass: String) {
        if (stopping || instance !== this) return
        val config = IpSecConfig.parse(xml)
        if (config.server.isBlank()) {
            fail("profile has no gateway address")
            return
        }
        loadCredentials(config)
        if (stopping || instance !== this) return

        val appDir = File(filesDir, "ipsec").apply { mkdirs() }
        val builder = Builder()
            .setSession(profileName)
            .setMtu(config.mtu)
            .setConfigureIntent(configureIntent())
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q) {
            builder.setMetered(false)
        }

        val started = synchronized(charonLock) {
            initializeCharon(
                BuilderAdapter(builder, packageName) { Builder() },
                File(appDir, "charon.log").absolutePath,
                appDir.absolutePath,
                false,
                config.type.startsWith("ikev2-byod"),
            )
        }
        if (!started) {
            fail("charon failed to start")
            return
        }
        initialized = true
        if (stopping || instance !== this) {
            // stop() raced the native initializeCharon call; tear it down
            // before it can initiate a session for a dead service.
            shutdown()
            return
        }

        val user = config.username ?: fallbackUser.takeIf { it.isNotBlank() }
        val pass = config.password ?: fallbackPass.takeIf { it.isNotBlank() }
        Log.i(TAG, "connecting to ${config.server}:${config.port} as ${config.type}")
        initiate(settings(config, user, pass))
    }

    private fun configureIntent(): PendingIntent = PendingIntent.getActivity(
        this,
        0,
        Intent(this, MainActivity::class.java),
        PendingIntent.FLAG_IMMUTABLE or PendingIntent.FLAG_UPDATE_CURRENT,
    )

    /** Serializes the connection settings in libstrongswan's settings format. */
    private fun settings(config: IpSecConfig, user: String?, pass: String?): String = buildString {
        appendLine("global {")
        appendLine("    mtu=\"${config.mtu}\"")
        appendLine("    nat_keepalive=\"20\"")
        appendLine("    rsa_pss=\"1\"")
        appendLine("    crl=\"1\"")
        appendLine("    ocsp=\"1\"")
        appendLine("}")
        appendLine("connection {")
        appendLine("    type=\"${quote(config.type)}\"")
        appendLine("    server=\"${quote(config.server)}\"")
        appendLine("    port=\"${config.port}\"")
        user?.let { appendLine("    username=\"${quote(it)}\"") }
        pass?.let { appendLine("    password=\"${quote(it)}\"") }
        config.localId?.let { appendLine("    local_id=\"${quote(it)}\"") }
        config.remoteId?.let { appendLine("    remote_id=\"${quote(it)}\"") }
        appendLine("    certreq=\"1\"")
        appendLine("    strict_revocation=\"0\"")
        config.ikeProposal?.let { appendLine("    ike_proposal=\"${quote(it)}\"") }
        config.espProposal?.let { appendLine("    esp_proposal=\"${quote(it)}\"") }
        appendLine("}")
    }

    private fun quote(value: String): String =
        value.replace("\\", "\\\\").replace("\"", "\\\"")

    private fun loadCredentials(config: IpSecConfig) {
        trusted = parseCertificates(config.ca)
        userCertificate = parseCertificates(config.cert)
        userKey = config.key?.let { parsePrivateKey(it) }
        Log.i(
            TAG,
            "credentials: ${trusted.size} CA, ${userCertificate.size} client cert, key=${userKey != null}",
        )
    }

    private fun parseCertificates(pem: String?): Array<ByteArray> {
        if (pem.isNullOrBlank()) {
            return emptyArray()
        }
        val text = if (pem.contains("BEGIN CERTIFICATE")) {
            pem
        } else {
            "-----BEGIN CERTIFICATE-----\n${pem.trim()}\n-----END CERTIFICATE-----\n"
        }
        return runCatching {
            val factory = CertificateFactory.getInstance("X.509")
            factory
                .generateCertificates(ByteArrayInputStream(text.toByteArray()))
                .map { it.encoded }
                .toTypedArray()
        }.getOrElse {
            Log.w(TAG, "could not parse certificates: ${it.message}")
            emptyArray()
        }
    }

    private fun parsePrivateKey(pem: String): PrivateKey? {
        val body = pem
            .replace(Regex("-----BEGIN [A-Z ]+-----"), "")
            .replace(Regex("-----END [A-Z ]+-----"), "")
            .filterNot { it.isWhitespace() }
        val der = runCatching { Base64.decode(body, Base64.DEFAULT) }.getOrNull() ?: return null
        val spec = PKCS8EncodedKeySpec(der)
        for (algorithm in listOf("RSA", "EC", "Ed25519")) {
            runCatching { KeyFactory.getInstance(algorithm).generatePrivate(spec) }
                .getOrNull()
                ?.let { return it }
        }
        Log.w(TAG, "could not parse the client private key")
        return null
    }

    // -------------------------------------------------------------- callbacks

    /** Called by charon on every state change (see charonservice.h). */
    fun updateStatus(code: Int) {
        if (stopping || instance !== this) return
        Log.i(TAG, "state: $code")
        when (code) {
            CHILD_SA_UP -> {
                hadConnection = true
                publish(TunnelState.UP)
            }
            CHILD_SA_DOWN -> fail(
                if (hadConnection) "IPSec connection lost" else "IPSec negotiation failed",
            )
            AUTH_ERROR -> fail("authentication failed")
            PEER_AUTH_ERROR -> fail("server authentication failed")
            LOOKUP_ERROR -> fail("gateway could not be resolved")
            UNREACHABLE_ERROR -> fail("gateway unreachable")
            CERTIFICATE_UNAVAILABLE -> fail("client certificate unavailable")
            GENERIC_ERROR -> fail("IPSec negotiation failed")
            else -> Log.w(TAG, "unknown state code $code")
        }
    }

    fun updateImcState(state: Int) {}

    fun addRemediationInstruction(instruction: String) {
        Log.i(TAG, "remediation: $instruction")
    }

    fun getTrustedCertificates(): Array<ByteArray> = trusted

    fun getUserCertificate(): Array<ByteArray> = userCertificate

    fun getUserKey(): PrivateKey? = userKey

    // ---------------------------------------------------------------- helpers

    private fun publish(newState: TunnelState, message: String? = null) {
        if (instance !== this) return
        state = newState
        error = message
        Log.i(TAG, "state -> ${newState.name}" + (message?.let { " ($it)" } ?: ""))
        observer?.invoke(newState, message)
    }

    private fun fail(message: String) {
        Log.w(TAG, "IPSec failed: $message")
        publish(TunnelState.ERROR, message)
        shutdown()
        stopSelf()
    }

    private fun shutdown() {
        if (initialized) {
            initialized = false
            deinitPending = true
            Log.i(TAG, "deinit: start")
            // charon's teardown can block while it winds down its threads.
            // Never let that hold up the caller: the VpnService is stopped
            // right after this, which is what actually removes the tun.
            Thread {
                try {
                    synchronized(charonLock) { runCatching { deinitializeCharon() } }
                } finally {
                    deinitPending = false
                    Log.i(TAG, "deinit: done")
                }
            }.apply { isDaemon = true }.start()
        }
    }

    // ---------------------------------------------------------------- natives

    external fun initializeCharon(
        builder: BuilderAdapter,
        logfile: String,
        appdir: String,
        byod: Boolean,
        ipv6: Boolean,
    ): Boolean

    external fun deinitializeCharon()

    external fun initiate(config: String)

    /**
     * Wraps [VpnService.Builder] for the native code. strongSwan adds addresses,
     * routes, DNS servers and the MTU, then establishes the tun device here.
     */
    class BuilderAdapter(
        private var builder: VpnService.Builder,
        private val selfPackage: String = "",
        private val newBuilder: () -> VpnService.Builder,
    ) {
        private var established: VpnService.Builder? = null
        private var sawIpv6 = false
        private val routesForCapture = mutableListOf<Cidr>()
        private val dnsServers = mutableListOf<String>()

        @Synchronized
        fun addAddress(address: String, prefixLength: Int): Boolean = runCatching {
            if (address.contains(':') || prefixLength > 32) sawIpv6 = true
            builder.addAddress(address, prefixLength)
            true
        }.getOrDefault(false)

        @Synchronized
        fun addRoute(address: String, prefixLength: Int): Boolean = runCatching {
            if (address.contains(':') || prefixLength > 32) sawIpv6 = true
            CidrRoutes.parse("$address/$prefixLength")?.let { route ->
                routesForCapture.addAll(
                    if (TunnelOptions.bypass.isEmpty()) {
                        listOf(route)
                    } else {
                        CidrRoutes.subtractKeeping(route, TunnelOptions.bypass)
                    },
                )
            }
            // API 33 subtracts the bypass set in establish(). Older releases
            // have no excludeRoute, so the pushed route is cut into its
            // complement prefixes here.
            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU ||
                TunnelOptions.bypass.isEmpty()
            ) {
                builder.addRoute(address, prefixLength)
            } else {
                for (route in TunnelOptions.bypassRoutes("$address/$prefixLength")) {
                    builder.addRoute(InetAddress.getByName(route.address), route.prefix)
                }
            }
            true
        }.getOrDefault(false)

        @Synchronized
        fun addDnsServer(address: String): Boolean = runCatching {
            // Defer until establish() so IPv6 DNS filtering knows which
            // address families the negotiated tunnel actually routes.
            if (address.isNotBlank()) dnsServers.add(address)
            true
        }.getOrDefault(false)

        @Synchronized
        fun setMtu(mtu: Int): Boolean = runCatching {
            builder.setMtu(mtu)
            true
        }.getOrDefault(false)

        @Synchronized
        fun establish(): Int {
            val optionsError = TunnelOptions.apply(builder, selfPackage, sawIpv6)
            if (optionsError != null) {
                Log.w(TAG, "VPN options failed: $optionsError")
                return -1
            }
            if (TunnelOptions.dns.isEmpty()) {
                var added = 0
                for (server in dnsServers) {
                    if (!sawIpv6 && server.contains(':')) {
                        Log.w(TAG, "skipping pushed IPv6 DNS $server without IPv6 routes")
                        continue
                    }
                    if (runCatching { builder.addDnsServer(server) }.isSuccess) {
                        added++
                    }
                }
                if (added == 0) {
                    val fallbackError = TunnelOptions.addFallbackDns(builder, sawIpv6)
                    if (fallbackError != null) {
                        Log.w(TAG, "fallback DNS failed: $fallbackError")
                        return -1
                    }
                }
            }
            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU) {
                for (cidr in TunnelOptions.bypass) {
                    try {
                        builder.excludeRoute(IpPrefix(InetAddress.getByName(cidr.address), cidr.prefix))
                    } catch (error: Throwable) {
                        Log.w(TAG, "excludeRoute $cidr failed: ${error.message}")
                        return -1
                    }
                }
            }
            val fd: ParcelFileDescriptor = runCatching { builder.establish() }.getOrNull()
                ?: return -1
            established = builder
            builder = newBuilder()
            appTrafficCaptured =
                CidrRoutes.coversDefault(routesForCapture, ipv6 = false) &&
                    TunnelOptions.appIsCaptured(selfPackage)
            return fd.detachFd()
        }

        @Synchronized
        fun establishNoDns(): Int {
            val previous = established ?: return -1
            val fd: ParcelFileDescriptor = runCatching { previous.establish() }.getOrNull()
                ?: return -1
            return fd.detachFd()
        }
    }
}
