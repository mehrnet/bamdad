cmake_minimum_required(VERSION 3.20)
project(bamdad_ovpn_core CXX)

set(CMAKE_CXX_STANDARD 17)
set(CMAKE_CXX_STANDARD_REQUIRED ON)
set(CMAKE_CXX_EXTENSIONS OFF)

set(OPENVPN3_SOURCE "" CACHE PATH "Vendored OpenVPN 3 Core Library")
set(ASIO_INCLUDE_DIR "" CACHE PATH "Asio headers (standalone)")
set(LZ4_INCLUDE_DIR "" CACHE PATH "lz4 headers")

if(NOT EXISTS "${OPENVPN3_SOURCE}/client/ovpncli.cpp")
  message(FATAL_ERROR "OpenVPN 3 sources missing at ${OPENVPN3_SOURCE}")
endif()
if(NOT EXISTS "${ASIO_INCLUDE_DIR}/asio.hpp")
  message(FATAL_ERROR "Asio headers missing at ${ASIO_INCLUDE_DIR}")
endif()

find_package(Threads REQUIRED)
find_path(MBEDTLS_INCLUDE_DIR mbedtls/ssl.h REQUIRED)
find_library(MBEDTLS_LIBRARY mbedtls REQUIRED)
find_library(MBEDX509_LIBRARY mbedx509 REQUIRED)
find_library(MBEDCRYPTO_LIBRARY mbedcrypto REQUIRED)
find_library(LZ4_LIBRARY lz4 REQUIRED)

add_executable(bamdad-ovpn-core
  src/main.cpp
  "${OPENVPN3_SOURCE}/client/ovpncli.cpp"
  "${OPENVPN3_SOURCE}/openvpn/crypto/data_epoch.cpp"
)

target_include_directories(bamdad-ovpn-core PRIVATE
  "${OPENVPN3_SOURCE}"
  "${OPENVPN3_SOURCE}/client"
  "${ASIO_INCLUDE_DIR}"
  "${MBEDTLS_INCLUDE_DIR}"
)
if(LZ4_INCLUDE_DIR)
  target_include_directories(bamdad-ovpn-core PRIVATE "${LZ4_INCLUDE_DIR}")
endif()

target_compile_definitions(bamdad-ovpn-core PRIVATE
  ASIO_STANDALONE
  USE_ASIO
  HAVE_LZ4
  USE_MBEDTLS
)

if(WIN32)
  # Windows has no posix::stream_descriptor. Use the official ExternalTun
  # extension point (src/win_tun.hpp) with a Winsock UDP bridge; the
  # OS-facing device in tunnel mode is Wintun via tun2socks.
  target_compile_definitions(bamdad-ovpn-core PRIVATE
    OPENVPN_EXTERNAL_TUN_FACTORY
    _WIN32_WINNT=0x0601
    WIN32_LEAN_AND_MEAN
    NOMINMAX
    TAP_WIN_COMPONENT_ID=tap0901
    # mbedTLS 2.28 names this error differently; OpenVPN's compat guard uses
    # `not defined(...)`, which MSVC's preprocessor does not evaluate.
    MBEDTLS_ERR_SSL_BAD_PROTOCOL_VERSION=MBEDTLS_ERR_SSL_BAD_HS_PROTOCOL_VERSION
  )
else()
  # ovpncli.cpp only enables the TunBuilderBase path on Android/iOS by
  # default. Desktop must opt in explicitly; otherwise it opens a kernel TUN.
  target_compile_definitions(bamdad-ovpn-core PRIVATE USE_TUN_BUILDER)
endif()

if(MSVC)
  target_compile_options(bamdad-ovpn-core PRIVATE /W3 /wd4996)
  # Keep a linker map next to the build output so an offset from a user's
  # crash report can be resolved to a function.
  target_link_options(bamdad-ovpn-core PRIVATE /MAP)
else()
  target_compile_options(bamdad-ovpn-core PRIVATE
    -Wall
    -Wno-unused-parameter
    -Wno-sign-compare
  )
endif()

target_include_directories(bamdad-ovpn-core PRIVATE "${CMAKE_CURRENT_SOURCE_DIR}/src")

if(WIN32)
  target_link_libraries(bamdad-ovpn-core PRIVATE
    ws2_32
    iphlpapi
    crypt32
    advapi32
    userenv
    ntdll
    shell32
    ole32
  )
endif()

target_link_libraries(bamdad-ovpn-core PRIVATE
  "${MBEDTLS_LIBRARY}"
  "${MBEDX509_LIBRARY}"
  "${MBEDCRYPTO_LIBRARY}"
  "${LZ4_LIBRARY}"
  Threads::Threads
)
