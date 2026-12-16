/* SPDX-License-Identifier: MIT
 *
 * Bamdad userspace WireGuard/AmneziaWG probe bridge. Appended to jni.c by
 * scripts/patch-amneziawg-probe.sh so it can reuse the existing go_string
 * helpers and stay inside the already-loaded libbamdad_awg_go.so.
 */

#include <pthread.h>
#include <stdbool.h>

extern int awgProbeStart(struct go_string settings, struct go_string addresses,
                         struct go_string dns, int mtu);
extern int awgProbeStartPacket(int fd, struct go_string addresses,
                               struct go_string dns, int mtu);
extern void awgProbeStop(int port);

static pthread_mutex_t bamdad_probe_jni_lock = PTHREAD_MUTEX_INITIALIZER;
static JavaVM *bamdad_probe_vm = NULL;
static jclass bamdad_probe_class = NULL;
static jmethodID bamdad_probe_method = NULL;

static void bamdad_probe_cache_jni(JNIEnv *env, jobject instance)
{
	jclass cls = (*env)->GetObjectClass(env, instance);
	if (!cls)
		return;
	pthread_mutex_lock(&bamdad_probe_jni_lock);
	if (!bamdad_probe_vm)
		(*env)->GetJavaVM(env, &bamdad_probe_vm);
	if (!bamdad_probe_class) {
		bamdad_probe_class = (*env)->NewGlobalRef(env, cls);
		if (bamdad_probe_class) {
			bamdad_probe_method = (*env)->GetStaticMethodID(
				env, bamdad_probe_class, "protectProbeSocket", "(I)Z");
			if ((*env)->ExceptionCheck(env)) {
				(*env)->ExceptionClear(env);
				bamdad_probe_method = NULL;
			}
		}
	}
	pthread_mutex_unlock(&bamdad_probe_jni_lock);
	(*env)->DeleteLocalRef(env, cls);
}

int bamdad_probe_protect_fd(int fd)
{
	pthread_mutex_lock(&bamdad_probe_jni_lock);
	JavaVM *vm = bamdad_probe_vm;
	jclass cls = bamdad_probe_class;
	jmethodID method = bamdad_probe_method;
	pthread_mutex_unlock(&bamdad_probe_jni_lock);
	if (!vm || !cls || !method)
		return 0;
	void *env_ptr = NULL;
	JNIEnv *env = NULL;
	jint attached = (*vm)->GetEnv(vm, &env_ptr, JNI_VERSION_1_6);
	bool did_attach = false;
	if (attached == JNI_EDETACHED) {
		if ((*vm)->AttachCurrentThread(vm, &env_ptr, NULL) != JNI_OK)
			return 0;
		did_attach = true;
	} else if (attached != JNI_OK) {
		return 0;
	}
	env = (JNIEnv *)env_ptr;
	if (!env)
		return 0;
	jboolean result = (*env)->CallStaticBooleanMethod(env, cls, method, (jint)fd);
	if ((*env)->ExceptionCheck(env)) {
		(*env)->ExceptionClear(env);
		result = JNI_FALSE;
	}
	if (did_attach)
		(*vm)->DetachCurrentThread(vm);
	return result == JNI_TRUE;
}

JNIEXPORT jint JNICALL Java_com_mehrnet_bamdad_NativeProbe_awgProbeStart(
    JNIEnv *env, jobject self, jstring settings, jstring addresses, jstring dns, jint mtu)
{
	bamdad_probe_cache_jni(env, self);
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
    JNIEnv *env, jobject self, jint fd, jstring addresses, jstring dns, jint mtu)
{
	bamdad_probe_cache_jni(env, self);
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
