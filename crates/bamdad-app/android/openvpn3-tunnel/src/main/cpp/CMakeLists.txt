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
