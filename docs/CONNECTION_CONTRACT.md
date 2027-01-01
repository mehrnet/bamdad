# Connection contract

`Connected` is a claim that **user traffic for the selected mode is actually
using the intended tunnel**. It is never inferred from a local listener or a
protocol state alone.

The UI may show `Connected` only while all applicable conditions hold:

1. **Current session.** Every asynchronous result, health failure, platform
   readiness signal, and error carries the monotonic Rust session id (or is
   rejected by an explicit phase/session check).
2. **Core path verified.** A real HTTPS request through the core's local
   SOCKS inbound succeeds, and the HTTP proxy inbound is verified when
   configured. DNS-only success through a fixed IP is a failure, not a green
   warning. Temporary desktop sidecar probes keep draining the sidecar stdout
   pipe until the process exits after reading `READY`, so probe teardown cannot
   kill the sidecar with SIGPIPE while the measured request is in flight.
   Generated Xray outbounds use the flat `settings` schema accepted by the
   bundled core (legacy custom outbounds are migrated before launch), and
   share-link parsing preserves V2rayNG-compatible WebSocket host/SNI,
   password, query and early-data handling.
3. **Platform capture is live.**
   - Android proxy: `BamdadVpnService` established its TUN, started the
     in-process hev-socks5-tunnel forwarder (`HevForwarder`), and reports ready
     with the current session token. A forwarder exit tears the service down
     and reconnects; it cannot be reused as live.
   - Android native: the backend reports a real protocol handshake/SA
     (`UP` for WireGuard/AmneziaWG requires a peer handshake; while connecting,
     an app-captured WireGuard/AmneziaWG profile is actively nudged with a
     tiny in-route UDP packet so an idle interface cannot stay yellow or time
     out without traffic), with profile
     transport flags (such as IPSec IPv6 transport and BYOD mode) passed to the
     actual protocol engine and every resolved WireGuard/AmneziaWG peer
     endpoint excluded from its tunnel `AllowedIPs`. WireGuard/AmneziaWG
     routes, DNS servers, and the single-peer full-tunnel kill switch are
     family-aware: a profile with no IPv6 interface address installs no IPv6
     route or DNS (leaving IPv6 unconfigured so Android rejects it instead of
     blackholing packets), and a single-peer full tunnel does not fall back to
     `allowFamily` for an unconfigured family. Bypass routes never exclude a
     configured tunnel DNS server, so DNS resolution always stays inside the
     tunnel. On API 33+ full-tunnel AmneziaWG uses an explicit `0.0.0.0/0`
     route plus `excludeRoute` entries. Periodic captured-path HTTPS health
     checks run when Bamdad's own traffic is captured (union coverage of the
     profile's full default route, including `/1` split-default routes and
     AllowedIPs, measured before endpoint exclusion or bypass subtraction while
     family-covering bypasses fail closed); when split tunneling excludes
     Bamdad, protocol/freshness checks cover the transport. The active selected
     native WireGuard/AmneziaWG profile is not probed with its own peer
     identity while connected, and conflicting userspace probes are rejected,
     because sharing that identity moves the server endpoint and blackholes the
     live tunnel.
   - Desktop system proxy (not tunnel mode): OS proxy enable succeeds before
     Connected, and on Windows it configures every WinINET connection (LAN and
     RAS/PPPoE/VPN connectoids), preserves user PAC/auto-detect flags, and
     sends the WinINET change notifications so running apps switch too. If OS
     proxy setup fails, apps are not routed and the attempt fails visibly.
   - Desktop TUN: the helper TUN and its loopback DNS relay are ready, every
     profile endpoint (all WireGuard peers, OpenVPN remotes, and proxy config
     outbound servers, not only the primary display endpoint) is kept outside
     the tunnel capture as a physical bypass, the OS
     route sends traffic into the TUN (verified against the actual
     helper/interface address, including server-pushed OpenVPN addresses), and
     system DNS resolves through the selected resolver and the core's hijacked
     DNS path. Core DNS upstreams point at the helper relay (preserving any
     configured non-53 ports), whose sockets bind to the physical interface so
     the core cannot loop its own DNS through the TUN. Core `freedom`/`direct`
     outbounds are bound to the physical interface in desktop tunnel mode (with an unbound Xray outbound/rule keeping the
     loopback relay reachable, and sing-box dynamic interface detection
     disabled) so direct rules cannot loop through the TUN; native OpenVPN
     hostname remotes are resolved before the helper takes over routes/DNS.
     Configured split routes or the full-tunnel default plus physical bypass
     routes are authoritative: sidecar control routes cannot widen capture or
     replace a bypass, and split tunnels keep their untouched system DNS
     instead of accepting sidecar control DNS. Split tunnels verify the
     helper's installed effective routes (after bypass subtraction, including
     live bypass updates) through the TUN source address, and fail if bypass
     subtraction leaves no effective route to verify. The helper atomically
     refreshes its state `route=` entries whenever dynamic bypass reconciliation
     changes the installed split routes.
4. **Split routing and bypasses are installed.** Route installation failures
   are fatal rather than silently partially configured. Bypass setup preserves
   existing exact host/connected routes instead of replacing and later deleting
   them, so stopping a tunnel cannot remove LAN or static host routing.
5. **IPv6 fails closed when the host has IPv6 connectivity.** Full tunnels
   must capture IPv6 or fail startup; health checks detect IPv6 leaving the
   physical interface. Split tunnels leave IPv6 on the physical path by
   policy. Android native tunnels that have no IPv6 interface address install
   no IPv6 route or DNS, so Android blocks IPv6 cleanly instead of capturing it
   into a blackhole or leaking it through `allowFamily`.
6. **Health monitoring is independent of UI attachment.** Android VPNs outlive
   the activity/UI; health failures stop the core/service and preserve the
   kill-switch state without requiring an attached Slint window.
7. **Cleanup is complete on every failure.** Core/helper/forwarder/VpnService
   processes, VPN slots, OS proxy, routes, DNS, and kill switches are restored
   or deliberately held according to the kill-switch setting. Stale desktop
   helper recovery waits for the elevated recovery helper to remove its state
   file (including through the Windows launcher handoff) before reporting
   success or failure. Through-tunnel
   health failures preserve an active desktop helper TUN across reconnect when
   the kill switch is enabled, just like core-process errors. On Linux/macOS
   the helper places each payload in its own process group and kills that group
   on stop, restart, or unexpected payload exit so a crashed sidecar cannot
   leave a protocol core holding the TUN descriptor or packet bridge.
8. **Connectivity/background policy is explicit.** Background Android sessions
   must not paint stale `Connected` state after a failure detected while no
   activity was attached. Events that cannot be posted while the Android
   event loop is parked are replayed on resume, the busy bar periodically
   reconciles against the session snapshot, and Activity resume republishes
   native status so a tunnel that finished connecting in the background cannot
   leave the visible bar on `Connecting…`. UI visibility is derived from the
   actual layout: Android phone Settings stacks all categories in one scroll,
   so log models sync whenever the visible Settings surface contains Logs, and
   update downloads enter a visible starting state immediately while serializing
   duplicate clicks and honoring pause/resume/cancel during preparation.
   Hidden surfaces do no background UI work: hidden log lines only update the
   buffer (with a cached per-line redaction) until the logs surface is shown,
   unchanged log revisions skip model rebuilds, and the sparkline animation
   thread sleeps until the Inspector graph is actually visible. Platform
   callbacks that mutate Slint state (including backup imports from Java's
   main thread) dispatch through the Slint event loop, and results arriving
   before the UI attaches are queued rather than silently dropped.
9. **Native callbacks are session-tokenized.** Android and desktop asynchronous
   responses must carry the session/generation that started them; newer
   attempts reject old status, error, consent, and forwarder events.
10. **Control/setup failures fail closed.** Helper DNS/route/address setup
   (including the desktop DNS relay), control-file acknowledgements, native
   tunnel address replacement, and Android native DNS/Android VPN option errors
   are fatal or explicitly corrected before `Connected` is shown; split/allow
   policies must not widen to unintended capture, including an allow-only
   selection with no effective app (empty or only Bamdad itself) or a bypass
   list that removes an entire routed address family.
11. **Kill-switch arming is acknowledged.** Android kill-switch requests carry
   a monotonic generation; start, establish, and revoke failures are reported
   to Rust and retried with bounded backoff while the sinkhole is still
   requested, and an external takeover is never mistaken for internal
   handover.
12. **Desktop reconnect does not drop capture.** When the DNS/route split and
   helper relay upstreams match and every existing helper bypass is still
   desired, a proxy reconnect keeps the helper TUN and a native OpenVPN
   reconnect replaces only the sidecar payload through the helper restart file;
   the TUN device, routes, DNS, and bypasses stay installed until the new
   sidecar is ready. If reuse is unsafe or the handoff fails after it starts,
   `LIVE` is invalidated and the helper is torn down before reporting the
   failure. When a normal tun2socks or native sidecar payload exits while the
   helper is healthy, the helper retains the TUN/routes/DNS and respawns it,
   and reports the exit so the supervisor reconnects without a physical fallback
   gap when the kill switch is enabled.

Desktop kill-switch scope: the desktop app can keep an existing helper TUN in
place across core restarts and native OpenVPN sidecar reconnects. If the privileged helper itself exits, the OS
restores physical routing; without a privileged sinkhole helper the app cannot
block traffic on its own. That residual is tracked explicitly rather than
reported as blocked.
