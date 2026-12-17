package com.mehrnet.bamdad

/**
 * JNI bridge to the userspace WireGuard/AmneziaWG probe in
 * `libbamdad_awg_go.so`. It starts the same .conf in a gVisor netstack and
 * exposes a loopback SOCKS5 listener; it never takes the Android VpnService
 * slot, so measuring a stored config cannot drop the live connection.
 */
object NativeProbe {
    @Volatile
    private var loaded = false

    fun load() {
        if (loaded) return
        synchronized(this) {
            if (!loaded) {
                System.loadLibrary("bamdad_awg_go")
                loaded = true
            }
        }
    }

    external fun awgProbeStart(
        settings: String,
        addresses: String,
        dns: String,
        mtu: Int,
    ): Int

    /** Start a netstack on the peer end of an OpenVPN tun socketpair. */
    external fun awgProbeStartPacket(
        fd: Int,
        addresses: String,
        dns: String,
        mtu: Int,
    ): Int

    external fun awgProbeStop(port: Int)

    /** Called from Go probe sockets to keep their transport off the active VPN. */
    @JvmStatic
    fun protectProbeSocket(fd: Int): Boolean {
        // Prefer the live VpnService's own protection: it uses the exact
        // underlying physical network Android chose for the tunnel, which is
        // more reliable than guessing among multiple physical networks.
        if (BamdadVpnService.protectSocket(fd)) return true
        if (OpenVpnService.protectSocket(fd)) return true
        if (KillSwitchService.protectSocket(fd)) return true
        if (org.amnezia.awg.backend.GoBackend.protectSocket(fd)) return true
        return MainActivity.bindSocketToPhysicalNetwork(fd)
    }
}
