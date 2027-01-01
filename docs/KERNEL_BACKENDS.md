# Kernel and OS data planes

This is the plan for WireGuard and OpenVPN data planes, with AmneziaWG kept in
userspace. The goal is throughput and battery life without turning the app into
a driver-maintenance project: a profile must keep working when a module or
driver is unavailable.

**Decision:** WireGuard and OpenVPN are the preferred kernel/OS backends.
AmneziaWG stays userspace (`amneziawg-go`); we do not ship or maintain an
AmneziaWG kernel module. DKMS modules that rebuild on every kernel update,
need headers, and need Secure Boot signing are too much operational surface for
the benefit.

## Current state

| Path | Data plane |
| --- | --- |
| Xray / sing-box proxy mode | Core SOCKS listener (userspace); Android VpnService uses in-process hev-socks5-tunnel |
| Desktop tunnel mode | Privileged helper + kernel TUN + tun2socks |
| OpenVPN desktop proxy mode | OpenVPN 3 userspace packet bridge + Go gVisor netstack |
| Android WireGuard / AmneziaWG | Native `VpnService` + `amneziawg-android` |
| Android OpenVPN | Native OpenVPN 3 + `VpnService` fd |
| Android IPSec | strongSwan `VpnService` |

Tunnel mode already gives the kernel TCP/IP stack. The largest remaining gaps
are kernel WireGuard, OpenVPN DCO/kernel TUN on desktop, and the Go netstack in
OpenVPN proxy mode.

## Recommended default stack

| Platform | WireGuard | OpenVPN | AmneziaWG |
| --- | --- | --- | --- |
| Linux | in-tree `wireguard` module + netlink | `ovpn-dco` if present, else kernel TUN + OpenVPN 3 | `amneziawg-go` + kernel TUN |
| Windows | WireGuardNT via the official signed driver/service | `ovpn-dco-win` if present, else Wintun + userspace | `amneziawg-go` + Wintun |
| macOS | NetworkExtension only (signed build); else `wireguard-go` + `utun` | NetworkExtension only; else OpenVPN 3 + `utun` | `amneziawg-go` + `utun` |
| Android | native `VpnService` | native `VpnService` | native `VpnService` |

“Kernel module” means different things per platform: an **in-tree Linux
module**, a **signed Windows driver**, or a **macOS NetworkExtension**. There is
no portable kernel module to install.

## Two data paths per native transport

The current tunnel mode still routes native transports through their SOCKS
listener:

```
kernel TUN -> tun2socks -> SOCKS -> OpenVPN/WireGuard userspace netstack
```

That is two userspace hops for OpenVPN and WireGuard. The fast path for a
native transport is for the engine to own the TUN device directly:

```
helper-owned TUN -> OpenVPN/WireGuard engine -> physical socket
```

- **OpenVPN**: the helper opens `/dev/net/tun` (Linux) or `utun` (macOS) and
  passes the fd to the official OpenVPN 3 core; on Windows it passes a Wintun
  handle. DCO is an optional kernel data channel on top.
- **WireGuard**: kernel WireGuard on Linux is configured by netlink and owns the
  TUN; WireGuardNT does the same on Windows; `wireguard-go` owns `utun` on
  macOS.
- **AmneziaWG**: `amneziawg-go` owns the helper-created TUN. No kernel module.
- **Proxy cores**: keep the kernel TUN + tun2socks path; the core is a
  userspace proxy by nature.

Keep the SOCKS path for app-selective proxying and latency probes, but do not
use it as the tunnel-mode data plane for native transports.

### Native TUN status

The plumbing is in place:

- the helper opens the TUN, clears `FD_CLOEXEC` after `dup2`, and passes it as
  fd 3 (`--exec`);
- the Go supervisor accepts `--native-tun`, passes the descriptor to the core
  as `--tun-fd`, and skips the netstack/SOCKS path;
- the core duplicates the descriptor and lets `TunBuilderClient` read/write it;
- the CI smoke verifies that the core connects, reads IPv4 packets from the
  kernel, and that the server receives and decrypts them.

The same-host routing ambiguity is gone: the client now runs in a network
namespace behind a veth, the server stays on the host, and the smoke completes
an HTTP request through the native TUN. The helper accepts a control file so
the pushed tunnel address replaces its placeholder (Linux `ip` and macOS
`ifconfig`); the smoke covers `10.255.0.1` → `10.8.0.2`.

The app has an experimental wiring behind `BAMDAD_NATIVE_OPENVPN=1` plus
Settings → Tunnel mode on Linux/macOS. The OpenVPN sidecar writes a ready file
after CONNECTED, the helper owns the TUN/routes/DNS, `/traffic` comes from the
kernel interface counters, and the helper log is tailed into the UI. Windows
still needs the Wintun-handle native path. The user-space SOCKS path remains
the default until this is exercised on real desktops.

`bamdad-core` now exposes a read-only `capabilities::detect()` probe
(`kernel-wg`, `wireguard-nt`, `ovpn-dco`, `wintun`, `openvpn-tun`,
`network-extension`) and includes it in the diagnostics export.

## Target selection order

For each profile, prefer the first available backend:

1. **WireGuard**: kernel WireGuard (Linux) → WireGuardNT (Windows) →
   NetworkExtension (macOS, signed distribution only) → `wireguard-go` + TUN →
   current userspace.
2. **OpenVPN**: `ovpn-dco` → OpenVPN 3 + kernel TUN (helper-owned device) →
   current OpenVPN 3 + gVisor netstack. DCO is conditional on the server
   supporting it; a kernel TUN is already a large win without DCO.
3. **AmneziaWG**: `amneziawg-go` + kernel TUN (desktop helper) → current
   userspace netstack. No kernel module.
4. **Proxy cores**: kernel TUN + tun2socks (tunnel mode) remains the fast path;
   SOCKS mode is for app-selective proxying.

The UI should show which backend is active (`Kernel`, `Userspace`, `Fallback`)
and never silently install a driver.

## Platform specifics

### Linux

- **WireGuard** is in-tree since 5.6. Probe
  `/sys/module/wireguard`/`/proc/modules`, then use netlink (`wgctrl-rs`) with
  `wireguard-tools` for keys. Most users need no install at all. If the module
  is missing or blocked, fall back to `wireguard-go`. `wireguard-tools` is a
  small, common package; detect it rather than bundling it.
- **OpenVPN DCO** (`ovpn-dco`) is the high-throughput path and is moving
  in-tree. It needs a DCO-capable server and a DCO-capable client. Probe the
  module and use OpenVPN 3's DCO API; otherwise use a kernel TUN owned by the
  helper. The kernel TUN path is still much faster than the gVisor netstack.
- **AmneziaWG** stays userspace. `amneziawg-go` works across kernels and needs
  no headers, DKMS, signing, or rebuilds. Give it a real TUN through the helper
  for throughput; keep the netstack path for SOCKS-only profiles.
- **Distribution**: prefer the distribution package manager
  (`apt/dnf/pacman`) through `pkexec`. Do not ship unsigned `.ko` files.
  AppImage/Flatpak builds cannot load modules; document that and fall back.
- **Tuning**: UDP GSO/GRO, `sendmmsg`/`recvmmsg`, RPS/RFS, multi-queue, MTU
  1420 for WireGuard and path-MTU discovery for OpenVPN. Avoid the Go netstack
  on the hot path.

### Windows

- **Wintun** is already the OS-facing device for tunnel mode; it is a user-mode
  driver and needs no kernel install.
- **WireGuardNT** is the official kernel driver. The supported route is the
  official WireGuard MSI/service (`wireguard.exe /installtunnelservice`) or an
  embedded signed driver. It requires admin/UAC; our helper already provides the
  elevation surface. Prefer detecting an existing official install over
  bundling the driver.
- **OpenVPN DCO** uses the signed `ovpn-dco-win` driver shipped with OpenVPN
  2.6+. Bundle it only with a signed installer; otherwise use Wintun +
  userspace.
- **AmneziaWG** has no official Windows kernel driver; use
  `amneziawg-go` + Wintun. This is the permanent Windows path, not a stopgap.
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
  OpenVPN/WireGuard/AmneziaWG userspace paths and make clear in the UI that
  macOS is userspace-only until the signed NetworkExtension ships.
- **Tuning**: `utun` MTU and `setsockopt` buffers; avoid double netstack hops.

### Android

- The native `VpnService` paths are already the right integration. Keep traffic
  out of userspace netstacks. For WireGuard/AmneziaWG, the Go backend is used
  because it works on all devices; a kernel module is not something an app can
  install. Focus on `protect()`, MTU, and per-app routing instead.

## Why not an AmneziaWG kernel module

- It is a DKMS module: kernel headers, rebuild on every kernel update, module
  signing for Secure Boot, and distro-specific packaging.
- Every failed rebuild breaks the VPN; every kernel update is a support ticket.
- It would be a long-tail backend used by a minority of profiles.
- `amneziawg-go` already works on every OS and kernel; the remaining gap is the
  data path, not the protocol. Give it a kernel TUN and tune the userspace
  forwarding instead.

If a user really needs kernel AmneziaWG, the sane escape hatch is “use your
distro’s package”; the app should not own that module.

## Installation and safety

- **Probe first.** Add a `capabilities` module to `bamdad-core` that reports
  `kernel_wg`, `wireguard_nt`, `ovpn_dco`, `wintun`, `openvpn_tun`, and
  `network_extension` without changing the system.
- **Prefer existing installs.** Detect the official WireGuard/OpenVPN
  installation and use its driver/service before offering to install anything.
- **One elevation surface.** Extend the existing privileged helper with
  `probe`, `install <component>`, and `uninstall <component>` subcommands. It
  must be small, auditable, signed where required, and write a state file.
- **Explicit consent.** Show the module/driver name, source (distro package or
  signed installer), size, and how to remove it. Never install silently.
- **Rollback.** If a backend fails to start, fall back to userspace and keep the
  failure in the log; never leave routing/DNS pointing at a dead device.
- **Kernel updates.** Detect module/ABI mismatches and fall back; explain Secure
  Boot signing requirements. This is exactly the maintenance we avoid by not
  owning an AmneziaWG module.
- **Packaging.** Linux: distro packages or a signed helper that calls the
  package manager. Windows: EV-signed installer/driver. macOS: notarized app +
  NetworkExtension entitlement. Keep userspace fallbacks in every package.

## Delivery phases

1. **Capability probe + UI badge** (no installs). Show the best available
   backend and why a faster one is unavailable.
2. **Native TUN plumbing through the helper** for OpenVPN, WireGuard, and
   AmneziaWG. The engine owns the TUN; no tun2socks and no gVisor netstack in
   tunnel mode. This is cross-platform and needs no new driver.
3. **Linux kernel WireGuard** (highest ROI, no install on modern kernels). Use
   netlink and the kernel TUN; benchmark against `wireguard-go`.
4. **OpenVPN DCO** when the server and platform support it; the native TUN path
   from phase 2 already removes the gVisor netstack.
5. **Windows WireGuardNT** detection/use and signed OpenVPN DCO packaging.
6. **AmneziaWG userspace TUN** optimization: `amneziawg-go` fed by the helper’s
   kernel TUN, plus batching/buffer tuning. No kernel module.
7. **macOS NetworkExtension** after signing/entitlement work.
8. **Userspace hot-path work** for the fallbacks: batching, GSO/GRO,
   zero-copy, and larger queues.
9. **Remote benchmark matrix**: per OS/backend/protocol against a separate
   iperf3 host (not same-runner loopback), published as a CI artifact.

## Benchmark rules

- Measure with a **remote** peer. Same-host loopback measures memory bandwidth,
  as the current OpenVPN baseline shows.
- Report throughput, CPU per Gbit/s, latency, and reconnect time.
- Keep kernel and userspace rows for the same profile and server.
- Treat a regression in the userspace fallback as a release blocker even when a
  kernel backend is available.
- For AmneziaWG, compare `amneziawg-go` + TUN and `amneziawg-go` + netstack;
  that is the only meaningful choice without a kernel module.
