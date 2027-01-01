package com.mehrnet.bamdad;

/**
 * JNI binding for the in-process hev-socks5-tunnel C library.
 *
 * The native library registers these methods during JNI_OnLoad with
 * PKGNAME=com/mehrnet/bamdad and CLSNAME=HevTunnel (see
 * scripts/fetch-android-hev.sh). Keeping the class static and final matches
 * the registration table in hev-jni.c.
 */
public final class HevTunnel {
    static {
        System.loadLibrary("bamdad_hev");
    }

    private HevTunnel() {}

    public static native boolean TProxyStartService(String configPath, int fd);

    public static native boolean TProxyStopService();

    public static native boolean TProxyIsRunning();

    public static native long[] TProxyGetStats();
}
