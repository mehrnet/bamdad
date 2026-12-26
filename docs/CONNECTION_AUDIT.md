# Connection-path audit ledger

Statuses: `Open`, `In progress`, `Fixed`, `Accepted residual`, `Duplicate`,
`Not a bug (proof)`.

Risk classes: `FALSE_GREEN` (UI Connected while user traffic fails),
`TRAFFIC_LEAK`, `BLACKHOLE`, `STALE_RECOVERY`, `RESOURCE_LEAK`, `UX_BLOCK`.

| ID | Status | Class | Severity | Finding | Evidence / invariant | Regression / verification |
| --- | --- | --- | --- | --- | --- | --- |
| AUD-001 | Fixed | FALSE_GREEN | S1 | Desktop native OpenVPN never passes verification when the server pushes a client address other than the hardcoded `10.255.0.1`. | `verify_desktop_tun_path` hardcodes `10.255.0.1`; OpenVPN emits `replace-addr` and the helper applies it (`bamdad-ovpn/main.go`, tun-helper). Contract 3. | Parse expected TUN address from native OpenVPN control; app-level verification. |
| AUD-002 | Fixed | FALSE_GREEN / STALE_RECOVERY | S1 | Proxy/native health checks do nothing when the Android UI is detached; tunnel can stay alive/stale green after activity destroy/reattach. | Health callbacks require `weak.upgrade()` and `ui.get_connected()`; Android VPN outlives activity. Contract 6, 8. | Headless health failure stops engine/service and updates snapshot; Android detach/reattach smoke. |
| AUD-003 | Fixed | FALSE_GREEN | S0 | `ProxyForwarderFailed` while Android activity is detached only sets snapshot Error; stale VpnService remains `running`, and the next connect reuses it and emits `ProxyReady` with dead tun2socks. | `android_session::spawn_relay` vs `BamdadVpnService.onStartCommand` reuse. Contract 2, 3. | Detached forwarder cleanup, service reuse requires live forwarder/token; test kill tun2socks detached then reconnect. |
| AUD-004 | Accepted residual | FALSE_GREEN | S1 | Android proxy verification/health probes bypass the VPN by design (`addDisallowedApplication`); alive-but-hung tun2socks or VPN DNS/UDP failures remain green. | Loopback SOCKS probes + excluded package; process monitor checks exit only. Contract 3, 5. | Explicit residual or add user-path instrumentation; verify UDP/DNS-capable config. |
| AUD-005 | Fixed (WireGuard), residual protocol-only | FALSE_GREEN | S1 | Native Android health checks are skipped in allow-only split mode; WireGuard handshake is only checked once and can go stale indefinitely. | `android_vpn_captures_app_traffic()` skip; `AmneziaWgBackend`/`TunnelService` handshake gating. Contract 3. | Kotlin WireGuard traffic/handshake stall watchdog when app not captured; test allow-list dead peer. |
| AUD-006 | Fixed | UX_BLOCK | S2 | Full TUN mode fails when OS system-proxy setup fails even though TUN already protects all traffic; default `system_proxy=true` makes this hit minimal Linux/KDE systems. | `spawn_proxy_post_connect` enables OS proxy unconditionally after tunnel setup. Contract 3. | Skip/disable OS proxy in full tunnel; warn-not-fail in split tunnel; fatal only system-proxy mode. |
| AUD-007 | Fixed | STALE_RECOVERY / FALSE_GREEN | S1 | Android proxy events (`ProxyReady`, `ProxyForwarderFailed`, `ProxyError`) lack session/generation tokens; late events from an old attempt can mark a new attempt connected or tear it down. | JNI payloads only port/message; controller checks current session/port. Contract 1. | Pass session generation through startVpn -> VpnService -> native events; reject non-current tokens. |
| AUD-008 | Fixed | FALSE_GREEN / BLACKHOLE | S1 | Desktop split tunnels have no actual route/path verification; macOS/Windows silently skip failed split route additions, and periodic health only checks core SOCKS. | `verify_desktop_tun_path` gated to full tunnel; helper route loops ignore failures. Contract 3, 4. | UDP route-source verification for split CIDRs; fail helper startup on route add failure; health every cycle. |
| AUD-009 | Accepted residual | TRAFFIC_LEAK | S2 | Desktop kill switch leaks if the privileged helper itself exits before/while reporting failure; no desktop sinkhole exists outside an active helper. | `invalidate_live()` + Error handler stops tunnel; `start_kill_switch` non-Android no-op. Contract 7 / desktop kill-switch note. | Documented residual unless a privileged sinkhole helper is implemented. |
| AUD-010 | Fixed | TRAFFIC_LEAK | S1 | Helpers log IPv6 capture failures and continue; health checks only verify IPv4, so IPv6 can leak on an IPv6-capable host. | Helper IPv6 `eprintln!` paths; `verify_desktop_tun_path` filters IPv4. Contract 5. | Fail startup if host has IPv6 default and capture fails; add IPv6 UDP route-source health probe. |
| AUD-011 | Fixed | UX_BLOCK | S2 | Startup proxy verification only tries `example.com`; a provider blocking that single domain causes failure even though other HTTPS domains work. | `proxy_probe` vs `domain_probe_via` health. Contract 2. | Try example.com and gstatic in both verification and health. |
| AUD-012 | Fixed | TRAFFIC_LEAK | S2 | Reusing an Android proxy VpnService after reconnect does not reapply changed TunnelOptions (split apps/DNS/routes); stale VpnService config persists. | `BamdadVpnService.onStartCommand` running reuse ignores `TunnelOptions.configure`. Contract 2, 4. | Revision counter in TunnelOptions; restart forwarder/TUN when revision changes. |
| AUD-013 | Fixed | STALE_RECOVERY | S2 | `MainActivity.vpnCapturesAppTraffic` / socket binding use the Activity instance and return false when detached, even though app context exists. | JNI health/probe checks while activity destroyed. Contract 6, 8. | Use `appContext` fallback in JNI backing methods. |
| AUD-014 | Fixed | STALE_RECOVERY | S2 | `init_attached` `Error` snapshot does not clear native tunnel flags/stop stale Android VPN, so recreated activity can retain stale native/VPN state. | `init_attached` Error branch. Contract 7, 8. | Clear flags/stop stale services on attach Error; kill-switch rearm handles protection. |
| AUD-015 | Fixed | FALSE_GREEN | S2 | AmneziaWG/WireGuard polling can flap Connected -> Connecting if `getStatistics` fails transiently, and stale handshake after first success is not distinguished. | `AmneziaWgBackend.status()` uses current stats only. Contract 3. | Cache last observed handshake while state UP; reset on non-UP. |
| AUD-016 | Fixed | STALE_RECOVERY | S2 | Native Android API calls (`stopVpn`, `stopNativeTunnel`, `stopKillSwitch`, `startKillSwitch`) require an attached Activity and become no-ops after activity destruction, breaking background cleanup/health. | `MainActivity` companion `instance ?: return`. Contract 6, 7. | Use `appContext` fallback for background-safe operations; consent still requires Activity. |
| AUD-017 | Fixed (unit), residual manual app test | FALSE_GREEN | S2 | Desktop native OpenVPN app-level startup test still bypasses controller verification; no app-level regression covers server-pushed address. | `test-openvpn-native-tun.sh` direct sidecar/helper. Contract 3. | Add regression coverage/parse unit tests; keep manual app-level test listed. |

## Accepted residuals

- AUD-004: Android proxy TUN path cannot be probed from Bamdad's own UID
  while `addDisallowedApplication(packageName)` prevents core traffic loops.
  Keep the limitation explicit in docs/tests; process exit, tokenized ready,
  and forwarder failure cleanup are still enforced.
- AUD-005 residual: in allow-only split mode where Bamdad is excluded from the
  VPN, WireGuard/AmneziaWG use a traffic-stall watchdog; OpenVPN and IPsec rely
  on their protocol/DPD events rather than an application-level data probe.
- AUD-009: Desktop helper crash cannot be blocked without a privileged
  sinkhole helper. Desktop kill switch covers core failure while the helper
  TUN remains alive; helper failure is reported honestly as no longer blocked.
- AUD-017 residual: native desktop OpenVPN expected-address parsing is unit
  tested; an app-level full-tunnel test with a server-pushed address still
  needs a GUI/real-host validation pass.
