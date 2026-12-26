package com.mehrnet.bamdad

import android.content.Context
import kotlinx.coroutines.CompletableDeferred
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.withContext
import kotlinx.coroutines.withTimeoutOrNull

/**
 * OpenVPN transport. The OpenVPN 3 core runs in the `bamdad_openvpn3` native
 * library; [OpenVpnService] owns the tun device and reports events here.
 */
class OpenVpnBackend(private val context: Context) : TunnelBackend {
    companion object {
        private const val TAG = "BamdadOpenVpn"
        private const val CONNECT_TIMEOUT_MS = 25_000L
    }

    override val transport: TunnelTransport = TunnelTransport.OPENVPN
    override var onStatus: ((TunnelStatus) -> Unit)? = null

    override suspend fun connect(profile: TunnelProfile) {
        withContext(Dispatchers.IO) {
            MainActivity.nativeLog("BamdadOpenVpn: starting ${profile.name}")
            val ready = CompletableDeferred<TunnelStatus>()
            OpenVpnService.setObserver { status ->
                if (status.state == TunnelState.UP || status.state == TunnelState.ERROR) {
                    if (!ready.isCompleted) ready.complete(status)
                }
            }
            try {
                OpenVpnService.start(context, profile, profile.authUser, profile.authPass)
                publish(
                    TunnelStatus(
                        TunnelState.CONNECTING,
                        endpoint = OpenVpnService.snapshot().endpoint,
                    ),
                )
                val settled = withTimeoutOrNull(CONNECT_TIMEOUT_MS) { ready.await() }
                if (settled == null) {
                    // The core never settled; stop it instead of leaving an
                    // endless reconnect loop in the background.
                    OpenVpnService.setObserver(null)
                    OpenVpnService.stop(context)
                    throw IllegalStateException("OpenVPN could not connect")
                }
                val status = status()
                if (status.state == TunnelState.ERROR || settled.state == TunnelState.ERROR) {
                    val message = status.error ?: settled.error ?: "OpenVPN connection failed"
                    OpenVpnService.setObserver(null)
                    OpenVpnService.stop(context)
                    throw IllegalStateException(message)
                }
                publish(status)
                // Push later reconnect/error/up transitions straight to the
                // service instead of polling the native snapshot every 200 ms.
                OpenVpnService.setObserver { publish(status()) }
            } catch (error: Throwable) {
                OpenVpnService.setObserver(null)
                OpenVpnService.stop(context)
                throw error
            }
        }
    }

    override suspend fun disconnect() {
        withContext(Dispatchers.IO) {
            // No status event here: Rust owns the bar during a stop/switch,
            // and a late DOWN would close the next attempt's event gate.
            OpenVpnService.setObserver(null)
            OpenVpnService.stop(context)
        }
    }

    override fun released(): Boolean? = OpenVpnService.released()

    override fun capturesAppTraffic(): Boolean? = OpenVpnService.capturesAppTraffic()

    override fun status(): TunnelStatus {
        val snapshot = OpenVpnService.snapshot()
        val (rx, tx) = OpenVpnService.statistics()
        return snapshot.copy(rxBytes = rx, txBytes = tx)
    }

    private fun publish(status: TunnelStatus) {
        onStatus?.invoke(status)
    }
}
