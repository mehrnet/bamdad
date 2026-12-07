/* SPDX-License-Identifier: MIT
 *
 * Bamdad userspace WireGuard/AmneziaWG probe bridge. Appended to jni.c by
 * scripts/patch-amneziawg-probe.sh so it can reuse the existing go_string
 * helpers and stay inside the already-loaded libbamdad_awg_go.so.
 */

extern int awgProbeStart(struct go_string settings, struct go_string addresses,
                         struct go_string dns, int mtu);
extern int awgProbeStartPacket(int fd, struct go_string addresses,
                               struct go_string dns, int mtu);
extern void awgProbeStop(int port);

JNIEXPORT jint JNICALL Java_com_mehrnet_bamdad_NativeProbe_awgProbeStart(
    JNIEnv *env, jclass c, jstring settings, jstring addresses, jstring dns, jint mtu)
{
	const char *settings_str = (*env)->GetStringUTFChars(env, settings, 0);
	jsize settings_len = (*env)->GetStringUTFLength(env, settings);
	const char *addresses_str = (*env)->GetStringUTFChars(env, addresses, 0);
	jsize addresses_len = (*env)->GetStringUTFLength(env, addresses);
	const char *dns_str = (*env)->GetStringUTFChars(env, dns, 0);
	jsize dns_len = (*env)->GetStringUTFLength(env, dns);
	int ret = awgProbeStart(
		(struct go_string){.str = settings_str, .n = settings_len},
		(struct go_string){.str = addresses_str, .n = addresses_len},
		(struct go_string){.str = dns_str, .n = dns_len},
		mtu);
	(*env)->ReleaseStringUTFChars(env, settings, settings_str);
	(*env)->ReleaseStringUTFChars(env, addresses, addresses_str);
	(*env)->ReleaseStringUTFChars(env, dns, dns_str);
	return ret;
}

JNIEXPORT jint JNICALL Java_com_mehrnet_bamdad_NativeProbe_awgProbeStartPacket(
    JNIEnv *env, jclass c, jint fd, jstring addresses, jstring dns, jint mtu)
{
	const char *addresses_str = (*env)->GetStringUTFChars(env, addresses, 0);
	jsize addresses_len = (*env)->GetStringUTFLength(env, addresses);
	const char *dns_str = (*env)->GetStringUTFChars(env, dns, 0);
	jsize dns_len = (*env)->GetStringUTFLength(env, dns);
	int ret = awgProbeStartPacket(
		fd,
		(struct go_string){.str = addresses_str, .n = addresses_len},
		(struct go_string){.str = dns_str, .n = dns_len},
		mtu);
	(*env)->ReleaseStringUTFChars(env, addresses, addresses_str);
	(*env)->ReleaseStringUTFChars(env, dns, dns_str);
	return ret;
}

JNIEXPORT void JNICALL Java_com_mehrnet_bamdad_NativeProbe_awgProbeStop(
    JNIEnv *env, jclass c, jint port)
{
	awgProbeStop(port);
}
