# Bamdad multi-transport roadmap

Goal: support proxy cores (Xray/sing-box), WireGuard, AmneziaWG, IPSec, and
OpenVPN in one cross-platform app while keeping Rust/Slint as the brain and
one Android VpnService slot as the transport boundary.

Licensing: the whole cross-platform implementation moves to GPL-3.0.

## Architecture decisions

- Rust owns profiles, selection, groups, UI, logs, and connection state.
- Android Kotlin owns the VPN slot and protocol backends.
- One `TunnelController` serializes connect/disconnect and switching.
- Only one backend may own the Android VPN slot at a time.
- Proxy cores keep the current path: VpnService TUN -> tun2socks -> SOCKS/HTTP.
- Native protocols own their own VpnService through their upstream libraries.
- Native status is normalized into the existing Rust connection events so the
  Slint UI does not need protocol-specific branches.

```
Rust/Slint
  profiles, UI, state
        | JNI startTunnel/stopTunnel/nativeTunnelEvent
        v
Android TunnelController
  mutex, one active backend
        |-- ProxyBackend      Xray/sing-box + tun2socks
        |-- AmneziaWgBackend  amneziawg-android GoBackend
        |-- IpSecBackend      strongSwan CharonVpnService
        `-- OpenVpnBackend    OpenVPN native core
```

## Phase 1: controller + AmneziaWG

- [x] Write this roadmap.
- [x] Move repository license to GPL-3.0 and update notices.
- [x] Add `Transport`, `TunnelProfile`, and `TunnelStatus` to `bamdad-core`.
- [x] Add `Profile.transport` and `Profile.raw_config` with serde defaults so
      existing stores keep loading.
- [x] Update profile rows/labels for WireGuard/AmneziaWG.
- [x] Remove the Xray/sing-box picker from the import modal and auto-detect:
      native `.conf`, proxy JSON shape, and link imports (Xray default).
- [x] Add `.conf` detection and import:
      - `[Interface]` + `PrivateKey` -> WireGuard
      - AmneziaWG keys (`Jc`, `Jmin`, `Jmax`, `S1`..`S4`, `H1`..`H4`,
        `I1`..`I5`) -> AmneziaWG
      - endpoint/address/port parsed for display and ping rows.
- [x] Vendor `amneziawg-android` (pinned) as an Android library module
      (`amneziawg-tunnel` local source module).
- [x] Add Kotlin `TunnelBackend`, `TunnelController`, and
      `AmneziaWgBackend`.
- [ ] Add `ProxyBackend` to the controller so proxy and native transports
      share the same switch path.
- [x] Route `Transport::AmneziaWg` from Rust through the controller.
- [x] Normalize native tunnel state and traffic into Rust events.
- [ ] Forward native backend logs into the Rust log buffer.
- [x] Make the import dialog accept multiline `.conf` text.
- [x] Import from a file or ZIP, with password-protected ZIP support and an
      in-app password prompt.
- [x] Trim UTF-8 BOM whitespace before native config parsing.
- [x] Resolve WireGuard/AmneziaWG hostname endpoints before connecting, add
      native transport logs, and add a handshake-timeout watchdog.
- [x] Exclude the WireGuard endpoint IP from both the VPN routes and the
      `AllowedIPs` set so the first handshake cannot loop into the tunnel
      before the socket is protected (works on every Android API).
- [x] Fix the CIDR complement: the previous split still included the endpoint
      in one generated sibling route, so the handshake looped despite the log
      claiming the endpoint was excluded.
- [x] Recognize `.ovpn` files during import and show them as OpenVPN profiles
      (backend still pending).
- [x] Build in CI with recursive submodules and Go available.
- [x] Use the official `com.wireguard.android:tunnel` backend for vanilla
      WireGuard; keep `amneziawg-android` for AmneziaWG.
- [x] Rename the AmneziaWG native library so both backends can coexist.
- [x] Smoke-test WireGuard end to end against a real WireGuard server:
      handshake succeeds, HTTP traffic passes through the native TUN, and the
      TUN is released on disconnect.
- [x] Smoke-test an explicit AmneziaWG config against a userspace
      `amneziawg-go` server with matching obfuscation options, asserting the
      obfuscated handshake, the VpnService TUN, and release on disconnect.

## Phase 2: IPSec

- [x] Vendor strongSwan 6.0.4 and build `libcharon.so` per ABI
      (`scripts/build-strongswan-android.sh`, artifact from `native.yml`).
- [x] Package the libraries in debug builds and boot charon on the emulator
      (`CharonVpnService` + `IPSec libraries smoke`).
- [x] Add `IpSecBackend` around `CharonVpnService`.
- [x] Import `.sswan` profiles, with embedded CA/cert/key material.
- [x] Normalize state into the existing tunnel events.
- [ ] Byte counters for IPSec (charon does not report them yet).
- [ ] IKEv2 PSK: needs a native patch (PSK credential lookup + auth class) and
      a PSK responder in the smoke.
- [ ] EAP: add a responder (RADIUS) to the smoke; the client side already
      accepts `<type>ikev2-eap</type>` with username/password.
- [ ] L2TP/IPsec: out of scope — needs an L2TP+PPP stack, not provided by
      strongSwan's Android frontend or Android itself for apps.
- [x] Test against a strongSwan test server (emulator smoke).

## Phase 3: OpenVPN

- [x] Licensing: use OpenVPN 3 Core under its MPL-2.0 option, which is
      compatible with GPL-3.0. No AGPL change is needed.
- [x] Pin upstream `OpenVPN/openvpn3` at `release/3.11.8` (MPL-2.0 submodule).
- [x] Build the OpenVPN 3 native dependencies (asio, lz4, mbedTLS) for
      arm64-v8a and x86_64 (`scripts/build-openvpn3-deps.sh`).
- [x] Add the `AndroidTunBuilder` JNI adapter and `OpenVpnBackend` that supplies
      the VpnService TUN directly.
- [x] Import `.ovpn` with inline CA/cert/key/tls-auth/tls-crypt, including
      ZIP imports that inline external file references.
- [x] Add credential prompt for `auth-user-pass`, with auto-prompt when a
      profile has neither inline nor saved credentials.
- [x] Test against an OpenVPN test server with enforced `auth-user-pass`.
- [x] Desktop OpenVPN: userspace packet bridge + Go netstack + SOCKS on Linux
      and macOS, shared with the Android core.
- [x] Windows OpenVPN bridge through the official `ExternalTun` hook and
      Winsock; tunnel mode uses the Wintun/tun2socks path.
- [x] UDP and TCP transport smoke coverage in CI.
- [x] Private credentials file (not argv), static-challenge detection,
      `auth-user-pass` file references in ZIP imports, and `auth-retry`.
- [x] Friendly `dev tap` / layer-2 rejection in the UI and core.
- [x] Recreate the netstack when a reconnect pushes a different tunnel address.
- [x] Throughput benchmark workflow comparing the official OpenVPN client
      (kernel tun) with Bamdad's userspace netstack.
- [x] OpenVPN native TUN data path: helper fd plumbing, `--tun-fd`,
      `--native-tun`, a veth/netns smoke, and a helper control file for the
      pushed address. HTTP through the TUN passes in CI.
- [x] macOS helper control file (`ifconfig`/`route`) for the pushed address.
- [x] Experimental app wiring: `BAMDAD_NATIVE_OPENVPN=1` + tunnel mode on
      Linux/macOS, ready file, TUN interface telemetry, helper log tail.
- [x] Read-only acceleration capability probe in diagnostics.
- [ ] Enable the native OpenVPN path by default after real-desktop validation.
- [ ] Linux kernel WireGuard backend (in-tree module + netlink; userspace
      fallback). This is the next phase.

## Desktop tunnel

- [x] Privileged Linux helper: TUN device, default route, endpoint bypass
      routes, state file, restore on stop (`crates/bamdad-tun-helper`).
- [x] Network-namespace integration test in CI.
- [x] tun2socks sidecar for desktop platforms (`fetch-desktop-tun2socks.sh`).
- [x] Supervisor + `pkexec` prompt, wired into the connection state machine.
- [x] End-to-end network-namespace test in CI.
- [x] DNS handling while the tunnel is up (systemd-resolved or
      `/etc/resolv.conf`, reverted on stop).
- [x] IPv6 routed into the tunnel (no v6 leak in tunnel mode).
- [x] Parent-death watchdog: the helper cleans up if the app disappears.
- [x] Desktop split tunnelling: `Tunnel routes` limits the tunnel to the
      listed prefixes (default route, DNS, IPv6 untouched).
- [x] Desktop kill switch: a lost core keeps the tunnel up (blocked) when the
      setting is on, and restores routing when it is off.
- [x] Tunnel-mode failures surface in the UI and in the log.
- [x] macOS utun helper: device, route list or split default, endpoint host
      routes, parent watchdog, CI test on a macOS runner.
- [x] macOS utun frame adapter (4-byte header) feeding tun2socks over fd 3.
- [x] macOS DNS via `networksetup`, reset on stop; helper pid in the state file.
- [ ] macOS app wiring: `osascript` admin prompt + supervisor (needs a real Mac).
- [ ] Windows (Wintun) helper: compiles and drives routing/DNS, but the adapter
      is invisible to `netsh`/`Get-NetAdapter` on CI runners — needs a real
      Windows desktop to validate before shipping.

## Phase 4: unified UX

- [x] One notification across transports (profile name, totals, accent icon).
- [ ] Kill-switch sinkhole when no backend owns the VPN slot.
- [x] Per-app/DNS/bypass-CIDR patching for every native backend.
- [x] Protocol-aware latency display: ICMP for UDP transports, real proxied
      requests for proxy profiles, and `≈` for path-only estimates.
- [x] Removed automatic failover: a failed connection keeps the selected
      profile (no silent switches between configs).
- [x] In-app open-source licenses screen for GPL/Apache/MPL components.

## Notes

- `amneziawg-android` GoBackend owns its own VpnService and handles both
  vanilla WireGuard and AmneziaWG configs.
- strongSwan owns its own VpnService via `CharonVpnService`.
- Do not try to share one TUN fd across the native libraries; the unified
  layer is the controller/backend interface.
- Android only allows one active VPN. Backend switches must stop the old
  backend and wait for its service to release the slot before starting the
  next one.

## Phase 1 follow-ups

- [x] Test against a real WireGuard server (handshake + HTTP traffic), using
      a quick-style config with `MTU = 1300` and a split `AllowedIPs` list.
- [x] Test against a real AmneziaWG server (`amneziawg-go` + `awg-quick` in
      CI, handshake verified from the server side).
- [ ] strongSwan/IPSec backend; `.sswan` is recognized during import but
      cannot connect yet.
- [ ] Unify the native notification with the existing accent/profile/totals
      notification.
- [ ] Move per-app/DNS/bypass-CIDR patching into `TunnelProfile`; today the
      global settings are pushed through `TunnelOptions` instead.

## Import notes

- The import modal no longer asks for Xray/sing-box. Native `.conf` files are
  detected first; JSON is classified by shape (`type` = sing-box,
  `protocol` = Xray); links default to Xray.
- File/ZIP import accepts `.conf`, `.ovpn`, `.sswan`, `.json`, and `.txt`.
  ZIP extraction uses zip4j and prompts for a password in-app.
