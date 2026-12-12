// Bamdad desktop OpenVPN sidecar core.
//
// SPDX-License-Identifier: GPL-3.0-only
//
// This is a thin host around the official OpenVPN 3 Core Library
// (MPL-2.0), pinned at release/3.11.8 in the Android vendor tree.
// The protocol, TLS, crypto, tls-auth/tls-crypt, rekey and .ovpn parsing are
// upstream code. This file only supplies the desktop host integration:
//
//   * a TunBuilder that hands OpenVPN 3 a connected localhost UDP socket
//     instead of a kernel TUN device;
//   * a line protocol on stdout/stdin used by the Go netstack supervisor;
//   * credentials, events and logs.
//
// The peer end of the UDP socket is the gVisor netstack in `bamdad-ovpn`,
// which turns the decrypted IP packets into SOCKS5.

#include <atomic>
#include <chrono>
#include <csignal>
#include <cstdint>
#include <cstdio>
#include <cstdlib>
#include <cstring>
#include <fstream>
#include <iostream>
#include <mutex>
#include <sstream>
#include <string>
#include <thread>
#include <vector>

#ifdef _WIN32
#include <winsock2.h>
#include <windows.h>
#include <ws2tcpip.h>
#else
#include <arpa/inet.h>
#include <netinet/in.h>
#include <sys/socket.h>
#include <unistd.h>
#endif

#include <ovpncli.hpp>

#include <openvpn/client/dns_options.hpp>
#include <openvpn/common/version.hpp>
#include <openvpn/tun/builder/base.hpp>
#include <openvpn/tun/builder/rgwflags.hpp>

#ifdef _WIN32
#include <openvpn/log/logsimple.hpp>
#include "win_tun.hpp"
#endif

namespace {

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

std::atomic<OpenVPNClient *> g_client{nullptr};
std::atomic<bool> g_stopping{false};
int g_packet_port = 0;
int g_tun_fd = -1;
// kPacketHello must match coreHello in crates/bamdad-ovpn/main.go.
const char kPacketHello[] = "BAMDAD";

#ifdef _WIN32
// Windows kills a process on an access violation before it can log anything.
// This filter prints the faulting module and a small stack (module+offset) to
// stderr and to %TEMP%\bamdad-ovpn-crash.log, so a user report identifies the
// failing component without a debugger.
void describe_address(DWORD64 address, char *out, size_t length) {
    HMODULE module = nullptr;
    if (GetModuleHandleExW(GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS |
                               GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT,
                           reinterpret_cast<LPCWSTR>(static_cast<ULONG_PTR>(address)),
                           &module)) {
        wchar_t wide[MAX_PATH] = {};
        GetModuleFileNameW(module, wide, MAX_PATH);
        char narrow[MAX_PATH * 3] = {};
        WideCharToMultiByte(CP_UTF8, 0, wide, -1, narrow, sizeof(narrow), nullptr, nullptr);
        const DWORD64 base = reinterpret_cast<DWORD64>(module);
        std::snprintf(out, length, "%s+0x%llx", narrow,
                      static_cast<unsigned long long>(address - base));
    } else {
        std::snprintf(out, length, "0x%llx",
                      static_cast<unsigned long long>(address));
    }
}

LONG WINAPI crash_filter(EXCEPTION_POINTERS *info) {
    std::ostringstream text;
    text << "BAMDAD-CRASH code=0x" << std::hex
         << info->ExceptionRecord->ExceptionCode;
    char fault[1024] = {};
    describe_address(reinterpret_cast<DWORD64>(info->ExceptionRecord->ExceptionAddress),
                     fault, sizeof(fault));
    text << " fault=" << fault << "\n";

    void *frames[32] = {};
    const USHORT count = CaptureStackBackTrace(0, 32, frames, nullptr);
    for (USHORT index = 0; index < count; ++index) {
        char frame[1024] = {};
        describe_address(reinterpret_cast<DWORD64>(frames[index]), frame, sizeof(frame));
        text << "  #" << index << " " << frame << "\n";
    }

    const std::string report = text.str();
    // Persist first: a damaged heap can make even the stderr write fatal.
    char temp[MAX_PATH] = {};
    if (GetTempPathA(MAX_PATH, temp) > 0) {
        const std::string path = std::string(temp) + "bamdad-ovpn-crash.log";
        std::ofstream file(path, std::ios::app);
        if (file) {
            SYSTEMTIME now{};
            GetLocalTime(&now);
            file << "---- " << now.wYear << "-" << now.wMonth << "-" << now.wDay << " "
                 << now.wHour << ":" << now.wMinute << ":" << now.wSecond << " ----\n"
                 << report;
        }
    }
    std::cerr << report << std::flush;
    // Let Windows terminate the process as usual.
    return EXCEPTION_CONTINUE_SEARCH;
}
#endif

std::string json_escape(const std::string &text) {
    std::ostringstream out;
    for (char character : text) {
        switch (character) {
        case '"':
            out << "\\\"";
            break;
        case '\\':
            out << "\\\\";
            break;
        case '\n':
            out << "\\n";
            break;
        case '\r':
            out << "\\r";
            break;
        case '\t':
            out << "\\t";
            break;
        default:
            out << character;
        }
    }
    return out.str();
}

void emit_event(const std::string &name, const std::string &info, bool error, bool fatal) {
    std::cout << "EVENT {\"name\":\"" << json_escape(name) << "\",\"info\":\""
              << json_escape(info) << "\",\"error\":" << (error ? "true" : "false")
              << ",\"fatal\":" << (fatal ? "true" : "false") << "}" << std::endl;
}

// The core emits multi-line log records. Prefix every line so the supervisor
// and the app log view stay one record per line.
void emit_log(const std::string &text) {
    std::istringstream lines(text);
    std::string line;
    while (std::getline(lines, line)) {
        if (!line.empty() && line.back() == '\r') line.pop_back();
        std::cerr << "LOG " << line << std::endl;
    }
}

struct TunSettings {
    std::string session;
    int mtu = 0;
    std::vector<std::string> addresses;
    std::vector<std::string> routes;
    std::vector<std::string> exclude_routes;
    std::vector<std::string> dns;
};

std::string join(const std::vector<std::string> &items) {
    std::ostringstream out;
    for (size_t index = 0; index < items.size(); ++index) {
        if (index) out << ",";
        out << items[index];
    }
    return out.str();
}

std::string join_quoted(const std::vector<std::string> &items) {
    std::ostringstream out;
    for (size_t index = 0; index < items.size(); ++index) {
        if (index) out << ",";
        out << "\"" << json_escape(items[index]) << "\"";
    }
    return out.str();
}

class Client final : public OpenVPNClient {
  public:
    bool pause_on_connection_timeout() override { return false; }

    void event(const Event &event) override {
        emit_event(event.name, event.info, event.error, event.fatal);
    }

    void acc_event(const AppCustomControlMessageEvent &) override {}

    void log(const LogInfo &info) override { emit_log(info.text); }

    void external_pki_cert_request(ExternalPKICertRequest &) override {}
    void external_pki_sign_request(ExternalPKISignRequest &) override {}

    bool socket_protect(openvpn_io::detail::socket_type, std::string, bool) override {
        // The desktop tunnel helper bypasses the OpenVPN server address, so
        // the transport socket must stay on the physical route. There is no
        // per-socket VpnService.protect equivalent here.
        return true;
    }

    bool tun_builder_new() override {
        settings = TunSettings();
        return true;
    }

    bool tun_builder_set_layer(int layer) override {
        // The userspace netstack carries IP packets only. TAP profiles cannot
        // work through this bridge; reject them with a message the UI can show
        // instead of a generic "cannot acquire tun interface".
        if (layer == 2) {
            emit_event("TAP_UNSUPPORTED",
                       "Bamdad supports IP (layer 3) OpenVPN profiles only; "
                       "remove `dev tap` / `dev-type tap` from the profile",
                       true, true);
            return false;
        }
        return true;
    }

    bool tun_builder_set_remote_address(const std::string &, bool) override { return true; }

    bool tun_builder_add_address(const std::string &address, int prefix_length,
                                 const std::string &gateway, bool ipv6, bool net30) override {
        std::ostringstream out;
        out << "{\"addr\":\"" << json_escape(address) << "\",\"prefix\":" << prefix_length
            << ",\"gateway\":\"" << json_escape(gateway) << "\",\"ipv6\":"
            << (ipv6 ? "true" : "false") << ",\"net30\":" << (net30 ? "true" : "false")
            << "}";
        settings.addresses.push_back(out.str());
        return true;
    }

    bool tun_builder_set_route_metric_default(int) override { return true; }

    bool tun_builder_reroute_gw(bool ipv4, bool ipv6, unsigned int flags) override {
        if (flags & openvpn::RGWFlags::EmulateExcludeRoutes) {
            return true;
        }
        if (ipv4) {
            settings.routes.push_back(
                "{\"addr\":\"0.0.0.0\",\"prefix\":0,\"metric\":-1,\"ipv6\":false}");
        }
        if (ipv6) {
            settings.routes.push_back(
                "{\"addr\":\"::\",\"prefix\":0,\"metric\":-1,\"ipv6\":true}");
        }
        return true;
    }

    bool tun_builder_add_route(const std::string &address, int prefix_length, int metric,
                               bool ipv6) override {
        std::ostringstream out;
        out << "{\"addr\":\"" << json_escape(address) << "\",\"prefix\":" << prefix_length
            << ",\"metric\":" << metric << ",\"ipv6\":" << (ipv6 ? "true" : "false")
            << "}";
        settings.routes.push_back(out.str());
        return true;
    }

    bool tun_builder_exclude_route(const std::string &address, int prefix_length, int,
                                   bool ipv6) override {
        std::ostringstream out;
        out << "{\"addr\":\"" << json_escape(address) << "\",\"prefix\":" << prefix_length
            << ",\"ipv6\":" << (ipv6 ? "true" : "false") << "}";
        settings.exclude_routes.push_back(out.str());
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
        if (g_stopping.load()) return -1;
        std::ostringstream out;
        out << "{\"session\":\"" << json_escape(settings.session) << "\",\"mtu\":"
            << settings.mtu << ",\"addresses\":[" << join(settings.addresses)
            << "],\"routes\":[" << join(settings.routes) << "],\"exclude_routes\":["
            << join(settings.exclude_routes) << "],\"dns\":[" << join_quoted(settings.dns)
            << "]}";
        std::cout << "TUN " << out.str() << std::endl;

        // The Go supervisor creates the gVisor netstack from these addresses
        // and then acknowledges. Without this handshake the core would start
        // writing packets before the netstack exists.
        std::string acknowledgement;
        if (!std::getline(std::cin, acknowledgement) || acknowledgement != "TUN_OK") {
            emit_log("netstack did not acknowledge the tun settings");
            return -1;
        }

#ifdef _WIN32
        if (g_tun_fd >= 0) {
            emit_log("native tun fd is not supported on Windows yet");
            return -1;
        }
        // Windows has no POSIX packet fd. The official external-tun extension
        // point (win_tun.hpp) drives this Winsock socket instead, and Wintun
        // provides the OS-facing device in tunnel mode.
        SOCKET fd = ::socket(AF_INET, SOCK_DGRAM, IPPROTO_UDP);
        if (fd == INVALID_SOCKET) {
            emit_log("could not create the packet UDP socket");
            return -1;
        }
        int buffer_size = 4 * 1024 * 1024;
        ::setsockopt(fd, SOL_SOCKET, SO_RCVBUF,
                     reinterpret_cast<const char *>(&buffer_size), sizeof(buffer_size));
        ::setsockopt(fd, SOL_SOCKET, SO_SNDBUF,
                     reinterpret_cast<const char *>(&buffer_size), sizeof(buffer_size));
        sockaddr_in peer{};
        peer.sin_family = AF_INET;
        peer.sin_port = htons(static_cast<uint16_t>(g_packet_port));
        peer.sin_addr.s_addr = htonl(INADDR_LOOPBACK);
        if (::connect(fd, reinterpret_cast<sockaddr *>(&peer), sizeof(peer)) != 0) {
            emit_log("could not connect the packet UDP socket");
            ::closesocket(fd);
            return -1;
        }
        ::send(fd, kPacketHello, sizeof(kPacketHello) - 1, 0);
        bridge_socket_ = fd;
        return 0;
#else
        if (g_tun_fd >= 0) {
            // Native TUN: the privileged helper already owns the device and
            // routes; duplicate the descriptor so the core can close its copy
            // without destroying the helper's fd.
            const int native_fd = ::dup(g_tun_fd);
            if (native_fd < 0) {
                emit_log("could not duplicate the native tun fd");
                return -1;
            }
            return native_fd;
        }
        const int fd = ::socket(AF_INET, SOCK_DGRAM, 0);
        if (fd < 0) {
            emit_log("could not create the packet UDP socket");
            return -1;
        }
        int buffer_size = 4 * 1024 * 1024;
        ::setsockopt(fd, SOL_SOCKET, SO_RCVBUF, &buffer_size, sizeof(buffer_size));
        ::setsockopt(fd, SOL_SOCKET, SO_SNDBUF, &buffer_size, sizeof(buffer_size));

        sockaddr_in peer{};
        peer.sin_family = AF_INET;
        peer.sin_port = htons(static_cast<uint16_t>(g_packet_port));
        peer.sin_addr.s_addr = htonl(INADDR_LOOPBACK);
        if (::connect(fd, reinterpret_cast<sockaddr *>(&peer), sizeof(peer)) != 0) {
            emit_log("could not connect the packet UDP socket");
            ::close(fd);
            return -1;
        }
        // Announce the UDP peer so the netstack knows where to send the first
        // packet. Without this the core waits for traffic and the netstack
        // waits for the source address: a deadlock.
        ::send(fd, kPacketHello, sizeof(kPacketHello) - 1, 0);
        return fd;
#endif
    }

    bool tun_builder_persist() override { return false; }
    std::vector<std::string> tun_builder_get_local_networks(bool) override { return {}; }
    void tun_builder_establish_lite() override {}
    void tun_builder_teardown(bool) override {}

#ifdef _WIN32
    // The external-tun factory hands the core this class's captured settings
    // and bridge socket.
    openvpn::TunClientFactory *new_tun_factory(
        const openvpn::ExternalTun::Config &conf,
        const openvpn::OptionList &) override;
    SOCKET bridge_socket() const { return bridge_socket_; }
#endif

  private:
    TunSettings settings;
#ifdef _WIN32
    SOCKET bridge_socket_ = INVALID_SOCKET;
#endif
};

#ifdef _WIN32
openvpn::TunClientFactory *Client::new_tun_factory(
    const openvpn::ExternalTun::Config &conf,
    const openvpn::OptionList &) {
    return new openvpn::WinTunFactory(
        this, [this] { return bridge_socket(); }, conf);
}
#endif

void handle_signal(int) {
    g_stopping.store(true);
    if (OpenVPNClient *client = g_client.load()) {
        client->stop();
    }
}

std::string read_file(const std::string &path) {
    std::ifstream input(path, std::ios::binary);
    std::ostringstream buffer;
    buffer << input.rdbuf();
    return buffer.str();
}

} // namespace

int main(int argc, char **argv) {
#ifdef _WIN32
    SetUnhandledExceptionFilter(crash_filter);
    WSADATA wsa_data;
    if (WSAStartup(MAKEWORD(2, 2), &wsa_data) != 0) {
        std::cerr << "WSAStartup failed" << std::endl;
        return 2;
    }
#endif
    std::string config_path;
    std::string username;
    std::string password;
    std::string auth_response;
    std::string key_password;
    std::string auth_file;
    std::string auth_retry;
    std::string gui_version = "Bamdad";

    for (int index = 1; index < argc; ++index) {
        const std::string arg = argv[index];
        auto value = [&](const char *name) -> std::string {
            if (index + 1 >= argc) {
                std::cerr << "missing value for " << name << std::endl;
                std::exit(2);
            }
            return argv[++index];
        };
        if (arg == "--config") {
            config_path = value("--config");
        } else if (arg == "--auth-user") {
            username = value("--auth-user");
        } else if (arg == "--auth-pass") {
            password = value("--auth-pass");
        } else if (arg == "--auth-response") {
            auth_response = value("--auth-response");
        } else if (arg == "--auth-file") {
            auth_file = value("--auth-file");
        } else if (arg == "--auth-retry") {
            auth_retry = value("--auth-retry");
        } else if (arg == "--key-pass") {
            key_password = value("--key-pass");
        } else if (arg == "--packet-port") {
            g_packet_port = std::atoi(value("--packet-port").c_str());
        } else if (arg == "--tun-fd") {
            g_tun_fd = std::atoi(value("--tun-fd").c_str());
        } else if (arg == "--gui-version") {
            gui_version = value("--gui-version");
        } else if (arg == "--version") {
            std::cout << OPENVPN_VERSION << std::endl;
            return 0;
        } else {
            std::cerr << "unknown argument: " << arg << std::endl;
            return 2;
        }
    }

    if (config_path.empty()) {
        std::cerr << "usage: bamdad-ovpn-core --config <path> --packet-port <port>"
                  << std::endl;
        return 2;
    }
    if ((g_packet_port <= 0 || g_packet_port > 65535) && g_tun_fd < 0) {
        std::cerr << "invalid --packet-port (or pass --tun-fd)" << std::endl;
        return 2;
    }

    std::string profile = read_file(config_path);
    if (profile.empty()) {
        emit_event("PROFILE_ERROR", "could not read the OpenVPN profile", true, true);
        return 2;
    }

    if (!auth_retry.empty()) {
        if (auth_retry != "none" && auth_retry != "nointeract" &&
            auth_retry != "interact") {
            emit_event("BAD_ARGUMENT", "auth-retry must be none, nointeract, or interact",
                       true, true);
            return 2;
        }
        const bool has_directive =
            profile.find("auth-retry ") != std::string::npos ||
            profile.find("auth-retry\t") != std::string::npos;
        if (!has_directive) {
            profile += "\nauth-retry ";
            profile += auth_retry;
            profile += "\n";
        }
    }

    // Prefer a mode-0600 credentials file over argv so passwords do not show
    // up in process listings. The file holds username, password, and an
    // optional static-challenge response, one per line.
    if (username.empty() && password.empty() && !auth_file.empty()) {
        std::istringstream lines(read_file(auth_file));
        std::string line;
        std::vector<std::string> values;
        while (std::getline(lines, line)) {
            if (!line.empty() && line.back() == '\r') line.pop_back();
            values.push_back(line);
        }
        if (values.size() >= 2) {
            username = values[0];
            password = values[1];
            if (values.size() >= 3 && auth_response.empty()) {
                auth_response = values[2];
            }
        }
    }

    Client client;
    g_client.store(&client);

    Config config;
    config.content = profile;
    config.guiVersion = gui_version;
    // A fresh TLS handshake on reconnect is slower but avoids the
    // session-token/aead-epoch failure seen with some servers.
    config.autologinSessions = false;
    config.compressionMode = "asym";
    config.enableLegacyAlgorithms = true;
    config.enableNonPreferredDCAlgorithms = true;
    config.allowLocalLanAccess = false;
    config.privateKeyPassword = key_password;

    EvalConfig evaluation = client.eval_config(config);
    if (evaluation.error) {
        emit_event("EVAL_ERROR", evaluation.message, true, true);
        g_client.store(nullptr);
        return 2;
    }

    // Static challenge/response (for example a second factor appended to the
    // password). Surface the prompt so the UI can ask for it, and pass the
    // response through when the caller supplied one.
    if (!evaluation.staticChallenge.empty()) {
        emit_event("STATIC_CHALLENGE", evaluation.staticChallenge,
                   false, false);
    }

    if (!username.empty() || !password.empty() || !auth_response.empty()) {
        ProvideCreds credentials;
        credentials.username = username;
        credentials.password = password;
        credentials.response = auth_response;
        Status status = client.provide_creds(credentials);
        if (status.error) {
            emit_event("CREDENTIALS_REJECTED", status.message, true, true);
            g_client.store(nullptr);
            return 2;
        }
    }

    std::signal(SIGINT, handle_signal);
    std::signal(SIGTERM, handle_signal);

    // The native TUN counters are collected from the interface (or a future
    // safe stats path); polling tun_stats() from another thread while the data
    // channel runs is not safe enough to keep in the hot path.
    Status status = client.connect();
    emit_event("EXIT", status.message, status.error, false);
    g_client.store(nullptr);
    return status.error ? 1 : 0;
}
