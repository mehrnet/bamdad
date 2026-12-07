package com.mehrnet.bamdad

import androidx.annotation.Keep

/**
 * JNI surface for the OpenVPN 3 core. The native library is built from
 * `openvpn3-tunnel` and keeps the core session on its own worker thread.
 */
@Keep
object OpenVpnNative {
    init {
        System.loadLibrary("bamdad_openvpn3")
    }

    /** Binds the VpnService or probe bridge that receives tun callbacks. */
    @JvmStatic
    external fun nativeAttach(service: Any)

    /** Starts a session; returns immediately, events arrive on the service. */
    @JvmStatic
    external fun nativeConnect(
        profile: String,
        username: String,
        password: String,
        keyPassword: String,
        guiVersion: String,
    )

    /** Starts a probe session that uses a packet socketpair instead of VpnService. */
    @JvmStatic
    external fun nativeProbeConnect(
        profile: String,
        username: String,
        password: String,
        keyPassword: String,
        guiVersion: String,
    )

    /** Requests the running session to stop. */
    @JvmStatic
    external fun nativeStop()

    /** Stops and waits (bounded) for the core to release the tun fd. */
    @JvmStatic
    external fun nativeShutdown()

    /**
     * Detaches the destroyed service. Late events/tun requests from the old
     * core are dropped instead of reaching the next service instance.
     */
    @JvmStatic
    external fun nativeDetach()

    /** Returns `{"in":<rx>,"out":<tx>}` for the current session. */
    @JvmStatic
    external fun nativeStats(): String

    /** Parses a profile without connecting; returns a small JSON summary. */
    @JvmStatic
    external fun nativeEval(profile: String): String

    /** Returns the OpenVPN 3 core version string. */
    @JvmStatic
    external fun nativeVersion(): String
}
