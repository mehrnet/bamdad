# Kernel and OS data planes

This is the plan for moving WireGuard, AmneziaWG, and OpenVPN onto kernel or
OS-provided data planes when they are available, while keeping the current
userspace paths as safe fallbacks. The goal is throughput and battery life, not
a hard dependency on drivers: a profile must keep working when a module or
driver cannot be installed.

## Current state

| Path | Data plane |
| --- | --- |
| Xray / sing-box proxy mode | Core SOCKS listener (userspace) |
| Desktop tunnel mode | Privileged helper + kernel TUN + tun2socks |
| OpenVPN desktop proxy mode | OpenVPN 3 userspace packet bridge + Go gVisor netstack |
| Android WireGuard / AmneziaWG | Native `VpnService` + `amneziawg-android` |
| Android OpenVPN | Native OpenVPN 3 + `VpnService` fd |
| Android IPSec | strongSwan `VpnService` |

Tunnel mode already gives the kernel TCP/IP stack. The largest remaining gaps
are kernel WireGuard/AmneziaWG and OpenVPN DCO on desktop, and the Go netstack
in OpenVPN proxy mode.

## Target selection order

For each profile, prefer the first available backend:

1. **WireGuard**: kernel WireGuard → WireGuardNT (Windows) → NetworkExtension
   (macOS, signed distribution only) → `wireguard-go` + TUN → current userspace.
2. **AmneziaWG**: kernel AmneziaWG module → AmneziaWG Go + TUN → current
   userspace.
3. **OpenVPN**: `ovpn-dco` on Linux/Windows → kernel TUN + OpenVPN 2.x/3 host →
   current OpenVPN 3 + gVisor netstack.
4. **Proxy cores**: kernel TUN + tun2socks (tunnel mode) remains the fast path;
   SOCKS mode is for app-selective proxying.

The UI should show which backend is active (`Kernel`, `Userspace`, `Fallback`)
and never silently install a driver.

## Platform specifics

### Linux

- **WireGuard** is in-tree since 5.6. Probe
  `/sys/module/wireguard`/`/proc/modules`, then use netlink (`wgctrl-rs`) with
  `wireguard-tools` for keys. Most users need no install at all. If the module
  is missing or blocked, fall back to `wireguard-go`.
- **AmneziaWG** ships a kernel module (DKMS) and a Go implementation. Offer the
  DKMS module only behind an explicit "advanced" action: it needs kernel
  headers, rebuilds on kernel updates, and may require module signing for Secure
  Boot. Keep `amneziawg-go` as the default.
- **OpenVPN DCO** (`ovpn-dco`) is the high-throughput path. It needs a
  DCO-capable server and a client built with DCO support. Probe the module and
  use OpenVPN 2.6+ or the OpenVPN 3 DCO API; otherwise use kernel TUN.
- **Distribution**: prefer the distribution package manager
  (`apt/dnf/pacman`) through `pkexec`. Do not ship unsigned `.ko` files.
  AppImage/Flatpak builds cannot load modules; document that.
- **Tuning**: UDP GSO/GRO, `sendmmsg`/`recvmmsg`, RPS/RFS, multi-queue, MTU
  1420 for WireGuard and path-MTU discovery for OpenVPN. Avoid the Go netstack
  on the hot path.

### Windows

- **Wintun** is already the OS-facing device for tunnel mode; it is a user-mode
  driver and needs no kernel install.
- **WireGuardNT** is the official kernel driver. The supported route is the
  official WireGuard MSI/service (`wireguard.exe /installtunnelservice`) or an
  embedded signed driver. It requires admin/UAC; our helper already provides the
  elevation surface.
- **OpenVPN DCO** uses the signed `ovpn-dco-win` driver shipped with OpenVPN
  2.6+. Bundle it only with a signed installer; otherwise use Wintun +
  userspace.
- **AmneziaWG** has no official Windows kernel driver today; use
  `amneziawg-go` + Wintun.
- **Tuning**: Wintun ring depth, `SO_RCVBUF`/`SO_SNDBUF`, overlapped I/O, and
  RSS where the driver supports it.

### macOS

- Modern macOS does not allow third-party kernel extensions for new apps. The
  high-performance path is a **NetworkExtension**
  (`NEPacketTunnelProvider`) system extension: WireGuard, OpenVPN, and
  AmneziaWG can all live in one provider. It requires Apple entitlements, a
  Developer ID, notarization, and an app group; it cannot be added to an
  unsigned/ad-hoc build.
- Without that, `utun` + a userspace engine is the only option. Keep the current
  OpenVPN/WireGuard userspace paths and make clear in the UI that macOS is
  userspace-only until the signed NetworkExtension ships.
- **Tuning**: `utun` MTU and `setsockopt` buffers; avoid double netstack hops.

### Android

- The native `VpnService` paths are already the right integration. Keep traffic
  out of userspace netstacks. For WireGuard/AmneziaWG, the Go backend is used
  because it works on all devices; a kernel module is not something an app can
  install. Focus on `protect()`, MTU, and per-app routing instead.

## Installation and safety

- **Probe first.** Add a `capabilities` module to `bamdad-core` that reports
  `kernel_wg`, `awg_kernel`, `ovpn_dco`, `wintun`, `wireguard_nt`, and
  `network_extension` without changing the system.
- **One elevation surface.** Extend the existing privileged helper with
  `probe`, `install <component>`, and `uninstall <component>` subcommands. It
  must be small, auditable, signed where required, and write a state file.
- **Explicit consent.** Show the module/driver name, source (distro package or
  signed installer), size, and how to remove it. Never install silently.
- **Rollback.** If a backend fails to start, fall back to userspace and keep the
  failure in the log; never leave routing/DNS pointing at a dead device.
- **Kernel updates.** DKMS modules rebuild on kernel changes; detect a mismatch
  and fall back instead of breaking the connection. Secure Boot requires signed
  modules; detect and explain.
- **Packaging.** Linux: distro packages or a signed helper that calls the
  package manager. Windows: EV-signed installer/driver. macOS: notarized app +
  NetworkExtension entitlement. Keep userspace fallbacks in every package.

## Delivery phases

1. **Capability probe + UI badge** (no installs). Show the best available
   backend and why a faster one is unavailable.
2. **Linux kernel WireGuard** (highest ROI, no install on modern kernels). Use
   netlink and the kernel TUN; benchmark against `wireguard-go`.
3. **OpenVPN DCO on Linux/Windows**, with a DCO-capable test server and a
   userspace fallback.
4. **Linux AmneziaWG DKMS** as an opt-in advanced backend.
5. **Windows WireGuardNT** and signed OpenVPN DCO packaging.
6. **macOS NetworkExtension** after signing/entitlement work.
7. **Userspace hot-path work** for the fallbacks: batching, GSO/GRO,
   zero-copy, and larger queues.
8. **Remote benchmark matrix**: per OS/backend/protocol against a separate
   iperf3 host (not same-runner loopback), published as a CI artifact.

## Benchmark rules

- Measure with a **remote** peer. Same-host loopback measures memory bandwidth,
  as the current OpenVPN baseline shows.
- Report throughput, CPU per Gbit/s, latency, and reconnect time.
- Keep kernel and userspace rows for the same profile and server.
- Treat a regression in the userspace fallback as a release blocker even when a
  kernel backend is available.
