// JNI bridge between Bamdad's OpenVpnService and the OpenVPN 3 core.
//
// SPDX-License-Identifier: GPL-3.0-only
//
// Uses the OpenVPN 3 Core Library (MPL-2.0), pinned at release/3.11.8.

#include "native_bridge.hpp"

#include <atomic>
#include <chrono>
#include <condition_variable>
#include <cstdint>
#include <mutex>
#include <sstream>
#include <string>
#include <sys/socket.h>
#include <thread>
#include <unistd.h>
#include <vector>

#include <ovpncli.hpp>

#include <openvpn/client/dns_options.hpp>
#include <openvpn/common/version.hpp>
#include <openvpn/tun/builder/base.hpp>
#include <openvpn/tun/builder/rgwflags.hpp>

namespace bamdad {
namespace ovpn3 {

using openvpn::ClientAPI::AppCustomControlMessageEvent;
using openvpn::ClientAPI::Config;
using openvpn::ClientAPI::EvalConfig;
using openvpn::ClientAPI::Event;
using openvpn::ClientAPI::ExternalPKICertRequest;
using openvpn::ClientAPI::ExternalPKISignRequest;
using openvpn::ClientAPI::LogInfo;
using openvpn::ClientAPI::OpenVPNClient;
using openvpn::ClientAPI::ProvideCreds;
using openvpn::ClientAPI::Status;
using openvpn::TunBuilderBase;

static JavaVM *g_vm = nullptr;
static jobject g_service = nullptr;
static jclass g_service_class = nullptr;
static jmethodID g_mid_establish_tun = nullptr;
static jmethodID g_mid_establish_probe_tun = nullptr;
static jmethodID g_mid_protect = nullptr;
static jmethodID g_mid_teardown = nullptr;
static jmethodID g_mid_event = nullptr;
static jmethodID g_mid_log = nullptr;
static std::atomic<bool> g_stop{false};
static std::thread g_thread;
static std::mutex g_thread_mutex;
/// Bumped for every session/stop/detach. A callback from a previous core can
/// arrive after the next VpnService attached (the JNI target is
/// process-global); it must not touch the new service's tun or state.
static std::atomic<std::uint64_t> g_generation{0};
static std::mutex g_done_mutex;
static std::condition_variable g_done_cv;
static bool g_running = false;

// ---------------------------------------------------------------------------
// JNI helpers
// ---------------------------------------------------------------------------
//
// All class and method lookups happen in set_vm_and_service(), on the Java
// thread that owns the service. Calling FindClass() from the OpenVPN worker
// thread would use the boot class loader, fail for app classes, and leave a
// pending ClassNotFoundException that makes the next JNI call abort the
// process.

static JNIEnv *attach() {
  JNIEnv *env = nullptr;
  if (!g_vm) return nullptr;
  if (g_vm->GetEnv(reinterpret_cast<void **>(&env), JNI_VERSION_1_6) == JNI_OK) {
    return env;
  }
  if (g_vm->AttachCurrentThread(&env, nullptr) != JNI_OK) {
    return nullptr;
  }
  return env;
}

static void clear_exception(JNIEnv *env) {
  if (env->ExceptionCheck()) {
    env->ExceptionClear();
  }
}

// OpenVPN log/event text can contain arbitrary bytes. The JNI string helpers
// require modified UTF-8, so keep only printable ASCII and cap the length.
static std::string jni_safe(const std::string &text, size_t limit = 1500) {
  std::string out;
  out.reserve(text.size() < limit ? text.size() : limit);
  for (unsigned char c : text) {
    if (out.size() >= limit) break;
    if (c == '\n' || c == '\t' || (c >= 0x20 && c <= 0x7e)) {
      out.push_back(static_cast<char>(c));
    } else {
      out.push_back('?');
    }
  }
  return out;
}

static int call_int_string(JNIEnv *env, jmethodID mid, const std::string &value) {
  if (!g_service || !mid) return -1;
  std::string safe = jni_safe(value, 32768);
  jstring jvalue = env->NewStringUTF(safe.c_str());
  if (!jvalue) {
    clear_exception(env);
    return -1;
  }
  jint result = env->CallIntMethod(g_service, mid, jvalue);
  env->DeleteLocalRef(jvalue);
  clear_exception(env);
  return result;
}

static int call_int_string_int(JNIEnv *env, jmethodID mid, const std::string &value,
                               int arg) {
  if (!g_service || !mid) return -1;
  std::string safe = jni_safe(value, 32768);
  jstring jvalue = env->NewStringUTF(safe.c_str());
  if (!jvalue) {
    clear_exception(env);
    return -1;
  }
  jint result = env->CallIntMethod(g_service, mid, jvalue, static_cast<jint>(arg));
  env->DeleteLocalRef(jvalue);
  clear_exception(env);
  return result;
}

static void call_void_string(JNIEnv *env, jmethodID mid, const std::string &value) {
  if (!g_service || !mid) return;
  std::string safe = jni_safe(value);
  jstring jvalue = env->NewStringUTF(safe.c_str());
  if (!jvalue) {
    clear_exception(env);
    return;
  }
  env->CallVoidMethod(g_service, mid, jvalue);
  env->DeleteLocalRef(jvalue);
  clear_exception(env);
}

static void call_void_bool(JNIEnv *env, jmethodID mid, bool value) {
  if (!g_service || !mid) return;
  env->CallVoidMethod(g_service, mid, value ? JNI_TRUE : JNI_FALSE);
  clear_exception(env);
}

static std::string json_escape(const std::string &s) {
  std::ostringstream os;
  for (char c : s) {
    switch (c) {
      case '"': os << "\\\""; break;
      case '\\': os << "\\\\"; break;
      case '\n': os << "\\n"; break;
      case '\r': os << "\\r"; break;
      case '\t': os << "\\t"; break;
      default: os << c;
    }
  }
  return os.str();
}

// ---------------------------------------------------------------------------
// TunBuilder accumulation
// ---------------------------------------------------------------------------

struct TunSettings {
  std::string session;
  int mtu = 0;
  std::vector<std::string> addresses;
  std::vector<std::string> routes;
  std::vector<std::string> exclude_routes;
  std::vector<std::string> dns;
};

// ---------------------------------------------------------------------------
// Client
// ---------------------------------------------------------------------------

class Client;

static std::atomic<Client *> g_client{nullptr};

class Client final : public OpenVPNClient {
 public:
  Client(std::uint64_t generation, bool probe)
      : generation(generation), probe(probe) {}

  TunSettings settings;
  const bool probe;

  bool current() const {
    return generation == g_generation.load(std::memory_order_acquire);
  }

  bool pause_on_connection_timeout() override { return false; }

  void event(const Event &ev) override {
    if (!current()) return;
    std::ostringstream os;
    os << "{\"error\":" << (ev.error ? "true" : "false")
       << ",\"fatal\":" << (ev.fatal ? "true" : "false")
       << ",\"name\":\"" << json_escape(ev.name) << "\""
       << ",\"info\":\"" << json_escape(ev.info) << "\"}";
    JNIEnv *env = attach();
    if (env) call_void_string(env, g_mid_event, os.str());
  }

  void acc_event(const AppCustomControlMessageEvent &) override {}

  void log(const LogInfo &info) override {
    if (!current()) return;
    JNIEnv *env = attach();
    if (env) call_void_string(env, g_mid_log, info.text);
  }

  void external_pki_cert_request(ExternalPKICertRequest &) override {}
  void external_pki_sign_request(ExternalPKISignRequest &) override {}

  bool socket_protect(openvpn_io::detail::socket_type socket, std::string, bool) override {
    if (!current()) return false;
    // A probe runs outside any Bamdad VpnService. Bind its transport socket
    // to the physical network when possible, then continue: a missing binding
    // must not fail an otherwise direct probe.
    if (probe) {
      JNIEnv *env = attach();
      if (env && g_service && g_mid_protect) {
        env->CallBooleanMethod(g_service, g_mid_protect, static_cast<jint>(socket));
        clear_exception(env);
      }
      return true;
    }
    JNIEnv *env = attach();
    if (!env || !g_service || !g_mid_protect) return false;
    const jboolean protected_socket =
        env->CallBooleanMethod(g_service, g_mid_protect, static_cast<jint>(socket));
    clear_exception(env);
    if (protected_socket != JNI_TRUE) {
      // Without protection the transport would be routed into its own tun
      // once the redirect-gateway routes are installed.
      call_void_string(env, g_mid_log,
                       "VpnService.protect failed for a transport socket");
      return false;
    }
    return true;
  }

  // TunBuilderBase overrides.
  bool tun_builder_new() override {
    settings = TunSettings();
    return true;
  }

  bool tun_builder_set_layer(int layer) override {
    // The userspace netstack carries IP packets; TAP/Ethernet configs cannot
    // be probed this way.
    return !(probe && layer == 2);
  }

  bool tun_builder_set_remote_address(const std::string &, bool) override { return true; }

  bool tun_builder_add_address(const std::string &address, int prefix_length,
                               const std::string &gateway, bool ipv6, bool net30) override {
    std::ostringstream os;
    os << "{\"addr\":\"" << json_escape(address) << "\",\"prefix\":" << prefix_length
       << ",\"gateway\":\"" << json_escape(gateway) << "\",\"ipv6\":"
       << (ipv6 ? "true" : "false") << ",\"net30\":" << (net30 ? "true" : "false") << "}";
    settings.addresses.push_back(os.str());
    return true;
  }

  bool tun_builder_set_route_metric_default(int) override { return true; }

  bool tun_builder_reroute_gw(bool ipv4, bool ipv6, unsigned int flags) override {
    // When the core emulates excluded routes it has already emitted the
    // concrete include routes through tun_builder_add_route(); adding a
    // default route here would defeat the exclusions.
    if (flags & openvpn::RGWFlags::EmulateExcludeRoutes) {
      return true;
    }
    if (ipv4) {
      settings.routes.push_back(
          "{\"addr\":\"0.0.0.0\",\"prefix\":0,\"metric\":-1,\"ipv6\":false}");
    }
    if (ipv6) {
      settings.routes.push_back("{\"addr\":\"::\",\"prefix\":0,\"metric\":-1,\"ipv6\":true}");
    }
    return true;
  }

  bool tun_builder_add_route(const std::string &address, int prefix_length, int metric,
                             bool ipv6) override {
    std::ostringstream os;
    os << "{\"addr\":\"" << json_escape(address) << "\",\"prefix\":" << prefix_length
       << ",\"metric\":" << metric << ",\"ipv6\":" << (ipv6 ? "true" : "false") << "}";
    settings.routes.push_back(os.str());
    return true;
  }

  bool tun_builder_exclude_route(const std::string &address, int prefix_length, int,
                                 bool ipv6) override {
    std::ostringstream os;
    os << "{\"addr\":\"" << json_escape(address) << "\",\"prefix\":" << prefix_length
       << ",\"ipv6\":" << (ipv6 ? "true" : "false") << "}";
    settings.exclude_routes.push_back(os.str());
    return true;
  }

  bool tun_builder_set_dns_options(const openvpn::DnsOptions &dns) override {
    for (const auto &entry : dns.servers) {
      for (const auto &address : entry.second.addresses) {
        if (address.port == 0) {
          settings.dns.push_back(address.address);
        }
      }
    }
    return true;
  }

  bool tun_builder_set_mtu(int mtu) override {
    settings.mtu = mtu;
    return true;
  }

  bool tun_builder_set_session_name(const std::string &name) override {
    settings.session = name;
    return true;
  }

  bool tun_builder_add_proxy_bypass(const std::string &) override { return true; }
  bool tun_builder_set_proxy_auto_config_url(const std::string &) override { return true; }
  bool tun_builder_set_proxy_http(const std::string &, int) override { return true; }
  bool tun_builder_set_proxy_https(const std::string &, int) override { return true; }
  bool tun_builder_add_wins_server(const std::string &) override { return false; }
  bool tun_builder_set_allow_family(int, bool) override { return true; }
  bool tun_builder_set_allow_local_dns(bool) override { return true; }

  int tun_builder_establish() override {
    if (!current()) return -1;
    std::ostringstream os;
    os << "{\"session\":\"" << json_escape(settings.session) << "\",\"mtu\":" << settings.mtu
       << ",\"addresses\":[" << join(settings.addresses) << "],\"routes\":["
       << join(settings.routes) << "],\"exclude_routes\":[" << join(settings.exclude_routes)
       << "],\"dns\":[" << join_strings(settings.dns) << "]}";
    JNIEnv *env = attach();
    if (!env) return -1;
    if (probe) {
      // Give OpenVPN 3 one end of a packet socketpair and hand the other end
      // to the Go netstack. No VpnService slot is involved.
      int fds[2] = {-1, -1};
      if (socketpair(AF_UNIX, SOCK_SEQPACKET, 0, fds) != 0) return -1;
      if (g_mid_establish_probe_tun == nullptr) {
        close(fds[0]);
        close(fds[1]);
        return -1;
      }
      const int result =
          call_int_string_int(env, g_mid_establish_probe_tun, os.str(), fds[1]);
      if (result < 0) {
        // The Java/Go side owns fds[1] and closes it on every failure path.
        close(fds[0]);
        return -1;
      }
      return fds[0];
    }
    return call_int_string(env, g_mid_establish_tun, os.str());
  }

  bool tun_builder_persist() override { return false; }
  std::vector<std::string> tun_builder_get_local_networks(bool) override { return {}; }
  void tun_builder_establish_lite() override {}

  void tun_builder_teardown(bool disconnect) override {
    if (!current()) return;
    // The probe bridge closes its netstack from the Rust guard; the socketpair
    // peer already sees EOF when OpenVPN 3 releases the tun descriptor.
    if (probe) return;
    JNIEnv *env = attach();
    if (env) call_void_bool(env, g_mid_teardown, disconnect);
  }

 private:
  const std::uint64_t generation;

  static std::string join(const std::vector<std::string> &items) {
    std::ostringstream os;
    for (size_t i = 0; i < items.size(); ++i) {
      if (i) os << ",";
      os << items[i];
    }
    return os.str();
  }

  static std::string join_strings(const std::vector<std::string> &items) {
    std::ostringstream os;
    for (size_t i = 0; i < items.size(); ++i) {
      if (i) os << ",";
      os << "\"" << json_escape(items[i]) << "\"";
    }
    return os.str();
  }
};

// ---------------------------------------------------------------------------
// Session
// ---------------------------------------------------------------------------

static void emit_fatal(std::uint64_t generation, const std::string &name,
                       const std::string &info) {
  if (generation != g_generation.load(std::memory_order_acquire)) return;
  JNIEnv *env = attach();
  if (!env) return;
  std::ostringstream os;
  os << "{\"error\":true,\"fatal\":true,\"name\":\"" << json_escape(name)
     << "\",\"info\":\"" << json_escape(info) << "\"}";
  call_void_string(env, g_mid_event, os.str());
}

static void run_connect(const std::string &profile, const std::string &username,
                        const std::string &password, const std::string &private_key_password,
                        const std::string &gui_version, std::uint64_t generation,
                        bool probe) {
  Client client(generation, probe);
  g_client.store(&client);

  Config config;
  config.content = profile;
  config.guiVersion = gui_version.empty() ? "Bamdad" : gui_version;
  // Session-token reuse across a transport restart is what produced the
  // "TLS Keying material export error" followed by TCP_SIZE_ERROR on some
  // servers. A full TLS handshake on reconnect is slower but reliable.
  config.autologinSessions = false;
  config.compressionMode = "asym";
  config.enableLegacyAlgorithms = true;
  config.enableNonPreferredDCAlgorithms = true;
  config.allowLocalLanAccess = false;
#ifdef OPENVPN_PLATFORM_ANDROID
  config.enableRouteEmulation = true;
#endif
  config.privateKeyPassword = private_key_password;

  if (!g_stop.load()) {
    EvalConfig eval = client.eval_config(config);
    if (eval.error) {
      emit_fatal(generation, "EVAL_ERROR", eval.message);
      g_client.store(nullptr);
      return;
    }

    // Empty credentials must not override an inline <auth-user-pass> block in
    // the profile; only call provide_creds when the user actually supplied
    // something.
    if (!username.empty() || !password.empty()) {
      ProvideCreds creds;
      creds.username = username;
      creds.password = password;

      Status status = client.provide_creds(creds);
      if (status.error) {
        emit_fatal(generation, "CREDENTIALS_REJECTED", status.message);
        g_client.store(nullptr);
        return;
      }
    }

    if (!g_stop.load()) {
      client.connect();
    }
  }

  g_client.store(nullptr);
}

void connect(const std::string &profile, const std::string &username,
             const std::string &password, const std::string &private_key_password,
             const std::string &gui_version, bool probe) {
  std::lock_guard<std::mutex> lock(g_thread_mutex);
  // Bump the generation before joining the old worker so stale callbacks are
  // already invalid while we wait for it to unwind.
  const std::uint64_t generation =
      g_generation.fetch_add(1, std::memory_order_acq_rel) + 1;
  if (g_thread.joinable()) {
    // Never join a live client without stopping it: a connected session would
    // make this call block forever and keep the old core alive next to the new
    // one.
    g_stop.store(true);
    if (Client *old = g_client.load()) old->stop();
    g_thread.join();
  }
  g_stop.store(false);
  {
    std::lock_guard<std::mutex> done(g_done_mutex);
    g_running = true;
  }
  g_thread = std::thread([profile, username, password, private_key_password, gui_version,
                          generation, probe]() {
    run_connect(profile, username, password, private_key_password, gui_version, generation,
                probe);
    {
      std::lock_guard<std::mutex> done(g_done_mutex);
      g_running = false;
    }
    g_done_cv.notify_all();
    // The worker thread attached itself to the JVM via callbacks; detach so
    // the JVM does not keep the (now dead) native thread registered.
    if (g_vm) g_vm->DetachCurrentThread();
  });
}

void stop() {
  g_generation.fetch_add(1, std::memory_order_acq_rel);
  g_stop.store(true);
  Client *client = g_client.load();
  if (client) {
    client->stop();
  }
}

/// Invalidates the session bound to a destroyed VpnService. Late events or a
/// stale tun request from the old core are then dropped instead of landing on
/// the next service.
void detach() {
  g_generation.fetch_add(1, std::memory_order_acq_rel);
  g_stop.store(true);
  if (Client *client = g_client.load()) client->stop();
}

/// Stops the session and waits (bounded) for the worker to release the tun.
/// Without this the detached tun fd could outlive the VpnService, keeping the
/// Android VPN "connected" with no service or notification.
void shutdown() {
  g_generation.fetch_add(1, std::memory_order_acq_rel);
  g_stop.store(true);
  if (Client *client = g_client.load()) client->stop();

  std::unique_lock<std::mutex> lock(g_thread_mutex);
  if (!g_thread.joinable()) return;
  {
    std::unique_lock<std::mutex> done(g_done_mutex);
    g_done_cv.wait_for(done, std::chrono::seconds(3), [] { return !g_running; });
  }
  if (g_running) {
    // The core is wedged; leave it detached rather than blocking the caller
    // (and possibly the UI) forever. Its tun will close when it unwinds.
    g_thread.detach();
  } else {
    g_thread.join();
  }
}

std::string stats() {
  Client *client = g_client.load();
  if (!client) return "{\"in\":0,\"out\":0}";
  const openvpn::ClientAPI::InterfaceStats stats = client->tun_stats();
  std::ostringstream os;
  os << "{\"in\":" << stats.bytesIn << ",\"out\":" << stats.bytesOut << "}";
  return os.str();
}

std::string eval(const std::string &profile) {
  Client client(g_generation.load(std::memory_order_acquire), false);
  Config config;
  config.content = profile;
  config.guiVersion = "Bamdad";
  config.compressionMode = "asym";
  config.enableLegacyAlgorithms = true;
  config.enableNonPreferredDCAlgorithms = true;
  EvalConfig result = client.eval_config(config);
  std::ostringstream os;
  os << "{\"error\":" << (result.error ? "true" : "false")
     << ",\"message\":\"" << json_escape(result.message) << "\""
     << ",\"autologin\":" << (result.autologin ? "true" : "false")
     << ",\"externalPki\":" << (result.externalPki ? "true" : "false")
     << ",\"remoteHost\":\"" << json_escape(result.remoteHost) << "\""
     << ",\"remotePort\":\"" << json_escape(result.remotePort) << "\""
     << ",\"remoteProto\":\"" << json_escape(result.remoteProto) << "\"}";
  return os.str();
}

void set_vm_and_service(JavaVM *vm, jobject service) {
  g_vm = vm;
  if (!vm || !service) return;
  // A new live service or probe invalidates callbacks from any previous core
  // before the JNI target changes.
  g_generation.fetch_add(1, std::memory_order_acq_rel);

  JNIEnv *env = nullptr;
  if (vm->GetEnv(reinterpret_cast<void **>(&env), JNI_VERSION_1_6) != JNI_OK) return;

  if (g_service) {
    env->DeleteGlobalRef(g_service);
    g_service = nullptr;
  }
  if (g_service_class) {
    env->DeleteGlobalRef(g_service_class);
    g_service_class = nullptr;
  }

  g_service = env->NewGlobalRef(service);
  jclass local_class = env->GetObjectClass(service);
  if (!local_class) {
    clear_exception(env);
    return;
  }
  g_service_class = static_cast<jclass>(env->NewGlobalRef(local_class));
  env->DeleteLocalRef(local_class);
  if (!g_service_class) return;

  auto method = [&](const char *name, const char *signature) -> jmethodID {
    jmethodID id = env->GetMethodID(g_service_class, name, signature);
    if (env->ExceptionCheck()) env->ExceptionClear();
    return id;
  };
  g_mid_establish_tun = method("establishTun", "(Ljava/lang/String;)I");
  g_mid_establish_probe_tun =
      method("establishProbeTun", "(Ljava/lang/String;I)I");
  g_mid_protect = method("protect", "(I)Z");
  g_mid_teardown = method("teardown", "(Z)V");
  g_mid_event = method("onEvent", "(Ljava/lang/String;)V");
  g_mid_log = method("onLog", "(Ljava/lang/String;)V");
}

} // namespace ovpn3
} // namespace bamdad

// ---------------------------------------------------------------------------
// JNI exports
// ---------------------------------------------------------------------------

extern "C" {

JNIEXPORT jint JNICALL JNI_OnLoad(JavaVM *vm, void *) {
  bamdad::ovpn3::set_vm_and_service(vm, nullptr);
  return JNI_VERSION_1_6;
}

JNIEXPORT void JNICALL Java_com_mehrnet_bamdad_OpenVpnNative_nativeAttach(
    JNIEnv *env, jclass, jobject service) {
  JavaVM *vm = nullptr;
  env->GetJavaVM(&vm);
  bamdad::ovpn3::set_vm_and_service(vm, service);
}

JNIEXPORT void JNICALL Java_com_mehrnet_bamdad_OpenVpnNative_nativeConnect(
    JNIEnv *env, jclass, jstring profile, jstring username, jstring password,
    jstring keyPassword, jstring guiVersion) {
  const char *p = profile ? env->GetStringUTFChars(profile, nullptr) : nullptr;
  const char *u = username ? env->GetStringUTFChars(username, nullptr) : nullptr;
  const char *pw = password ? env->GetStringUTFChars(password, nullptr) : nullptr;
  const char *k = keyPassword ? env->GetStringUTFChars(keyPassword, nullptr) : nullptr;
  const char *v = guiVersion ? env->GetStringUTFChars(guiVersion, nullptr) : nullptr;
  bamdad::ovpn3::connect(p ? p : "", u ? u : "", pw ? pw : "", k ? k : "",
                         v ? v : "", false);
  if (p) env->ReleaseStringUTFChars(profile, p);
  if (u) env->ReleaseStringUTFChars(username, u);
  if (pw) env->ReleaseStringUTFChars(password, pw);
  if (k) env->ReleaseStringUTFChars(keyPassword, k);
  if (v) env->ReleaseStringUTFChars(guiVersion, v);
}

JNIEXPORT void JNICALL Java_com_mehrnet_bamdad_OpenVpnNative_nativeProbeConnect(
    JNIEnv *env, jclass, jstring profile, jstring username, jstring password,
    jstring keyPassword, jstring guiVersion) {
  const char *p = profile ? env->GetStringUTFChars(profile, nullptr) : nullptr;
  const char *u = username ? env->GetStringUTFChars(username, nullptr) : nullptr;
  const char *pw = password ? env->GetStringUTFChars(password, nullptr) : nullptr;
  const char *k = keyPassword ? env->GetStringUTFChars(keyPassword, nullptr) : nullptr;
  const char *v = guiVersion ? env->GetStringUTFChars(guiVersion, nullptr) : nullptr;
  bamdad::ovpn3::connect(p ? p : "", u ? u : "", pw ? pw : "", k ? k : "",
                         v ? v : "", true);
  if (p) env->ReleaseStringUTFChars(profile, p);
  if (u) env->ReleaseStringUTFChars(username, u);
  if (pw) env->ReleaseStringUTFChars(password, pw);
  if (k) env->ReleaseStringUTFChars(keyPassword, k);
  if (v) env->ReleaseStringUTFChars(guiVersion, v);
}

JNIEXPORT void JNICALL Java_com_mehrnet_bamdad_OpenVpnNative_nativeStop(JNIEnv *, jclass) {
  bamdad::ovpn3::stop();
}

JNIEXPORT void JNICALL Java_com_mehrnet_bamdad_OpenVpnNative_nativeDetach(JNIEnv *, jclass) {
  bamdad::ovpn3::detach();
}

JNIEXPORT void JNICALL Java_com_mehrnet_bamdad_OpenVpnNative_nativeShutdown(JNIEnv *, jclass) {
  bamdad::ovpn3::shutdown();
}

JNIEXPORT jstring JNICALL Java_com_mehrnet_bamdad_OpenVpnNative_nativeStats(JNIEnv *env,
                                                                            jclass) {
  return env->NewStringUTF(bamdad::ovpn3::stats().c_str());
}

JNIEXPORT jstring JNICALL Java_com_mehrnet_bamdad_OpenVpnNative_nativeVersion(JNIEnv *env,
                                                                              jclass) {
  return env->NewStringUTF(OPENVPN_VERSION);
}

JNIEXPORT jstring JNICALL Java_com_mehrnet_bamdad_OpenVpnNative_nativeEval(JNIEnv *env, jclass,
                                                                           jstring profile) {
  const char *p = profile ? env->GetStringUTFChars(profile, nullptr) : nullptr;
  std::string result = bamdad::ovpn3::eval(p ? p : "");
  if (p) env->ReleaseStringUTFChars(profile, p);
  return env->NewStringUTF(result.c_str());
}

} // extern "C"
