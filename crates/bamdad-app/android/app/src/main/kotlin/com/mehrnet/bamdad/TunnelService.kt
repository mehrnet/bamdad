package com.mehrnet.bamdad

import android.app.Service
import android.content.Intent
import android.os.Build
import android.util.Log
import org.json.JSONObject
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.Job
import kotlinx.coroutines.SupervisorJob
import kotlinx.coroutines.cancel
import kotlinx.coroutines.channels.Channel
import kotlinx.coroutines.delay
import kotlinx.coroutines.isActive
import kotlinx.coroutines.launch
import java.util.concurrent.atomic.AtomicLong

/**
 * Foreground owner for native tunnel backends. The backend itself owns the
 * Android VpnService; this service keeps the process alive and publishes the
 * transport-neutral status back to Rust.
 */
class TunnelService : Service() {
    companion object {
        private const val TAG = "BamdadTunnel"

        const val ACTION_START = "com.mehrnet.bamdad.tunnel.START"
        const val ACTION_STOP = "com.mehrnet.bamdad.tunnel.STOP"
        const val EXTRA_PROFILE = "profile"

        @Volatile
        private var instance: TunnelService? = null

        /**
         * Re-emit the live native status after the Activity resumes. The
         * tunnel can finish connecting while Android has paused the Slint
         * event loop, leaving the repainted UI on its last Connecting frame
         * even though the backend reached UP.
         */
        fun republishCurrent() {
            instance?.republish()
        }
    }

    private val scope = CoroutineScope(SupervisorJob() + Dispatchers.IO)
    private sealed class Command {
        data class Start(val raw: String?, val startId: Int, val generation: Long) : Command()
        data class Stop(val startId: Int, val generation: Long) : Command()
    }

    @Volatile
    private var profile: TunnelProfile? = null
    @Volatile
    private var lastStatus: TunnelStatus? = null
    @Volatile
    private var pollingJob: Job? = null
    private var connectJob: Job? = null
    private var commandJob: Job? = null
    private var lastLoggedState: TunnelState? = null
    private var shuttingDown = false

    /**
     * Every start/stop command is enqueued with a monotonically increasing
     * ticket and processed by one serialized actor. A queued stop cannot race
     * a newer connect, and a newer start invalidates all older callbacks.
     */
    private val commands = Channel<Command>(Channel.UNLIMITED)
    private val generation = AtomicLong(0L)

    private fun log(message: String) {
        Log.i(TAG, message)
        MainActivity.nativeLog("BamdadTunnel: $message")
    }

    override fun onBind(intent: Intent?): android.os.IBinder? = null

    override fun onCreate() {
        super.onCreate()
        instance = this
        BamdadNotification.ensureChannel(this)
        commandJob = scope.launch {
            for (command in commands) {
                handleCommand(command)
            }
        }
    }

    override fun onStartCommand(intent: Intent?, flags: Int, startId: Int): Int {
        when (intent?.action) {
            ACTION_STOP -> {
                val ticket = generation.incrementAndGet()
                if (!commands.trySend(Command.Stop(startId, ticket)).isSuccess) {
                    log("stop command dropped: service queue closed")
                }
                return START_NOT_STICKY
            }
            ACTION_START -> {
                val raw = intent.getStringExtra(EXTRA_PROFILE)
                val ticket = generation.incrementAndGet()
                if (!commands.trySend(Command.Start(raw, startId, ticket)).isSuccess) {
                    log("start command dropped: service queue closed")
                    stopSelf(startId)
                }
                return START_NOT_STICKY
            }
        }
        log("unknown start action: ${intent?.action}")
        if (lastStatus?.state == null) {
            stopSelf(startId)
        }
        return START_NOT_STICKY
    }

    private suspend fun handleCommand(command: Command) {
        when (command) {
            is Command.Stop -> {
                shuttingDown = true
                if (generation.get() == command.generation) {
                    pollingJob?.cancel()
                    pollingJob = null
                    connectJob?.cancel()
                    connectJob = null
                    TunnelController.disconnect()
                    // Rust already moved the bar to "Stopping…" and closes the
                    // event gate itself; publishing DOWN here could land after
                    // the next attempt started.
                    stopForegroundCompat()
                }
                stopSelf(command.startId)
            }
            is Command.Start -> {
                shuttingDown = false
                val previousState = lastStatus?.state
                pollingJob?.cancel()
                pollingJob = null
                connectJob?.cancel()
                connectJob = null
                lastStatus = null
                lastLoggedState = null
                val raw = command.raw ?: run {
                    log("native tunnel start without a profile")
                    val placeholder = TunnelProfile(
                        "",
                        NativeLocale.string(this, R.string.app_name),
                        TunnelTransport.PROXY,
                        "",
                    )
                    runCatching {
                        startForegroundCompat(
                            placeholder,
                            NativeLocale.string(this, R.string.profile_invalid),
                        )
                    }
                    MainActivity.nativeTunnelEvent(errorJson("Invalid native tunnel profile", 0L))
                    stopSelf(command.startId)
                    return
                }
                val rawSession = runCatching { JSONObject(raw).optLong("session", 0L) }
                    .getOrDefault(0L)
                val parsed = runCatching { TunnelProfile.fromJson(raw) }.getOrNull()
                    ?: run {
                        log("invalid native profile payload")
                        val placeholder = TunnelProfile(
                            "",
                            NativeLocale.string(this, R.string.app_name),
                            TunnelTransport.PROXY,
                            "",
                        )
                        runCatching {
                            startForegroundCompat(
                                placeholder,
                                NativeLocale.string(this, R.string.profile_invalid),
                            )
                        }
                        MainActivity.nativeTunnelEvent(
                            errorJson("Invalid native tunnel profile", rawSession),
                        )
                        stopSelf(command.startId)
                        return
                    }
                profile = parsed
                if (previousState == TunnelState.ERROR) {
                    log("reconnecting after error: ${parsed.name}")
                }
                log("service start ${parsed.name} (${parsed.transport})")
                try {
                    startForegroundCompat(
                        parsed,
                        NativeLocale.string(this, R.string.notification_connecting),
                    )
                } catch (error: Throwable) {
                    log("startForeground failed: ${error.message}")
                    MainActivity.nativeTunnelEvent(
                        errorJson("Could not start the VPN notification", parsed.session),
                    )
                    stopSelf(command.startId)
                    return
                }
                val attemptGeneration = command.generation
                connectJob = scope.launch {
                    try {
                        val connected = TunnelController.connect(this@TunnelService, parsed) { status ->
                            if (generation.get() == attemptGeneration) {
                                publish(parsed, status)
                            }
                        }
                        if (connected && generation.get() == attemptGeneration) {
                            startStatusPolling(parsed, attemptGeneration)
                        }
                    } catch (cancelled: CancellationException) {
                        // A stop or a newer profile pick cancelled this
                        // attempt; it must not report an error.
                        throw cancelled
                    } catch (error: Throwable) {
                        Log.e(TAG, "tunnel connect failed", error)
                        log("connect failed: ${error.message}")
                        if (generation.get() == attemptGeneration) {
                            publish(
                                parsed,
                                TunnelStatus(
                                    state = TunnelState.ERROR,
                                    error = error.message ?: "tunnel failed",
                                ),
                            )
                        }
                    }
                }
            }
        }
    }

    @Synchronized
    private fun republish() {
        if (shuttingDown) return
        val currentProfile = profile ?: return
        val status = lastStatus ?: TunnelController.status() ?: return
        if (generation.get() <= 0L) return
        publish(currentProfile, status)
    }

    @Synchronized
    private fun publish(profile: TunnelProfile, status: TunnelStatus) {
        lastStatus = status
        if (status.state != lastLoggedState) {
            lastLoggedState = status.state
            when (status.state) {
                TunnelState.ERROR -> log("error: ${status.error}")
                TunnelState.RECONNECTING -> log("reconnecting")
                TunnelState.UP -> log("up ${status.endpoint} ${status.localAddress}")
                else -> Unit
            }
        }
        BamdadNotification.update(
            this,
            BamdadNotification.TUNNEL_ID,
            profile.name,
            statusText(status),
            transportLabel(profile),
            profile.accent,
        )
        MainActivity.nativeTunnelEvent(status.toJson(profile.id, profile.session))
    }

    private fun errorJson(message: String, session: Long): String = JSONObject().apply {
        put("state", "error")
        put("error", message)
        if (session != 0L) put("session", session)
    }.toString()

    /**
     * Periodic fallback for byte counters/handshake timestamps and for
     * services that disappear. State transitions are pushed immediately by
     * OpenVpnService, CharonVpnService and the WireGuard backend observers.
     */
    private fun startStatusPolling(profile: TunnelProfile, attemptGeneration: Long) {
        pollingJob?.cancel()
        pollingJob = scope.launch {
            var upPolls = 0
            var lastHandshakeSeen = 0L
            var lastRxSeen = 0L
            var lastTxSeen = 0L
            var stalledSince = 0L
            while (isActive) {
                delay(1_000)
                if (generation.get() != attemptGeneration) return@launch
                val status = try {
                    TunnelController.status()
                } catch (error: Throwable) {
                    log("status poll failed: ${error.message}")
                    publish(
                        profile,
                        TunnelStatus(
                            state = TunnelState.ERROR,
                            error = "Could not read tunnel status: ${error.message ?: "backend failed"}",
                        ),
                    )
                    break
                }
                if (status == null) {
                    log("native backend disappeared while tunnel was active")
                    publish(
                        profile,
                        TunnelStatus(
                            state = TunnelState.ERROR,
                            error = "Tunnel backend stopped unexpectedly",
                        ),
                    )
                    break
                }
                if (profile.transport == TunnelTransport.OPENVPN ||
                    profile.transport == TunnelTransport.IPSEC
                ) {
                    publish(profile, status)
                    if (status.state == TunnelState.ERROR) {
                        // The core's own restart budget is exhausted; stop it
                        // instead of leaving a retry loop behind the UI.
                        TunnelController.disconnect()
                        break
                    }
                    if (status.state == TunnelState.DOWN) break
                    continue
                }
                if (status.state != TunnelState.UP && status.lastHandshake <= 0) {
                    // WireGuard/AmneziaWG stay CONNECTING until the Go backend
                    // reports a real peer handshake. Keep polling rather than
                    // ending the monitor on that intermediate state.
                    if (status.state != TunnelState.CONNECTING &&
                        status.state != TunnelState.RECONNECTING
                    ) {
                        publish(profile, status)
                        break
                    }
                    // A quiet WireGuard/AmneziaWG interface needs a packet
                    // entering the TUN before GoBackend initiates its
                    // handshake. Nudge it periodically while connecting so a
                    // healthy idle tunnel cannot stay yellow or trip the
                    // no-handshake timeout.
                    if (upPolls == 0 || upPolls % 5 == 0) {
                        runCatching { TunnelController.current()?.kickHandshake() }
                    }
                    publish(profile, status)
                    upPolls++
                } else if (status.state == TunnelState.UP && status.lastHandshake > 0) {
                    if (upPolls == 0) log("handshake established")
                    upPolls++
                    val now = System.currentTimeMillis()
                    val captured = MainActivity.vpnCapturesAppTraffic()
                    if (captured ||
                        status.lastHandshake != lastHandshakeSeen ||
                        status.rxBytes > lastRxSeen
                    ) {
                        stalledSince = 0L
                    } else if (status.txBytes > lastTxSeen) {
                        if (stalledSince == 0L) stalledSince = now
                    }
                    lastHandshakeSeen = status.lastHandshake
                    lastRxSeen = status.rxBytes
                    lastTxSeen = status.txBytes
                    if (!captured && stalledSince != 0L && now - stalledSince >= 45_000L) {
                        log("WireGuard peer stopped responding while outbound traffic was active")
                        publish(
                            profile,
                            TunnelStatus(
                                state = TunnelState.ERROR,
                                error = "WireGuard peer stopped responding. Check the endpoint and network.",
                            ),
                        )
                        TunnelController.disconnect()
                        break
                    }
                    publish(profile, status)
                    continue
                } else if (status.state == TunnelState.UP) {
                    // Defensive: never forward UP before a handshake.
                    publish(profile, status.copy(state = TunnelState.CONNECTING))
                    upPolls++
                } else {
                    publish(profile, status)
                    break
                }
                // 30 consecutive one-second polls without any handshake is the
                // hysteresis window before declaring a dead peer.
                if (upPolls >= 30) {
                    log("handshake timeout")
                    publish(
                        profile,
                        TunnelStatus(
                            state = TunnelState.ERROR,
                            error = "WireGuard handshake timed out. Check the endpoint, UDP port, and firewall.",
                        ),
                    )
                    TunnelController.disconnect()
                    break
                }
            }
        }
    }

    private fun statusText(status: TunnelStatus): String {
        if (status.state == TunnelState.ERROR) {
            return status.error ?: NativeLocale.string(this, R.string.notification_connection_failed)
        }
        if (status.state != TunnelState.UP) {
            return when (status.state) {
                TunnelState.CONNECTING -> NativeLocale.string(this, R.string.notification_connecting)
                TunnelState.RECONNECTING -> NativeLocale.string(this, R.string.notification_reconnecting)
                TunnelState.DISCONNECTING -> NativeLocale.string(this, R.string.notification_disconnecting)
                else -> NativeLocale.string(this, R.string.notification_disconnected)
            }
        }
        return "↓ ${formatBytes(status.rxBytes)}   ↑ ${formatBytes(status.txBytes)}"
    }

    /** Short transport label shown under the profile name. */
    private fun transportLabel(profile: TunnelProfile): String = when (profile.transport) {
        TunnelTransport.WIREGUARD -> "WireGuard"
        TunnelTransport.AMNEZIAWG -> "AmneziaWG"
        TunnelTransport.OPENVPN -> "OpenVPN"
        TunnelTransport.IPSEC -> "IPSec"
        TunnelTransport.PROXY -> NativeLocale.string(this, R.string.transport_proxy)
    }

    private fun startForegroundCompat(profile: TunnelProfile, text: String) {
        BamdadNotification.startForeground(
            this,
            BamdadNotification.TUNNEL_ID,
            profile.name,
            text,
            transportLabel(profile),
            profile.accent,
        )
    }

    private fun stopForegroundCompat() {
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.N) {
            stopForeground(STOP_FOREGROUND_REMOVE)
        } else {
            @Suppress("DEPRECATION")
            stopForeground(true)
        }
    }

    override fun onDestroy() {
        if (instance === this) {
            instance = null
        }
        generation.incrementAndGet()
        commands.close()
        commandJob?.cancel()
        pollingJob?.cancel()
        val active = lastStatus?.state == TunnelState.UP ||
            lastStatus?.state == TunnelState.CONNECTING ||
            lastStatus?.state == TunnelState.RECONNECTING
        if (!shuttingDown && active) {
            // Best-effort supervision when the system destroys the foreground
            // service without an app stop: tear the backend down and let Rust
            // apply the normal reconnect policy instead of leaving a zombie
            // backend in the process.
            log("service destroyed unexpectedly; releasing backend")
            runCatching {
                MainActivity.nativeTunnelEvent(
                    errorJson("Tunnel service was stopped by the system", profile?.session ?: 0L),
                )
            }
            Thread {
                runCatching {
                    kotlinx.coroutines.runBlocking { TunnelController.disconnect() }
                }
            }.start()
        }
        scope.cancel()
        super.onDestroy()
    }

    private fun formatBytes(bytes: Long): String {
        if (bytes < 1024) return "$bytes B"
        val units = arrayOf("KB", "MB", "GB", "TB")
        var value = bytes.toDouble()
        var unit = -1
        while (value >= 1024 && unit < units.lastIndex) {
            value /= 1024
            unit++
        }
        return String.format("%.1f %s", value, units[unit])
    }
}
