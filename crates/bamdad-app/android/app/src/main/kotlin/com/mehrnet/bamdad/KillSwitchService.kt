package com.mehrnet.bamdad

import android.content.Context
import android.content.Intent
import android.net.VpnService
import android.os.Build
import android.os.ParcelFileDescriptor
import android.util.Log

/**
 * No-leak sinkhole. While no tunnel owns the VPN slot, this service holds a
 * tun that captures all traffic and forwards nothing, so apps cannot fall back
 * to the physical network when the kill switch setting is enabled.
 */
class KillSwitchService : VpnService() {
    companion object {
        private const val TAG = "BamdadKillSwitch"
        private const val EXTRA_GENERATION = "generation"

        @Volatile
        private var active = false

        @Volatile
        private var instance: KillSwitchService? = null
        @Volatile
        private var latestRequestedGeneration = 0L

        fun isActive(): Boolean = active

        /** Exclude a probe socket from the sinkhole VPN when it owns the slot. */
        fun protectSocket(fd: Int): Boolean = instance?.protect(fd) == true

        fun start(context: Context, generation: Long) {
            latestRequestedGeneration = generation
            val intent = Intent(context, KillSwitchService::class.java)
                .putExtra(EXTRA_GENERATION, generation)
            try {
                if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.O) {
                    context.startForegroundService(intent)
                } else {
                    context.startService(intent)
                }
            } catch (error: Throwable) {
                if (latestRequestedGeneration == generation) latestRequestedGeneration = 0L
                Log.w(TAG, "could not start the kill switch: ${error.message}")
                MainActivity.nativeKillSwitchFailed(
                    generation,
                    "Could not start the kill switch service: ${error.message ?: error.javaClass.simpleName}",
                    true,
                )
            }
        }

        fun stop(context: Context) {
            latestRequestedGeneration = 0L
            instance?.stopping = true
            runCatching {
                context.stopService(Intent(context, KillSwitchService::class.java))
            }
            // `active` stays true until onDestroy: stopService is asynchronous,
            // and callers use isActive() to know the VPN slot is still held.
        }
    }

    private var tun: ParcelFileDescriptor? = null
    @Volatile
    private var stopping = false
    @Volatile
    private var revoked = false
    @Volatile
    private var requestGeneration = 0L

    override fun onCreate() {
        super.onCreate()
        instance = this
        BamdadNotification.ensureChannel(this)
    }

    override fun onStartCommand(intent: Intent?, flags: Int, startId: Int): Int {
        val generation = intent?.getLongExtra(EXTRA_GENERATION, 0L) ?: 0L
        val fromApp = generation > 0L
        if (fromApp &&
            (latestRequestedGeneration != generation ||
                !MainActivity.nativeIsCurrentKillSwitchGeneration(generation))
        ) {
            Log.i(TAG, "ignoring stale kill-switch start generation=$generation")
            stopSelf()
            return START_NOT_STICKY
        }
        stopping = false
        revoked = false
        requestGeneration = generation
        Log.i(TAG, "sinkhole start requested generation=$generation fromApp=$fromApp")
        if (!startForegroundNotification()) {
            if (fromApp) {
                MainActivity.nativeKillSwitchFailed(
                    generation,
                    "Could not start the kill-switch notification",
                    true,
                )
            }
            stopSelf()
            return START_NOT_STICKY
        }
        if (tun == null) {
            val builder = Builder()
                .setSession("Bamdad kill switch")
                .setMtu(1500)
                .setBlocking(true)
                .addAddress("10.255.255.2", 32)
                .addRoute("0.0.0.0", 0)
                .addRoute("::", 0)
            try {
                builder.addDisallowedApplication(packageName)
            } catch (_: Throwable) {
            }
            tun = try {
                builder.establish()
            } catch (error: Throwable) {
                Log.e(TAG, "establish failed", error)
                null
            }
            if (tun == null) {
                Log.e(TAG, "could not establish the sinkhole tun")
                if (fromApp) {
                    MainActivity.nativeKillSwitchFailed(
                        generation,
                        "Could not establish the kill-switch TUN",
                        true,
                    )
                }
                stopSelf()
                return START_NOT_STICKY
            }
            Log.i(TAG, "sinkhole tun established")
        }
        active = true
        if (fromApp) {
            MainActivity.nativeKillSwitchStarted(generation)
        }
        return START_NOT_STICKY
    }

    private fun startForegroundNotification(): Boolean =
        try {
            BamdadNotification.startForeground(
                this,
                BamdadNotification.KILL_SWITCH_ID,
                NativeLocale.string(this, R.string.app_name),
                NativeLocale.string(this, R.string.notification_traffic_blocked),
                NativeLocale.string(this, R.string.notification_kill_switch),
                "orange",
            )
            true
        } catch (error: Throwable) {
            Log.e(TAG, "could not start kill-switch foreground notification", error)
            false
        }

    override fun onRevoke() {
        // A handover to Bamdad's own tunnel stops the sinkhole first
        // (`stopping == true`). Any other revoke means another VPN app took the
        // slot: report it so Rust can surface the failure and stop the engine.
        val external = !stopping
        if (external) {
            revoked = true
            MainActivity.nativeVpnRevoked("kill-switch")
        }
        stopSelf()
        super.onRevoke()
    }

    override fun onDestroy() {
        val unexpected = active && !stopping && !revoked
        val generation = requestGeneration
        runCatching { tun?.close() }
        tun = null
        if (instance === this) {
            instance = null
        }
        active = false
        if (unexpected && generation > 0L) {
            MainActivity.nativeKillSwitchFailed(
                generation,
                "Kill switch service stopped unexpectedly",
                true,
            )
        }
        super.onDestroy()
    }
}
