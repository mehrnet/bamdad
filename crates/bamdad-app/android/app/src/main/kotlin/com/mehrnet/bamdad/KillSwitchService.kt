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

        @Volatile
        private var active = false

        @Volatile
        private var instance: KillSwitchService? = null

        fun isActive(): Boolean = active

        /** Exclude a probe socket from the sinkhole VPN when it owns the slot. */
        fun protectSocket(fd: Int): Boolean = instance?.protect(fd) == true

        fun start(context: Context) {
            val intent = Intent(context, KillSwitchService::class.java)
            try {
                if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.O) {
                    context.startForegroundService(intent)
                } else {
                    context.startService(intent)
                }
            } catch (error: Throwable) {
                Log.w(TAG, "could not start the kill switch: ${error.message}")
            }
        }

        fun stop(context: Context) {
            runCatching {
                context.stopService(Intent(context, KillSwitchService::class.java))
            }
            // `active` stays true until onDestroy: stopService is asynchronous,
            // and callers use isActive() to know the VPN slot is still held.
        }
    }

    private var tun: ParcelFileDescriptor? = null

    override fun onCreate() {
        super.onCreate()
        instance = this
        BamdadNotification.ensureChannel(this)
    }

    override fun onStartCommand(intent: Intent?, flags: Int, startId: Int): Int {
        Log.i(TAG, "sinkhole start requested")
        startForegroundNotification()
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
                stopSelf()
                return START_NOT_STICKY
            }
            Log.i(TAG, "sinkhole tun established")
        }
        active = true
        return START_STICKY
    }

    private fun startForegroundNotification() {
        BamdadNotification.startForeground(
            this,
            BamdadNotification.KILL_SWITCH_ID,
            NativeLocale.string(this, R.string.app_name),
            NativeLocale.string(this, R.string.notification_traffic_blocked),
            NativeLocale.string(this, R.string.notification_kill_switch),
            "orange",
        )
    }

    override fun onRevoke() {
        // The sinkhole is normally replaced by Bamdad's own tunnel when the
        // user connects. Never stop the engine here: that would kill the
        // connection that just took the slot. An external VPN taking over
        // from the sinkhole leaves Bamdad disconnected anyway.
        stopSelf()
        super.onRevoke()
    }

    override fun onDestroy() {
        runCatching { tun?.close() }
        tun = null
        if (instance === this) {
            instance = null
        }
        active = false
        super.onDestroy()
    }
}
