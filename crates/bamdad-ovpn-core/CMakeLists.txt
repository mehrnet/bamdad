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
  # ovpncli.cpp only enables the TunBuilderBase path on Android/iOS by
  # default. Desktop must opt in explicitly; otherwise it opens a kernel TUN.
  USE_TUN_BUILDER
)

target_compile_options(bamdad-ovpn-core PRIVATE
  -Wall
  -Wno-unused-parameter
  -Wno-sign-compare
)

target_link_libraries(bamdad-ovpn-core PRIVATE
  "${MBEDTLS_LIBRARY}"
  "${MBEDX509_LIBRARY}"
  "${MBEDCRYPTO_LIBRARY}"
  "${LZ4_LIBRARY}"
  Threads::Threads
)
