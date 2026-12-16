cmake_minimum_required(VERSION 3.22)
project(bamdad_openvpn3 CXX)

set(CMAKE_CXX_STANDARD 17)
set(CMAKE_CXX_STANDARD_REQUIRED ON)
set(CMAKE_CXX_EXTENSIONS OFF)

# Root of the vendored OpenVPN 3 Core Library (MPL-2.0).
set(OPENVPN3_SOURCE "${CMAKE_CURRENT_SOURCE_DIR}/../../../../vendor/openvpn3"
    CACHE PATH "OpenVPN 3 core source tree")

if(NOT EXISTS "${OPENVPN3_SOURCE}/client/ovpncli.cpp")
  message(FATAL_ERROR
    "OpenVPN 3 sources missing at ${OPENVPN3_SOURCE}. "
    "Run: git submodule update --init --recursive")
endif()

# --- Pinned OpenVPN 3 patches ------------------------------------------------
# The library advertises data-v3/aead-epoch support unconditionally, but its
# mbedTLS backend cannot export TLS keying material
# (openvpn/mbedtls/ssl/sslctx.hpp: export_keying_material returns false). When
# the server selects aead-epoch, the first rekey throws
# "TLS Keying material export error" and the TCP stream loses framing
# (TCP_SIZE_ERROR). Advertise the capability only when the SSL backend can
# actually provide the exporter, and ignore the server flag otherwise.
set(O3_BUILDER_CLIENT "${OPENVPN3_SOURCE}/openvpn/tun/builder/client.hpp")
file(READ "${O3_BUILDER_CLIENT}" _o3_builder_client)
if(_o3_builder_client MATCHES "mbedTLS has no key exporter")
  message(STATUS "OpenVPN 3 tun builder already patched")
else()
  string(REPLACE
    "bool supports_epoch_data() override\n    {\n        return true;\n    }"
    "bool supports_epoch_data() override\n    {\n        return false; /* mbedTLS has no key exporter */\n    }"
    _o3_builder_client_patched "${_o3_builder_client}")
  if(_o3_builder_client_patched STREQUAL _o3_builder_client)
    message(FATAL_ERROR "OpenVPN 3 tun builder patch did not apply; refresh the pinned patch")
  endif()
  file(WRITE "${O3_BUILDER_CLIENT}" "${_o3_builder_client_patched}")
  message(STATUS "Patched OpenVPN 3 tun builder: epoch data disabled")
endif()

set(O3_PROTO "${OPENVPN3_SOURCE}/openvpn/ssl/proto.hpp")
file(READ "${O3_PROTO}" _o3_proto)
if(_o3_proto MATCHES "support_key_material_export\\(\\)\\) enable_dynamic_tls_crypt")
  message(STATUS "OpenVPN 3 protocol already patched")
else()
string(REPLACE
  "dc.set_use_epoch_keys(true);"
  "dc.set_use_epoch_keys(SSLLib::SSLAPI::support_key_material_export());"
  _o3_proto_patched "${_o3_proto}")
string(REPLACE
  "if (CryptoAlgs::lookup(\"SHA256\") != CryptoAlgs::NONE && CryptoAlgs::lookup(\"AES-256-CTR\") != CryptoAlgs::NONE)"
  "if (SSLLib::SSLAPI::support_key_material_export() && CryptoAlgs::lookup(\"SHA256\") != CryptoAlgs::NONE && CryptoAlgs::lookup(\"AES-256-CTR\") != CryptoAlgs::NONE)"
  _o3_proto_patched2 "${_o3_proto_patched}")
string(REPLACE
  "enable_dynamic_tls_crypt();"
  "if (SSLLib::SSLAPI::support_key_material_export()) enable_dynamic_tls_crypt();"
  _o3_proto_patched3 "${_o3_proto_patched2}")
if(_o3_proto_patched3 STREQUAL _o3_proto)
  message(FATAL_ERROR "OpenVPN 3 proto patch did not apply; refresh the pinned patch")
endif()
file(WRITE "${O3_PROTO}" "${_o3_proto_patched3}")
message(STATUS "Patched OpenVPN 3 protocol: no epoch/dyn-tls-crypt without key export")
endif()

# Mobile TCP networks and middleboxes can drop an idle transport within a
# few seconds. OpenVPN's default keepalive is longer than that, and a server
# push may lengthen it further. Cap the client's keepalive send interval on
# Android so an otherwise healthy TCP tunnel stays active (a data-channel
# keepalive is a tiny protocol message the server already handles).
file(READ "${O3_PROTO}" _o3_proto_keepalive)
if(NOT _o3_proto_keepalive MATCHES "Bamdad mobile keepalive cap")
  set(_o3_keepalive_old [=[
                else
                {
                    load_duration_parm(keepalive_ping, "ping", opt, 1, false, false);
                    load_duration_parm(keepalive_timeout, "ping-restart", opt, 1, false, false);
                }
            }
]=])
  set(_o3_keepalive_new [=[
                else
                {
                    load_duration_parm(keepalive_ping, "ping", opt, 1, false, false);
                    load_duration_parm(keepalive_timeout, "ping-restart", opt, 1, false, false);
                }
            }
#ifdef OPENVPN_PLATFORM_ANDROID
            // Bamdad mobile keepalive cap: keep TCP transports active even if
            // the server pushed a long ping interval.
            if (type != LOAD_COMMON_SERVER && keepalive_ping > Time::Duration::seconds(2))
                keepalive_ping = Time::Duration::seconds(2);
            OPENVPN_LOG("Bamdad keepalive config type=" << int(type)
                        << " ping=" << keepalive_ping.to_seconds()
                        << " timeout=" << keepalive_timeout.to_seconds());
#endif
]=])
  string(REPLACE "${_o3_keepalive_old}" "${_o3_keepalive_new}" _o3_proto_keepalive_patched "${_o3_proto_keepalive}")
  if(_o3_proto_keepalive_patched STREQUAL _o3_proto_keepalive)
    message(FATAL_ERROR "OpenVPN 3 keepalive patch did not apply; refresh the pinned patch")
  endif()
  file(WRITE "${O3_PROTO}" "${_o3_proto_keepalive_patched}")
  message(STATUS "Patched OpenVPN 3 keepalive: 2 s mobile ping cap")
endif()

# Temporary keepalive diagnostics (strip before release).
file(READ "${O3_PROTO}" _o3_proto_keepalive_diag)
if(NOT _o3_proto_keepalive_diag MATCHES "Bamdad keepalive diag")
  string(REPLACE
    "        if (now >= keepalive_xmit && primary)\n        {\n            primary->send_keepalive();\n            update_last_sent();\n        }"
    "        // Bamdad keepalive diag\n        if (now >= keepalive_xmit && primary)\n        {\n            OPENVPN_LOG(\"Bamdad keepalive send ping=\" << config->keepalive_ping.to_seconds() << \" now=\" << now.raw() << \" xmit=\" << keepalive_xmit.raw());\n            primary->send_keepalive();\n            update_last_sent();\n            OPENVPN_LOG(\"Bamdad keepalive next xmit=\" << keepalive_xmit.raw());\n        }"
    _o3_proto_keepalive_diag_patched "${_o3_proto_keepalive_diag}")
  if(_o3_proto_keepalive_diag_patched STREQUAL _o3_proto_keepalive_diag)
    message(FATAL_ERROR "OpenVPN 3 keepalive diagnostics patch did not apply")
  endif()
  file(WRITE "${O3_PROTO}" "${_o3_proto_keepalive_diag_patched}")
endif()

file(READ "${O3_PROTO}" _o3_proto_keepalive_send)
if(NOT _o3_proto_keepalive_send MATCHES "Bamdad keepalive sendpath")
  string(REPLACE
    "                // send it\n                proto.net_send(key_id_, pkt);\n            }\n        }"
    "                // Bamdad keepalive sendpath\n                OPENVPN_LOG(\"Bamdad keepalive packet buf=\" << pkt.buf->size() << \" state=\" << state << \" crypto=\" << crypto_flags);\n                proto.net_send(key_id_, pkt);\n            }\n            else\n            {\n                OPENVPN_LOG(\"Bamdad keepalive skipped state=\" << state << \" crypto=\" << crypto_flags << \" invalid=\" << invalidated());\n            }\n        }"
    _o3_proto_keepalive_send_patched "${_o3_proto_keepalive_send}")
  if(_o3_proto_keepalive_send_patched STREQUAL _o3_proto_keepalive_send)
    message(FATAL_ERROR "OpenVPN 3 keepalive sendpath patch did not apply")
  endif()
  file(WRITE "${O3_PROTO}" "${_o3_proto_keepalive_send_patched}")
endif()

set(O3_CLIPROTO "${OPENVPN3_SOURCE}/openvpn/client/cliproto.hpp")
file(READ "${O3_CLIPROTO}" _o3_cliproto_control_send)
if(NOT _o3_cliproto_control_send MATCHES "Bamdad control send diag")
  string(REPLACE
    "        if (transport->transport_send_const(net_buf))\n            proto_context.update_last_sent();"
    "        // Bamdad control send diag\n        const bool bamdad_sent = transport->transport_send_const(net_buf);\n        OPENVPN_LOG(\"Bamdad control send size=\" << net_buf.size() << \" ok=\" << bamdad_sent);\n        if (bamdad_sent)\n            proto_context.update_last_sent();"
    _o3_cliproto_control_send_patched "${_o3_cliproto_control_send}")
  if(_o3_cliproto_control_send_patched STREQUAL _o3_cliproto_control_send)
    message(FATAL_ERROR "OpenVPN 3 control send diagnostic patch did not apply")
  endif()
  file(WRITE "${O3_CLIPROTO}" "${_o3_cliproto_control_send_patched}")
endif()

# Static dependencies produced by scripts/build-openvpn3-deps.sh.
set(O3_DEPS "${CMAKE_CURRENT_SOURCE_DIR}/../../../deps/${ANDROID_ABI}"
    CACHE PATH "OpenVPN 3 per-ABI dependency prefix")

if(NOT EXISTS "${O3_DEPS}/lib/libmbedtls.a")
  message(FATAL_ERROR
    "OpenVPN 3 dependencies for ${ANDROID_ABI} are missing at ${O3_DEPS}. "
    "Run: scripts/build-openvpn3-deps.sh ${ANDROID_ABI}")
endif()

add_library(bamdad_openvpn3 SHARED
  native_bridge.cpp
  "${OPENVPN3_SOURCE}/client/ovpncli.cpp"
  "${OPENVPN3_SOURCE}/openvpn/crypto/data_epoch.cpp"
)

target_include_directories(bamdad_openvpn3 PRIVATE
  "${CMAKE_CURRENT_SOURCE_DIR}"
  "${OPENVPN3_SOURCE}"
  "${OPENVPN3_SOURCE}/client"
  "${O3_DEPS}/include"
)

target_compile_definitions(bamdad_openvpn3 PRIVATE
  ASIO_STANDALONE
  USE_ASIO
  HAVE_LZ4
  USE_MBEDTLS
)

target_compile_options(bamdad_openvpn3 PRIVATE
  -Wall
  -Wno-unused-parameter
  -Wno-sign-compare
)

find_library(ANDROID_LOG_LIB log)

target_link_libraries(bamdad_openvpn3
  "${O3_DEPS}/lib/libmbedtls.a"
  "${O3_DEPS}/lib/libmbedx509.a"
  "${O3_DEPS}/lib/libmbedcrypto.a"
  "${O3_DEPS}/lib/liblz4.a"
  ${ANDROID_LOG_LIB}
)
