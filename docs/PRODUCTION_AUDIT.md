# Production audit

This is the working list of cross-platform production gaps that are not covered
by the normal release tests. It is intentionally concrete: a finding is only
closed when there is a test or a reproducible CI check for it.

## Unreleased (audit follow-up)

- **Android in-process tunnel forwarder.** Android proxy mode now uses
  `heiher/hev-socks5-tunnel` as an in-process JNI C library
  (`libbamdad_hev.so`, built by `scripts/fetch-android-hev.sh`) instead of the
  separate Go xjasonlyu/tun2socks subprocess. This removes a second Go runtime,
  its userspace netstack and the loopback process hop from every packet while
  keeping generation reuse, unexpected-exit handling and VpnService lifecycle
  behavior in `HevForwarder`/`HevTunnel`. The Android emulator protocol matrix
  validates all Xray and sing-box profiles through the new forwarder.
- **Xray generated routing skips local domain resolution.** Generated and
  temporary probe Xray configs now use `routing.domainStrategy: AsIs` instead
  of `IPIfNonMatch`. With only a private-IP direct rule, `IPIfNonMatch` forced a
  local DNS lookup through the core for every proxied domain just to route it;
  private-IP literals still go direct and port 53 still hits `dns-out`.
- **Windows system proxy applies to every WinINET connection.** The Windows
  path now calls `InternetSetOptionW(INTERNET_OPTION_PER_CONNECTION_OPTION)`
  for LAN and every RAS/PPPoE/VPN connectoid instead of only writing the
  top-level LAN registry values, preserves user PAC/auto-detect flags on
  disable, announces the change with WinINET refresh notifications for
  already-running applications, and verifies the LAN proxy flag stuck. The
  Windows CI core test carries a real WinINET request through the enabled
  proxy, and a Windows proxy-matrix job runs the Xray/sing-box protocol matrix
  (including Trojan WebSocket/TLS) on `windows-latest`.
- **Desktop tunnel DNS relay.** Tunnel-mode Xray/sing-box profiles route the
  core's DNS upstreams through a helper-owned loopback DNS-over-TCP relay whose
  outbound sockets bind to the physical interface (Linux high-metric physical
  default used only by `SO_BINDTODEVICE`, macOS `IP_BOUND_IF`, Windows
  `IP_UNICAST_IF`). The helper starts before proxy verification so system DNS
  and proxy-server bootstrap resolve instead of looping through the TUN; the
  namespace end-to-end test now sends real HTTP through the TUN and exercises
  DNS hijack plus relay resolution and cleanup.
- **Android split allow-only fail closed.** Shared `TunnelOptions.validateSplit`
  rejects empty/self-only allow-only selections in the proxy, OpenVPN, strongSwan
  and WireGuard/AmneziaWG paths instead of stripping app filters and widening
  capture; the debug UI smoke checks both rejection and a valid selection.
- **Android bypass fail-closed.** A bypass list covering a whole address family
  is rejected instead of building a VpnService/AllowedIPs set with no capture;
  active capture detection and native health probes use the effective,
  bypass-subtracted route set.
- **Android split-default capture detection.** Native backends now compute
  default-route coverage as a CIDR union (`0/1` + `128/1`, `AllowedIPs` splits)
  instead of checking only a literal `/0`, so full-tunnel strongSwan/OpenVPN/
  WireGuard health checks actually run; debug UI smoke validates the union and
  rejects partial routes.
- **Desktop DNS relay custom ports.** Relay upstream extraction now keeps
  non-53 DNS ports from profile Xray/sing-box server entries (including IPv6
  brackets) instead of silently forcing port 53.
- **Android IPSec transport flags.** `.sswan` IPv6 transport/BYOD flags are
  parsed and passed to strongSwan's `initializeCharon` in the correct argument
  positions.
- **WireGuard multi-peer endpoint exclusion.** Android WireGuard/AmneziaWG
  config preparation now subtracts every resolved peer endpoint (not only the
  last one per family) from `AllowedIPs`, so multi-peer profiles cannot route a
  peer handshake into the tunnel.
- **Multi-endpoint profile bypasses.** Endpoint bypass discovery now collects
  every WireGuard `[Peer] Endpoint` and OpenVPN `remote` server from a native
  profile, so secondary servers are also kept outside desktop full-tunnel
  capture and Android VpnService bypass lists.
- **Desktop native probe stdout drain.** Temporary WireGuard/AmneziaWG and
  OpenVPN probe helpers keep reading sidecar stdout until exit after `READY`,
  preventing `STATS`/log writes from killing the Go sidecar with SIGPIPE while
  the probe request is in flight.
- **Proxy config outbound endpoints stay physical in tunnel mode.** Endpoint
  bypass discovery now collects every proxy server from custom Xray/sing-box
  configs, so balancers, fallbacks, and multi-outbound configs cannot route a
  secondary server connection through the TUN.
- **Windows stale helper recovery waits for the elevated helper.** Recovery no
  longer treats the PowerShell elevation launcher's immediate exit as route/DNS
  restoration completion; it waits for the helper to remove its state file.
- **Helper payload process groups.** Linux/macOS helpers now isolate each
  payload in its own process group and kill the group when the payload exits
  unexpectedly, preventing orphaned OpenVPN cores from holding a TUN fd or
  competing with a respawned sidecar.
- **Existing host routes survive tunnel bypass setup.** Linux bypass setup now
  skips bypass CIDRs that exactly match existing routes, preserving connected
  and static LAN routes on teardown; macOS and Windows treat an existing exact
  route as preserved instead of replacing it or failing startup.
- **Desktop split route state refresh.** Linux/macOS/Windows helpers atomically
  rewrite their state `route=` entries when live bypass updates change the
  effective split routes, keeping controller verification, crash recovery, and
  `down --state` aligned with the installed routes.
- **Android native capture and bypass families.** OpenVPN/IPsec/WireGuard
  capture detection now uses pre-bypass, pre-endpoint-exclusion default route
  coverage so full tunnels with normal bypass/endpoint holes still run
  captured-path health checks; WireGuard rejects losing every AllowedIPs entry
  for a family and IPv4-only profiles skip IPv6 `excludeRoute`.
- **Desktop sidecar Custom DNS.** Live WireGuard/AmneziaWG sidecars now receive
  normalized `--dns`, matching the probe path and OpenVPN sidecar separator.
- **Native OpenVPN route authority and hostname remotes.** Desktop helpers
  ignore sidecar control route lines in configured/full modes so server pushes
  cannot widen split capture or replace a bypass; native OpenVPN hostnames are
  rewritten to pre-resolved addresses before the helper takes over DNS/routes.
- **Desktop tunnel direct-outbound loops.** Xray freedom/direct and sing-box
  direct outbounds are bound to the detected physical interface in desktop
  tunnel mode, and sing-box dynamic interface detection is disabled, so direct
  rules and Direct profiles cannot loop through the core's own TUN.
- **Desktop split-check and health-reconnect gaps.** Desktop split verification
  now fails when bypass subtraction leaves zero effective tunnel routes instead
  of reporting Connected vacuously, and a through-tunnel health failure keeps
  the helper TUN in place across reconnect while the kill switch is enabled.
- **Desktop DNS reuse key.** Tunnel-mode reconnect reuse now compares the
  helper relay upstream list as well as system DNS and split routes, so
  switching profiles with different profile DNS servers cannot silently keep
  the old relay resolver.
- **Desktop payload-exit kill switch.** Desktop helpers keep the TUN, routes and
  DNS when tun2socks/native sidecar payloads exit, respawn the payload, and
  report `tun.payload-failure`; the supervisor reconnects while retaining the
  TUN under kill switch instead of leaking to the physical route. Helper-crash
  itself remains the accepted AUD-009 residual.
- **Android Connecting-state and render responsiveness.** WireGuard/AmneziaWG
  connect now actively triggers the first real handshake so idle established
  tunnels do not sit in Connecting until traffic arrives; paused Slint event
  callbacks are queued and replayed on Activity resume, with snapshot/backend
  reconciliation while busy. Hidden logs no longer rebuild/redact every
  200 ms, hidden sparklines stop repainting at 20 fps, mobile blur shadows are
  disabled, timers are slower, version probes run off the UI thread, and
  launcher-accent binder updates run once per change off the UI thread.
- **Android profile-selection and notification hot paths.** Tapping a profile
  updates only the changed rows (not the whole Unicode/flag/country model),
  collapsed groups stop instantiating node rows and still refresh their ping
  header, hidden traffic ticks skip sparkline path formatting, and the VPN
  notification caches its channel/bitmap icon and skips identical updates.
  Network capability callbacks are deduplicated before crossing JNI.
- **Android logs visibility regression and empty state.** Log publishing now
  follows the actual rendered surface (`logs-visible`) instead of assuming only
  the rail Logs page; phone Settings renders all categories in one scroll, so
  entering Settings or resizing to the phone breakpoint syncs the log model,
  and an empty list shows a centered "No log entries yet" hint instead of a
  blank black box.
- **Update download feedback and phone header.** Clicking download/update now
  immediately enters a visible starting state with a spinner, serializes
  preparation with a generation guard, and honors pause/resume/cancel while
  release metadata is loading. The phone top bar shows the update pill beside
  the Settings title too, with compact labels on narrow widths.
- **Settings layout and centered update surfaces.** Desktop/tablet settings
  panels now hug their content height (up to the available workspace height,
  scrolling only when taller) instead of stretching to the bottom of the
  window. The About update banner is a centered, width-capped card with
  centered actions/progress and centered "Open-source licenses" control;
  preview screenshots cover starting/progress/paused/ready states and both
  phone and desktop About layouts.
- **Slint UI/background hot-path trimming.** Log publishing no longer schedules
  throttle timers or event-loop wakeups while the logs surface is hidden
  (opening Logs or phone Settings syncs once); a `LogState` ring keeps a
  per-line redacted cache in lockstep with the raw buffer, revisits only new
  lines, and skips rebuilding the Slint model when the revision is unchanged.
  Android resume uses the same visibility property, and the traffic sparkline
  animation now sleeps on a condition variable when the Inspector graph is
  hidden instead of posting 10 no-op event-loop callbacks per second. A single
  Slint `spark-visible` binding drives both path building and animation, each
  sparkline frame computes stroke and fill paths from one sample projection,
  toast countdown repaints at 30 fps instead of 60 fps, and the native probe
  conflict identity uses the WireGuard public key rather than extracting
  private key material.
- **Android AmneziaWG IPv6 and route handling.** IPv4-only AmneziaWG profiles
  with `::/0` in `AllowedIPs` no longer install a blackholing `::/0 -> tun0`
  route or leak IPv6 via `allowFamily`; the single-peer full-tunnel kill switch
  is preserved from the original profile config. API 33+ tunnels use an
  explicit `0.0.0.0/0` route plus `excludeRoute` bypass entries instead of
  large complement route tables. Native smokes verify `::/0` is unreachable and
  traffic flows with user-like settings.
- **Android native tunnel DNS stays in the tunnel.** Endpoint bypass discovery
  includes all profile endpoints and can collide with a tunnel DNS resolver
  (`1.1.1.1`); both OpenVPN (bypass/core excludes) and WireGuard/AmneziaWG now
  drop any bypass prefix that would exclude a configured tunnel DNS server.
  User-like smokes seed `1.1.1.1/32` bypass plus default DNS and assert DNS and
  HTTP work through the tunnel.
- **Active native WireGuard/AmneziaWG probe identity.** Periodic pings no
  longer probe the active selected native profile with its own peer key (which
  moved the server endpoint to the probe and stalled the live tunnel); Kotlin
  also rejects conflicting probe identities, and the AmneziaWG smoke server
  gives probes a distinct peer identity (`10.77.77.3`).
- **Trojan/WebSocket compatibility.** Bundled Xray-core moved from 26.11.9
  to 26.12.31 (with the 26.12 WebSocket early-data/dial fixes). Generated
  Xray outbounds now use the flat `settings` schema required by 26.12 instead
  of the removed nested `vnext`/`servers` shapes, and older custom configs are
  migrated in memory before launch. Share-link parsing now matches V2rayNG for
  full userinfo passwords (including colons), WebSocket `host` to SNI fallback,
  literal `+` query values, `insecure` aliases, `vcn`/`pcs`/`ech` TLS fields,
  and WebSocket `?ed=` early data (including sing-box transport fields). The
  proxy matrix includes a Trojan WebSocket early-data case for both cores.
- **Android backup import.** `nativeImportBackup` used to upgrade Slint's UI
  weak handle directly from Java's main thread, where it returned `None` and
  silently dropped the selected file before parsing. Imports now dispatch onto
  the Slint event loop, queue until a UI is attached, and report parse/JNI/
  picker errors through status, toast, and logcat. The document picker accepts
  all openable files because providers mislabel `.json` as
  `text/plain`/`application/octet-stream`; Android reads the file off the UI
  thread with a 16 MB cap. The Android backup smoke imports and confirms a
  sanitized 1.5 MB, 457-profile backup directly, verifies the same file is
  listed in the real document picker, then drives a file URI through the
  Activity-result read/parse/confirm path and verifies the persisted store.

## Fixed in v1.3.7

- **Subscription toasts** auto-hide after 2 seconds; the progress bar follows
  the same lifetime.
- **Twemoji path removed.** Profile names and the country flag use the bundled
  Noto Color Emoji font, so flags are consistent across LTR/RTL names.
- **Log redaction.** Logs shown in the UI and shared with "Share"/"Copy" have
  provider URLs reduced to `scheme://host[:port]/…`; tokens, paths and query
  strings are not exposed.
- **Raw log sharing** is a separate opt-in action with a warning dialog and a
  "Don't show this again" choice. The warning includes the session age.
- **Plain-HTTP subscription warning** before a remote `http://` subscription is
  added, with the same "Don't show this again" choice. Loopback URLs are
  exempt.
- **Stale system proxy cleanup** at desktop startup, so a crash while the OS
  proxy was enabled cannot leave it stuck after the next launch.
- **16 KiB audit** script: `scripts/verify-android-16k.sh <apk>`.

## v2.3.2

- **GitHub-hosted macOS runners with allocation fallback.** Native CI, release
  artifacts, desktop UI/E2E, OpenVPN desktop sidecar and self-update macOS jobs
  use GitHub-hosted `macos-15` arm64 runners again. The `runner-fallback`
  workflow detects hosted-runner allocation failures (cancelled jobs with no
  assigned runner), retries the run, and alternates to `macos-latest` for
  fallback attempts while keeping the `macos-15` matrix/image and artifact
  names unchanged. Uploaded artifacts use overwrite mode so retries cannot
  collide with artifacts from the failed attempt.

## v2.3.1

- **Data-path verification before Connected.** Proxy profiles keep the UI in
  Connecting/Reconnecting until a real HTTPS request succeeds through the core
  SOCKS and HTTP proxy inbounds; DNS-only failures are reported instead of a
  green warning. Desktop system-proxy mode waits for OS proxy setup to succeed,
  and tunnel mode waits for the helper TUN plus an OS-route/DNS traffic check.
  Periodic health checks cover both the core and the desktop TUN/DNS path.
- **Android platform handoff gates.** Proxy VpnService only reports ready after
  the TUN is established and tun2socks is spawned; unexpected forwarder exit
  tears down and reconnects instead of leaving stale Connected state. The
  no-leak sinkhole stays active until VPN consent is granted and is released
  only at the final handover.
- **Native tunnel health.** WireGuard/AmneziaWG stay Connecting until a real
  peer handshake; native Android OpenVPN/IPsec/WireGuard get periodic
  captured-path HTTPS health checks. VpnService route/DNS/options failures are
  fatal instead of partially configuring the tunnel. Experimental desktop
  native OpenVPN now has helper supervision and traffic health checks.
- **Failure cleanup and Windows supervision.** Synthetic failures, helper exits
  and Android forwarder/VpnService failures stop the core engine instead of
  leaving orphaned cores. Windows helper liveness checks the helper PID rather
  than trusting a stale state file.
- **Regression coverage.** Desktop UI e2e adds failed system-proxy and failed
  TUN-helper cases alongside the unreachable-proxy case; the Android WireGuard
  smoke adds a dead-peer test that must never report Connected.

## v2.3.0

- **Blacksmith macOS runners.** Native CI, release artifacts, desktop UI/E2E,
  OpenVPN desktop sidecar and self-update macOS jobs now use Blacksmith
  6-vCPU macOS 15 arm64 runners. The macOS 15 baseline is preserved while
  avoiding GitHub-hosted macOS queue starvation; Linux and Windows jobs remain
  on GitHub-hosted runners.

## v2.2.10

- **Split-tunnel no-leak hardening.** Desktop TUN helpers subtract profile
  endpoint, LAN and country bypass prefixes from split routes on Linux, macOS
  and Windows, including live bypass updates. Android never offers or lists
  Bamdad's own package for split tunneling, and selecting a split mode replaces
  native WireGuard/AmneziaWG Included/ExcludedApplications.
- **Runtime file privacy.** App data and runtime directories are tightened to
  owner-only (`0700`) on Unix; `profiles.json`, temporary core configs, OpenVPN
  probe configs/credentials and native probe configs are `0600`. Probe temp
  files are removed through RAII guards on every exit path, and existing stores
  are tightened on load.
- **Faster startup and handover.** The 450 ms Connecting floor is measured from
  the click, the 80 ms Android bypass debounce is gone, endpoint DNS answers
  are cached persistently (default 600 s TTL, configurable, clearable in
  Settings → Network) and resolved in the background on selection/import.
  Kill-switch handoff waits on the real VPN release predicate instead of a
  350 ms sleep; WireGuard/AmneziaWG release state is detected from GoBackend;
  OpenVPN and strongSwan push state changes through observers instead of
  polling.
- **Desktop helper and probe responsiveness.** Desktop helpers publish ready
  state only after spawning their sidecar; helper/app polling was tightened and
  fixed settle sleeps were removed. Desktop tunnel startup resolves only the
  selected profile synchronously and live-adds background bypass updates. The
  desktop network watcher polls every second; user/exit-IP refreshes wait on
  teardown with short bounded polling; proxy probes use shorter bounded
  timeouts; profile persistence debounces for 25 ms instead of 120 ms.
- **Release gating and CI runners.** GitHub release publication requires every
  desktop matrix job and Android to succeed. Native CI and release macOS arm64
  jobs use Blacksmith 6-vCPU macOS 15 arm64 runners, keeping the macOS 15
  baseline while avoiding GitHub macOS runner queue starvation;
  native CI unit-tests split CIDR subtraction and exercises split bypass routes
  in the helper namespace smoke.

## v2.2.9

- **Network-aware reconnect policy.** Android `NetworkCallback` and desktop
  network watchers report connectivity to the engine, pausing automatic
  reconnects while offline with a `Waiting for network…` status and resuming
  without consuming retry attempts. Backoff uses configurable exponential
  delays with positive jitter (default maximum 30 seconds, Settings → Network →
  Reconnect max delay, validated `1..=3600`), and the retry budget resets only
  after 30 seconds of stable connection. Permanent authentication, credential,
  certificate, unsupported-protocol, invalid-config, and permission failures
  stop automatic retrying.
- **Serialized connection state machine.** Replaced legacy `STARTING` /
  `SWITCHING` atomics with a single serialized `ConnectionMachine`, monotonic
  session identifiers, phase guards, and a bounded 64-entry transition history
  exposed in diagnostics. State transitions emit structured `transition:`
  logs, including Android logcat output.
- **Health checks and hysteresis.** Added periodic through-tunnel SOCKS health
  checks with 3 consecutive failures / 2 consecutive recoveries hysteresis and
  an `example.com:443` probe with `1.1.1.1:443` fallback.
- **Retry ownership and process supervision.** OpenVPN and strongSwan now have
  a single retry owner in Rust: native backends report terminal states
  (`CHILD_SA_DOWN` and OpenVPN transport loss) and coordinate automatic retry.
  Android `TunnelService` supervises backend disappearance and unexpected
  service destruction; desktop TUN supervision checks helper and sidecar
  process health. Desktop TUN is preserved across reconnect gaps when the kill
  switch is enabled.
- **Regression coverage.** Added unit tests for the connection machine, health
  hysteresis, backoff/jitter, stable-budget reset, permanent-error
  classification, and settings validation; extended the OpenVPN reconnect
  smoke and native CI matrices to cover the hardened flows.

## v2.2.8

- **Reconnecting state and recovery.** Added a `Reconnecting` state across
  core, Android notifications/localization, and desktop status text. OpenVPN
  and IPSec transport drops report Reconnecting while recovering, and
  unexpected drops after an established connection auto-retry with backoff.
  Deliberate disconnects, startup failures before the first connection, and
  external VPN takeovers do not auto-reconnect.
- **Configurable reconnect budget.** Raised the default automatic reconnect
  budget to 30 attempts and added Settings → Network → Reconnect attempts.
  `0` retries until the user disconnects; invalid values are rejected and
  existing stores default compatibly.
- **Reconnect smoke coverage.** Extended the Android OpenVPN reconnect smoke
  to assert the Reconnecting state, and covered reconnect policy, configurable
  limits, unlimited retries, settings defaults, and Persian translations in
  unit tests.

## v2.2.7

- **ZIP 9 migration.** Upgraded `zip` to 9 with deflate-only features, adapted
  to fallible decoded entry names in ZIP import and the Windows updater, and
  added updater archive extraction tests for safe extraction and unsafe-path
  rejection.
- **ureq 3 migration.** Upgraded `ureq` to 3 with an explicit pure-Rust ring
  TLS provider, webpki roots, gzip, and SOCKS proxy support. Shared agent
  configuration disables implicit environment proxies, uses `socks5h://` to
  keep remote DNS resolution, and migrated headers, bodies, timeouts, and
  response status handling across updates, subscriptions, and probes.
- **Android toolchain modernization.** Upgraded AGP to 9.5.1, Gradle to
  9.6.0, and built-in Kotlin with KGP 2.5.0; removed the incompatible
  `kotlin-android` plugin, raised compileSdk to 37.2 and build-tools to 36.0.0,
  and updated CI SDK/Gradle setup. Also refreshed AndroidX annotation,
  collection, core, coroutines, and zip4j to current stable releases.
- **Validated release matrix.** Native CI, desktop live probes, self-update
  handoffs, release dry-run Android APKs, and the full Android emulator smoke
  matrix were exercised after the migrations.

## v2.2.6

- **Android native string localization.** Dialogs, pickers, toasts, package
  installer errors, notification channels/statuses, and kill-switch text now
  use Android string resources with Persian translations. Kotlin native UI
  follows the same resolved app language as Slint (including explicit language
  choices) through a localized resource context.
- **Localized update download text.** Update progress, pause/retry, checksum,
  install-ready, and update-failure messages now use the shared Rust catalog.
- **Desktop text size setting.** Appearance now offers Default / Large / Extra
  large text scaling, persisted in settings, multiplied with Android system
  font scale, and treated as device-local during backup import.
- **Audit cleanup.** Recorded that Android crash diagnostics already capture
  uncaught exceptions and previous `ApplicationExitInfo` reasons (ANR, native
  crash, low memory) into the opt-in local diagnostics export.

## v2.2.5

- **OS-following UI localization.** Settings now has a Language selector with
  **System** as the persisted default (`system`) plus explicit bundled
  languages. In System mode the ordered OS preferred locales are resolved to
  the best bundled catalog with English fallback; explicit choices override
  the OS.
- **Bundled Slint catalogs.** Slint UI strings use `@tr()` and `.po` catalogs
  bundled at build time. Added a Persian (`fa`) catalog covering navigation,
  profile/settings chrome, dialogs, probe buttons, subscription expiry and
  Rust status/toast/dialog messages, with missing entries falling back to
  English.
- **Live locale changes.** Android handles locale/layoutDirection in
  `onConfigurationChanged` and notifies Rust, which reselects the catalog and
  rebuilds translated profile models/status. Windows/macOS poll OS preferred
  UI languages while System is selected; Linux rereads the locale environment
  at launch. Explicit language choices are stored in `AppSettings` and remain
  fixed across OS changes.
- **Locale screenshot coverage.** Desktop UI CI captures Persian settings and
  profile screens from the OS locale environment, an unsupported-locale
  English fallback, and a live in-app switch to Persian through the language
  selector.

## v2.2.4

- **Update pill progress shape.** The header update badge fill now follows the
  capsule's rounded left side with a straight vertical progress edge instead of
  a separate rounded pill; it no longer depends on parent clipping, which the
  software renderer does not round.
- **Updates through VPN/proxy connections.** Update checks, checksum fetches,
  and asset downloads now try the active local HTTP proxy, then its SOCKS5
  inbound, then direct. The Android switch path no longer clears the new
  session's local proxy port when the old session emits `Stopped`, and proxy
  errors are included in the download failure message.
- **Desktop sidecar updates.** WireGuard/AmneziaWG and OpenVPN sidecars prefer
  IPv4 in their gVisor netstack when the tunnel has an IPv4 address, and HTTP
  CONNECT dialing is bounded by the sidecar's dial timeout, preventing
  dual-stack AAAA attempts from stalling downloads.

## v2.2.3

- **AmneziaWG/WireGuard probe config preservation.** Endpoint bypass routes
  no longer strip profile `DNS` or per-app split lines from a WireGuard/AmneziaWG
  config; app-wide DNS and split settings only override them when explicitly set.
- **Dual-stack probe dialing.** The gVisor userspace probe now prefers IPv4
  when the profile has an IPv4 tunnel address, avoiding multi-second IPv6 dial
  stalls on IPv4-only servers, and falls back to two public resolvers when the
  config has no DNS.
- **Probe socket protection.** Probe sockets ask the live `VpnService` to
  protect them first (using the exact underlying network Android selected) and
  only then fall back to a validated non-VPN physical network.
- **Production probe regression coverage.** The Android AmneziaWG smoke now
  exercises the production Rust probe path with a dual-stack profile while the
  live tunnel is up; native probe start/measure failures are logged and the UI
  probe timeout is 15 s.

## v2.2.2

- **OpenVPN TCP keepalive cap.** On Android, the OpenVPN 3 client now sends
  data-channel keepalives at least every 2 s even when a server pushes a longer
  ping interval, so mobile networks and middleboxes that close an idle TCP
  transport no longer cause a 6 s connect/drop/reconnect loop. A connect
  watchdog also no longer aborts a native tunnel that already reached Running
  once and is reconnecting.
- **OpenVPN probe isolation.** Probing an OpenVPN profile no longer shares the
  live OpenVPN core's teardown path: the ping planner skips OpenVPN profiles
  while a native OpenVPN tunnel is active, and `OpenVpnProbe` refuses to start
  while `OpenVpnService` owns the native core. A live service also abandons a
  racing in-flight probe before attaching.
- **Accurate user vs exit IP.** Local user-IP lookups are rejected while a
  tunnel/connection is active or tearing down (`vpnSlotBusy` checks all Android
  VPN services), and stale results are dropped by session before caching or
  painting the Inspector.
- **AmneziaWG probe routing.** Android VpnService endpoint bypasses install
  numeric profile endpoints synchronously (hostnames are awaited up to a bounded
  timeout before the VPN is built), and the Go userspace probe's UDP sockets are
  bound to the physical network through `Network.bindSocket`, so probes stay
  off a live OpenVPN/AmneziaWG tunnel.
- **Bound native JNI log bursts.** Native Kotlin/OpenVPN log lines are
  rate-limited before entering the Slint event loop, with suppression counts
  instead of unbounded UI events during reconnect/certificate floods.

## v2.2.1

- **Proxy-aware update traffic.** Update checks, checksum fetches and asset
  downloads try the active local HTTP proxy inbound first and fall back to a
  direct request when GitHub is only reachable through the selected profile.
- **Live connected-probe bypass updates.** The desktop helper control protocol
  accepts `bypass CIDR` commands on Linux, macOS and Windows, so profiles added
  or edited while connected get their server endpoint kept on the physical
  route before probing. Android shows an explicit reconnect notice because an
  active VpnService route set cannot be changed in place.
- **Probe results stream individually.** Individual probe tasks (custom JSON,
  Shadowsocks, active proxy, native and OpenVPN profiles) now publish each
  result as soon as it finishes instead of holding the whole batch until the
  slowest task completes.
- **Android UI responsiveness while connected.** Android tun2socks now runs at
  warn level, verbose transport lines are filtered, and core/tun2socks log
  bursts are bounded before they reach the Slint event loop. Profile-endpoint
  bypass DNS resolution moved off the UI/Java main thread into a coalesced
  background refresh, and custom configs are normalized to warning/warn log
  levels. Added an engine log-burst unit test and Android smoke assertions for
  info-log floods and connected ANRs.
- **Connected-probe and self-update CI e2e.** Added `e2e-connected-probe.sh` to
  connect through desktop tunnel mode and ping another config while the tunnel
  stays up, plus `self-update-e2e.yml` to run the real updater handoff against
  an extracted previous release with success, post-swap rollback and corrupt
  staged-binary refusal checks.

## v2.2.0

- **Transactional desktop self-update.** Desktop **Install update** now stops
  the active tunnel/core/sidecar and restores the OS proxy before handing off to
  a detached updater. The helper waits for Bamdad to exit, verifies the staged
  binary reports the requested version, replaces files with rollback, and
  relaunches. Linux uses a file-level transaction that preserves unrelated files
  in shared directories; macOS downloads the app tarball and swaps the `.app`
  bundle with an `osascript` administrator fallback; Windows uses a silent Inno
  Setup update for installed copies and a transactional PowerShell swap for
  portable zips. Results are reported on the next launch and logged in
  `updates/update-apply.log`.
- **Probing while connected.** Removed the blanket ping skip for active desktop
  TUN and Android native VPN states. All saved profile endpoint addresses are
  kept on the physical route in the active tunnel's bypass configuration so
  temporary probe cores and userspace netstack sidecars can measure other
  configs without dropping or looping through the live connection; the active
  proxy profile continues to use the live SOCKS listener. Added shell/PowerShell
  updater transaction and rollback tests in CI.

## v2.1.3

- **Profile header update pill.** A dedicated blue update button sits directly
  after the Profiles title on desktop/tablet and in the phone top bar (compact
  labels on narrow phones). It starts the download, shows determinate progress
  and pause/resume/retry states in the same spot, and changes to
  **Install update** once the checksum passes. Detailed pause/cancel/release
  controls remain in Settings -> About.
- **Country flags in profile names.** Country flag emoji are parsed from
  profile, group, and inspector names and rendered from the bundled flag atlas,
  so they work on every renderer and keep correct RTL placement. Other emoji
  use the bundled desktop outline emoji font (flattened for Slint's software
  text renderer) or Noto Color Emoji on Android.
- **Bundled font priority.** Registration now always ensures the in-memory
  bundled families exist even when a system font shares their name, and names
  with Farsi/Arabic or mathematical letters explicitly select Vazirmatn or
  Noto Sans Math. CI captures cover flag, Farsi, math, and emoji profile names
  plus the header update states.

## v2.1.2

- **Android self-update restored (standalone build).** The APK asset selection,
  `REQUEST_INSTALL_PACKAGES`, FileProvider update path, and Kotlin package
  installer intent are back. Android now shares the resumable download manager
  with desktop: progress, pause/resume/cancel/retry, Range resume across
  launches, back-off retries, SHA-256 verification, then "Install now".
- **Play Protect note.** This restores the same self-APK-install pattern that
  triggered the scanner warning in 2.0.10/2.1.0. There is no reliable way to
  self-install APKs without that permission on Android. For a Play-distributed
  build, use a separate flavor without `REQUEST_INSTALL_PACKAGES` and Play
  Store updates; keep this self-update path only for the direct APK build.
  Risk-reduction: explicit user consent, no silent install, HTTPS + SHA-256,
  system package installer only, stable release signing.

## v2.1.1

- **Play Protect warning fixed.** 2.0.10/2.1.0 added
  `REQUEST_INSTALL_PACKAGES`, `FileProvider` update paths, and an Android APK
  package-installer intent. Google Play Protect flags that combination as a
  self-updating APK installer. Android builds no longer request the permission
  or contain the APK installer; Android update checks open the release page
  for a user-installed browser download. Desktop self-update remains in-app.
- **Resumable update downloads (desktop).** The About update card now exposes
  Download, Pause, Resume, Cancel, Retry, and Install actions with a progress
  bar and byte/percent text. Downloads use HTTP Range requests, retry network
  failures with exponential backoff (up to six attempts, 2-30 s), verify
  SHA-256 on completion, persist state in `update-download.json`, and resume
  automatically on next launch unless the user paused or cancelled.
- **Checksum-verified installs.** Windows setup, macOS DMG, and Linux portable
  replacement remain; Android opens the browser release page.

## v2.1.0

- **First self-updatable release.** No functional changes from 2.0.10; this
  version exists so 2.0.10 clients can exercise Settings → About → Check for
  updates and download/verify/install 2.1.0 through the new self-update path.

## v2.0.10

- **Update checks every 2 hours.** The 16-slot stagger is now 7.5 minutes per
  slot (derived from the last hex digit of the local `x-hwid`).
- **Manual update checks and self-update.** Settings → About has a
  "Check for updates" button. When a release is available it offers
  "Download and install": the matching platform asset is downloaded from
  GitHub, verified against the release `SHA256SUMS`, then opened in the native
  installer path — Windows setup, macOS DMG, Android package installer, or a
  portable Linux replacement helper that restarts the app.
- **Floating island height.** The connection on/off island matches the
  connection bar height on phone (64 px) and tablet (62 px).
- **Rail drag handle.** The left rail has a dedicated top drag strip in
  addition to its background move area, and is movable regardless of window
  frame mode, including short tablet windows.
- **Font registration recovery.** Bundled fonts are registered before the
  Slint window is created and are re-checked against the shared font
  collection instead of a process-wide one-shot guard, so flags/custom fonts
  survive close/reopen and activity recreation.

## v2.0.9

- **Opening position.** The first list paint expands the group that owns the
  saved selection, computes the selected row's center, and scrolls the list so
  that config starts centered. The saved selection is no longer hidden inside a
  collapsed subscription.
- **Android font scale.** `Configuration.fontScale` is passed into Slint and
  multiplied through the theme font tokens and text sizes. Layout cards grow
  with the text; no desktop text-size API is available through winit.
- **Left rail drag.** The rail background is a window-move area behind the
  navigation controls, so wide/short custom-frame windows can be moved from the
  empty rail area, not only a 44 px top strip.
- **About footer.** The phone Settings scroll has a 40 px bottom safe inset and
  no vertical-stretch spacer, so the final About/license row can scroll clear of
  the Android navigation area.
- **Floating connect island.** The on/off control is a separate rounded island
  beside the connection bar (phone and tablet) with its own shadow. The bar now
  shows "Disconnected" when idle instead of an empty strip.
- **Staggered update check.** Once per 6-hour window, but each install uses one
  of 16 slots selected by the last hex digit of its local `x-hwid` (22.5 min
  apart). The checker reads GitHub's latest release, compares versions, shows a
  toast, and adds a Release-page button to About. Checks are skipped in preview
  builds and can be disabled with `BAMDAD_DISABLE_UPDATE_CHECK`.

## v2.0.8

- **Phone bar depth without a backdrop pass.** A single 148 px linear-gradient
  scrim fades the list into the background behind the floating connection bar,
  and the bar's phone-only drop shadow is deeper. This gives the frosted
  separation effect without reading or blurring the framebuffer each frame,
  which would be expensive on mobile GPUs. Tablet and desktop keep the lighter
  shadow.

## v2.0.7

- **Phone uses the full screen again.** The profiles list is full-bleed with
  no outer floating pane on phone. The connection bar is now a floating pane
  over the bottom of the list, with a 96 px scroll inset so the last config can
  move above it. Tablet keeps its separate Profiles pane and bar.
- **Phone Settings is full-width.** The workspace gutter returns to zero on
  phone, so Settings cards use the full width minus their normal 16 px content
  padding.

## v2.0.6

- **Phone layout matches tablet.** The profiles list is now wrapped in the same
  floating pane as tablet, and the phone workspace uses a 16 px outer gutter.
  The connection bar sits below on the same outer edge, so Profiles and the bar
  read as two aligned floating panes instead of a content-sized list with a
  cut-off gap. Group cards remain inset inside the Profiles pane.

## v2.0.5

- **Persistent logs on every platform.** The bounded `bamdad.log` tail is no
  longer Android-only; Linux, macOS, and Windows keep the same rolling file,
  and every diagnostics export includes it. A UI crash or process kill no
  longer leaves the next export with an empty log section.
- **Richer panic records.** Rust panic entries now include the panicking
  thread name and are capped/rotated, so repeated crashes cannot grow
  `crash.log` without bound.
- **Remaining native-crash gap.** Rust panics and sidecar exits are captured,
  and Android records OS exit reasons. Hard native faults on desktop
  (SIGSEGV/access violation) still rely on the OS crash reporter; adding
  minidumps is the next step if we want those attached to diagnostics.

## v2.0.4

- **Android crash diagnostics fixed.** The old Handler-based ANR watchdog was
  removed: Slint's native activity loop keeps the Java main looper in
  `nativePollOnce`, so the watchdog produced false "UI thread blocked"
  entries every minute and flooded `crash.log`, hiding real failures. The app
  now records uncaught Java/Kotlin exceptions and Android's own
  `ApplicationExitInfo` reasons (ANR, Java/native crash, low memory, freezer)
  instead.
- **Diagnostics show both ends of the crash log** (first and last 80 lines)
  and include a bounded persistent Android log tail, so a crash followed by a
  process restart no longer exports empty logs.
- **Geo assets no longer block startup.** `geoip.dat`/`geosite.dat` are copied
  on a background thread after the activity is created instead of before
  `super.onCreate`. The Android smoke workflow now has an API 36 startup-ANR
  test that simulates a 20 s copy; it must open Settings and leave
  `dumpsys activity lastanr` clean.

## v2.0.3

- **Theme-aware map.** Ocean, land, coastlines, grid, hop cards, the map
  backdrop, and the zoom chrome now use theme surfaces, borders, and the
  active accent instead of hard-coded navy values. Land uses `surface-3` so it
  stays legible in every accent and in light mode.
- **Header controls swapped and simplified.** Collapse/expand is back before
  the subscription name and refresh moved to the usage row. Both are
  borderless icon buttons with the same 22 px footprint, matching the profile
  `...` menu.
- **Phone layout alignment.** The connection bar now uses the same 16 px side
  gutter as the profiles list, so the bar and cards share one width.
- **Log timestamps.** Every UI/export log line is prefixed with local
  `HH:MM:SS`, making copied logs easier to correlate with provider events.

## v2.0.2

- **Subscription header cleanup.** The refresh arrow and the expand/collapse
  chevron share one aligned column; the reset text is gone; expiry reads
  "60 Days Left". The refresh control becomes a smoothly rotating arc while
  the subscription updates, and the old loading strip is removed.
- **Connection bar.** The state line now starts at the left edge because the
  hidden connected-stats block no longer participates in layout. The eye
  reveal action was removed; addresses stay masked in the bar.
- **Phone Settings close.** The Settings header uses a back chevron instead of
  a second X, leaving one actual close button next to it.
- **Split tunneling is Android-only.** Desktop builds no longer show a
  per-app split-tunneling control that the platform cannot honor.

## v2.0.1

- **Two-row subscription card.** A refresh button now sits before the
  subscription name; the expand/collapse chevron moved below it onto the
  usage/expiry/links row. The refresh button turns into a spinner while the
  subscription updates, replacing the progress strip that overlapped the
  profile content.
- **Reset countdown fixed.** `reset_day=15` queried at 2026-12-13 15:09 UTC now
  reads "Resets in 1 day" (33 hours) instead of counting two calendar dates.
- **Better provider/support icons.** `profile-web-page-url` uses the information
  icon; a Telegram support URL uses a Telegram glyph, and other support links
  use a link icon.
- **Announcement link icon.** The announcement card's "Open" text button is now
  a vertically centered link icon.
- **Profile endpoints are masked.** Config lists and the connection pane hide
  the last label/octet (`example.ir:1234` → `example.***:1234`,
  `91.107.162.214:51820` → `91.107.162.***:51820`), including IPv6.
- **Animated connection steps.** Connection-bar status changes rise from the
  bottom while the previous step fades upward.
- **One close button in Settings.** The Windows frame code now inspects the
  native Win32 caption before changing decorations, so a persisted custom frame
  cannot leave the title-bar close behind next to the in-app close. Only a real
  mismatch triggers `set_decorations` plus the surface nudge.

## v2.0.0

- **Windows custom frame repaints correctly.** The decorated/frameless state
  is now tracked, so launching with a custom frame no longer re-applies
  `set_decorations` to an already-frameless window. A real frame change nudges
  the client surface by one pixel and requests a full redraw, which clears the
  stale strip some Windows GL drivers left behind.
- **Country flags render everywhere.** Regional-indicator emoji do not form
  flags on Windows, so the route cards now crop from a bundled flag atlas
  (252 ISO flags, generated by `scripts/build-flag-atlas.py`). Legacy codes use
  a compact code badge instead of an empty box.
- **The connection button can cancel.** While connecting or switching, the
  square keeps the stop glyph and accepts taps; only the 700 ms accidental
  double-tap guard remains.
- **No pointless close prompt.** Closing with no active or pending connection
  exits immediately. Dialogs are content-sized instead of using fixed heights,
  so short text no longer floats in a tall card.
- **One close control per layout.** Phones and tablets place the same red
  header button in the profiles header; desktop places it in the right pane.
  The floating duplicate controls are gone.
- **Relative subscription dates.** Expiry shows whole hours or days (never
  months/years), and resets read "Resets in 29 days" (or "Resets today").
- **Announcement links.** The announcement card owns an explicit "Open" button
  next to its label, using the provider's announce URL.
- **Accurate WireGuard/AmneziaWG transfer counters.** The sidecar counts
  decrypted IP bytes at the netstack TUN boundary instead of the device UAPI's
  encrypted-packet counters, matching the payload totals users see elsewhere.
  The GO sidecar unit test and the Linux tunnel smoke assert direction and
  per-poll deltas.

## v1.9.10

- **Portable Windows zip is reliable.** `Compress-Archive` failed when an
  antivirus scan briefly held a freshly downloaded core, and the release was
  published without the portable zip. Packaging retries four times, requires a
  non-empty archive, and runs the binary smoke after packaging instead of
  before. This release also carries the 1.9.9 profile-list, announcement,
  expiry and frame-control changes.

## v1.9.9

- **Subscription list polish.** The group header keeps a visible quota track,
  `used / total` with the reset date on the same line, and a relative expiry
  ("22 days", "3 months"); unlimited quotas show an infinity glyph instead of
  "Unlimited Data", and there is no "Never Expires" placeholder. The refresh
  interval moved from the listing into the Modify profile/subscription dialog,
  which shows the provider's default in the placeholder.
- **Announcements** are labelled and shown inside their own subscription
  group, above that group's configs, with the announcement URL clickable.
- **One close button.** The duplicate in-app close at the tablet breakpoint on
  custom controls was removed; the floating window control (or the system
  title bar) is the only one.

## v1.9.8

- **Subscription metadata in the profile list.** Traffic bar, used/total,
  expiry, monthly reset date, refresh interval and provider/support links now
  live in each subscription group header; provider announcements appear as a
  single card above all configs. The Inspector keeps only the profile, traffic
  and route panes.
- **Live window-frame switching.** The window frame toggle now flips the native
  decorations immediately through the winit window instead of restarting the
  app, so custom controls no longer appear together with the native close
  button.
- **Lockfile.** Added the `i-slint-backend-winit` edge activated by the winit
  accessor feature.

## v1.9.7

- **Windows OpenVPN crash fixed.** The package picked the first Visual C++
  redistributable found on the build machine (14.29) while the core was built
  with the 14.52 toolset. Creating the OpenVPN client then crashed inside
  `MSVCP140.dll`'s mutex code. The packager now selects the newest
  redistributable and fails when it is older than the core's linker version;
  the Windows OpenVPN smoke runs against the bundled runtime instead of the
  runner's System32 copy.
- **No console flashes on Windows.** The Xray/sing-box version probes (four
  process starts at launch) are hidden and cached, and the theme registry query
  is hidden. Restarting to apply a window frame no longer flashes terminals.
- **Device telemetry headers.** Subscription requests send `x-hwid` (persistent
  installation id), `x-device-os`, `x-ver-os` and `x-device-model`; the default
  User-Agent includes the OS version.
- **Subscription metadata.** Response headers and leading `#key: value` body
  comments are parsed (headers win), including `announce`, `announce-url` and
  `reset_day`. The Inspector shows Unlimited Data / Never Expires without
  bogus zero values, a clickable announcement banner, the monthly reset date
  (clamped for February and short months), provider/support links and the
  refresh interval. The edit dialog can override the interval, and due
  subscriptions refresh after startup.

## v1.9.6

- **OpenVPN crash diagnostics.** The Windows OpenVPN core installs an
  unhandled-exception filter that reports the exception code, the faulting
  module and offset, and a short module stack to stderr and
  `%TEMP%\bamdad-ovpn-crash.log`; the MSVC build keeps a linker map so an
  offset can be resolved to a function.
- **Instant disconnect feedback.** Disconnect paints the final bar state
  before the engine reaps the child, and the transient engine "Stopping" event
  no longer flips the button back to a busy state.
- **Window frame on Windows.** Appearance → Window frame restarts Bamdad
  (winit cannot add or remove a native frame on a live window) and refuses
  while a session is active. The extra in-app close control is hidden whenever
  the system frame is in use.
- **Add from clipboard on desktop.** Clipboard reading was stubbed out for
  non-Android builds; it now uses arboard like the copy path.
- **Subscription metadata.** `Profile-Title`, `Profile-Web-Page-Url`,
  `Support-Url`, `Profile-Update-Interval` and `Subscription-Userinfo` are
  parsed (UTF-8 `base64:` values decoded, non-HTTP links rejected), stored per
  subscription and shown in the Inspector: provider title, traffic bar,
  expiry, update interval, provider page and support link. Subscriptions whose
  update interval has elapsed refresh once after startup.

## v1.9.5

- **Instant disconnect.** The engine polls the shutdown signal while it waits
  for a sidecar's readiness port, so cancelling a connection stops immediately
  instead of after the 120 s timeout. Unix cores get a 400 ms SIGTERM grace
  before a hard kill, and Windows kills immediately.
- **Installer closes Bamdad.** Setup force-closes every process whose
  executable lives under `{app}` (the app, bundled cores and the tunnel
  helper) before replacing files, then continues; the uninstaller does the
  same.
- **No Windows console window.** `bamdad.exe` is now a GUI-subsystem binary,
  and every console child (Xray/sing-box, the WireGuard and OpenVPN sidecars,
  the OpenVPN 3 core, probes, `netsh`/`reg`) is created with
  `CREATE_NO_WINDOW`.
- **Windows window rendering.** New Windows stores default to the native
  window frame and existing stores migrate once; the window opens at a size
  that fits the screen, resize redraws are forced, and a frame change is saved
  for the next launch instead of reconfiguring a live window.
- **Subscription User-Agent.** Subscription requests send
  `Bamdad/<version> (<OS>)` (Android, Windows, macOS, Linux) by default, with
  an override under Network → Custom Subscription UA.
- **AWG/OVPN subscriptions.** `awg://`/`wg://` and `ovpn://` URIs build native
  profiles (AmneziaWG obfuscation parameters, inline OpenVPN credentials,
  fragment names). Subscription bodies are detected instead of relying on
  `?format=`: plain links, base64 links, JSON config arrays, and the hybrid
  `{"links": …, "xray": …}` object all work. SIP003 shadowsocks plugins such as
  v2ray-plugin render through sing-box.

## v1.9.4

- **Windows OpenVPN is exercised end to end.** The OpenVPN desktop workflow
  installs the official OpenVPN server on a Windows runner, starts a `dev tun`
  server on a generated PKI, serves HTTP from the tunnel address, and completes
  requests through `bamdad-ovpn.exe` over both SOCKS5 and the HTTP proxy. The
  Windows userspace backend is no longer build/package-only coverage.
- **OpenVPN failures explain themselves.** The sidecar now logs every core
  event, the core version, its exit status, and a hint for Windows loader codes
  (`0xC0000135` missing DLL, `0xC0000139` missing export, `0xC000007B` wrong
  architecture). A `--version` probe before connecting turns a missing Visual
  C++ runtime into an explicit message instead of "did not connect".
- **Fast failure.** The engine stops waiting for a sidecar's readiness port as
  soon as the process exits, instead of leaving the UI in "connecting" for the
  full 120 s timeout.
- **Packet bridge.** The `BAMDAD` handshake datagram is filtered before the IP
  version check ('B' looks like an IPv4 version nibble), and multi-line core
  logs are emitted one record per line.

## v1.9.3

- **WireGuard/AmneziaWG HTTP proxy.** The desktop WG sidecar now serves the
  mixed HTTP proxy on the configured HTTP port, matching Xray/sing-box and
  OpenVPN. The Windows single manual proxy and the macOS/Linux web proxy
  settings no longer point at a closed port. The desktop WG smoke asserts
  `proxy-http=204` through the sidecar.

## v1.9.2

- **OpenVPN hardening.** Credentials move to a mode-0600 file instead of argv;
  static challenges are detected; `auth-user-pass` file references are inlined
  for ZIP imports; `auth-retry` is supported; TAP profiles are rejected with a
  clear message; TCP transport, rekey, and a reconnect with a different tunnel
  subnet are covered by CI.
- **Windows OpenVPN ships.** The userspace sidecar now builds with the MSVC
  toolchain, bundles the Visual C++ runtime DLLs next to the sidecar, and is included
  in the Windows installer/portable zip. The release workflow builds it and the
  package smoke starts both binaries.
- **Native TUN groundwork.** The helper passes a kernel TUN to the official
  OpenVPN 3 core (fd 3, `FD_CLOEXEC` fixed), the sidecar accepts
  `--native-tun`, and a helper control file applies the pushed address/routes
  on Linux and macOS. A veth/netns smoke completes HTTP through the TUN. The
  app wiring is experimental behind `BAMDAD_NATIVE_OPENVPN=1`; the userspace
  SOCKS path remains the default.
- **System proxy is on by default on desktop**, applied only after a connection
  is ready. Windows points WinINET at the mixed HTTP/SOCKS listener on the HTTP
  port instead of writing `socks=...` into the address field.
- **Frameless windows at every breakpoint.** Tablet and phone layouts honor the
  custom-frame option, have a close control, and the empty gutters/title strip
  move the window.
- **Acceleration diagnostics.** A read-only capability probe reports kernel
  WireGuard, WireGuardNT, OpenVPN DCO, Wintun, native TUN and NetworkExtension
  availability.
- **Benchmarks.** A CI workflow compares the official OpenVPN client with DCO,
  without DCO, and Bamdad's userspace netstack.

## v1.9.1

- **OpenVPN transfer counters.** The packet bridge counted the OpenVPN→netstack
  direction as upload and returned cumulative totals to the controller, which
  adds per-interval deltas. Upload could therefore show gigabytes while
  download stayed small. Directions are swapped and `/traffic` now returns
  deltas since the previous poll; the smoke test asserts `down > up` and that a
  second poll is a delta, not a cumulative value.
- **Custom DNS.** Desktop OpenVPN now passes the app's custom DNS setting into
  the netstack instead of always using the server-pushed DNS.

## v1.9.0

- **Desktop OpenVPN (Linux/macOS).** Added `bamdad-ovpn`, a desktop host around
  the official OpenVPN 3 Core Library. The C++ core keeps upstream protocol,
  TLS, `tls-auth`/`tls-crypt`, `.ovpn` parsing and rekeying; the only new code
  is a `TunBuilder` that returns a loopback UDP packet fd, and a Go gVisor
  netstack that exposes SOCKS5 + stats. Tested against the repository OpenVPN
  test server with `tls-crypt`, user/password, UDP and a 10-second rekey.
- **Controller integration.** Desktop `Transport::OpenVpn` profiles launch the
  sidecar as a normal `LaunchMode::Sidecar`, pass saved credentials, wait up to
  120 s for the SOCKS listener, and use the existing system-proxy/tunnel paths.
  The Ping button runs the sidecar on a temporary port and measures TTFB.
- **Packaging.** Linux tarballs and macOS app bundles include `bamdad-ovpn` and
  `bamdad-ovpn-core`; macOS signs both. The sidecar build is part of the native
  and release workflows. Windows still needs a Windows data plane.

## v1.8.6

- **Inspector map layout.** The traffic card moved above the map, and the map
  card now fills the remaining pane/sheet height to the bottom. The flat map
  covers its card while keeping hop cards and route points aligned; the globe
  is cover-fitted as well.
- **Device-local backup settings.** Importing a backup keeps the current
  machine's split-tunneling mode/apps, kill switch, desktop tunnel mode/routes,
  window layout/frame, system-proxy state, and warning acknowledgements.
- **Single editor.** The desktop config editor no longer shows a separate
  highlighted preview; it is one full-width text pane with the live problems
  panel.
- **Modal stacking.** The Inspector sheet is now below every dialog, so Rename,
  Share/QR, Edit config, and credentials render above it.

## v1.8.5

- **Close confirmation.** Every close path (custom button, window manager,
  Alt+F4) shows a confirmation dialog before the app exits.
- **Hop details.** Map cards are clickable and open a dialog with masked IPv4
  and IPv6 values, a reveal toggle, and copy controls that never unmask the card.
- **Footer link.** The rail footer reads “Bamdad <version>” with a GitHub icon
  that offers Open in browser / Copy URL / Cancel.
- **Editor linter.** The desktop editor reports JSON shape/outbound errors,
  OpenVPN tag and directive problems, WireGuard section/key errors, and invalid
  share links in a problems panel with line numbers.
- **Selected-profile highlight.** A group card highlights when one of its
  configs is selected.
- **Map interaction.** Mouse-wheel zoom direction was corrected, programmatic
  zoom/reset animates, and hop cards receive clicks above the drag surface.
- **Upload totals.** The upload total now starts at the beginning of the second
  equal-width column.

**Still open:** desktop OpenVPN connection/probing needs an OpenVPN 3
userspace data plane (packet-socketpair tun builder + netstack) or a bundled
external OpenVPN process; the Android OpenVPN 3 backend cannot be reused on
desktop as-is.

## v1.8.4

- **Merged country cards.** Hops that resolve to the same country share one card
  with a separator per row, so user/server/exit can be a single three-row card.
- **Filled traffic graph.** The download and upload lines now sit on a
  translucent fill in their own colour, and the totals use two equal-width
  columns on one row. The redundant ROUTE PATH and TRAFFIC labels are gone.
- **Close on the rightmost pane.** The close control is the right pane in the
  three-pane layout and the Profiles page header when one or two panes are
  visible; the rail close was removed.
- **Windows archive extraction.** Xray and sing-box zips use the shared
  `scripts/unzip-archive.sh` helper, which falls back to Python/bsdtar when Git
  Bash has no `unzip`.

## v1.8.3

- **Wheel zoom.** Plain mouse-wheel scrolling now zooms the route map; Shift+wheel
  pans. Drag and pinch keep working, and the reset arrow clears pan and zoom.
- **Disconnected map state.** A selected but disconnected profile shows only the
  resolved server location. After connecting, the user card, server card, and
  (when the exit IP differs) the exit card and route legs appear.
- **Route reveal animation.** Each route generation fades/tilts the map content
  while the view box animates into place, so the line and cards no longer snap.
- **Colour-coded cards.** User cards are white, server cards cyan, and exit cards
  green, with a matching accent bar and label. The exit card only exists when the
  exit IP differs from the server.
- **Compact Inspector.** Removed the CONNECTED/DISCONNECTED badge and the details
  card. Protocol/core/endpoint sit under the profile name, the connect button has
  the same power/stop icon as the compact bar, and the traffic card spans the full
  width.
- **Close at every desktop width.** The close control appears in the phone top
  bar, the tablet rail, and the three-pane right pane. The rail logo moved next to
  the version text.
- **Map presentation.** Removed the sheet map-height cap and added an edge fade
  so the map fills the panel; the zoom control is larger and higher contrast.

## v1.8.2

- **Adaptive Inspector.** Edit, rename, share/QR, and delete moved to header
  icon buttons. Protocol/core details and the traffic graph are two side-by-side
  cards, and the graph totals stack vertically in the narrow card. The bottom
  sheet content now fits on a 420 px phone without scrolling.
- **Map navigation.** The route map accepts drag-to-pan, wheel/trackpad scroll
  to move the view, and pinch or Ctrl/⌘+scroll to zoom. A top-right
  `− / 100% / +` bar shows the zoom and a reset arrow restores the default
  position and zoom.
- **Adaptive sheet map.** The sheet caps the map height at 400 px and centers a
  1.4:1 map inside wider sheets, while the desktop Inspector keeps the
  full-width map.

## v1.8.1

- **Full-width route map.** The globe projection now uses the same rectangular
  view box and panel aspect as the flat map, so the map fills the card instead
  of leaving square side gutters. The cards float over the filled map.
- **Compact two-line hop cards.** Each card is now a short two-line chip:
  `{role icon} USER` / `{flag} {IP}`. The IP is masked and elides only at very
  narrow widths; the old code/country-name lines are gone.
- **Masked addresses everywhere.** User, endpoint, and exit IPs use the same
  redaction as the connection bar. The eye control on the bar (or the global
  show-IP state) reveals the full addresses in both the bar and the cards.
- **Animated traffic graph.** The 1 s traffic samples are redrawn at 20 fps with
  a sub-sample scroll offset, so the graph moves left-to-right continuously
  instead of jumping one slot per update.
- **Connection bar opens the Inspector.** Tapping the connection bar text/rows
  opens the Inspector as a bottom sheet on phone/tablet; the eye button is the
  only IP reveal control. The sheet and the desktop right pane use a round
  close button.

## v1.8.0

- **Hop cards follow their points.** The user/server/exit cards are no longer
  in fixed corners. Each card is placed beside its actual projected point: the
  user and endpoint take opposite sides of their dots, and the exit card sits
  above or below its dot with enough separation to avoid the other cards.
- **Arched route legs.** Every projected great-circle leg gets a small
  perpendicular bow away from the equator, so Iran → Germany reads as an arc
  rather than a straight chord. The bow is applied before the map view box is
  computed, so the arc stays inside the zoomed view.
- **Zoomed view.** The globe and flat map view boxes fit the route with a
  tighter margin, keeping the hop cards near their points without showing the
  whole world.

## v1.7.9

- **Windows packaging fallback.** The Wintun fetch script now extracts the
  release zip with `unzip`, `tar` (bsdtar on Windows runners), or PowerShell
  `Expand-Archive` when `unzip` is unavailable. This fixes the v1.7.8 Windows
  release job failing with `unzip: command not found`.

## v1.7.8

- **Zoomed route view.** The globe view box now fits the route with a modest
  margin instead of showing the whole globe, and the flat map view box is
  tighter vertically and horizontally. The route is readable at a glance.
- **Corner hop cards.** The user/server/exit cards no longer sit in a bottom row
  or collide over close dots. They float in fixed corners of the map (user
  bottom-left, endpoint bottom-right, exit top-right), stay inside the globe or
  map panel, and keep their avatar/role icon, flag, code, full IP, and country.
- **Live callout removal.** The previous dot-anchored callouts overlapped when
  the user and endpoint were in the same country; the corner layout removes
  that collision.

## v1.7.7

- **Hop cards inside the map.** The user/server/exit cards no longer sit in a
  separate row below the map. They float over the bottom of the globe or flat
  map with a translucent background and shadow, so the map continues behind
  them and the route view reads as one piece. The globe now fills the map area
  behind the cards, and the map area uses a 1.4:1 aspect for the dock.
- **Map screenshots.** The desktop preview keeps the wide-route flat map and
  the local-route globe captures with the overlaid cards.

## v1.7.6

- **Uncut route map.** Local routes keep the full orthographic globe instead of
  a cropped square. Wide routes use a wide, world-centered flat map view box
  sized to the route, so continents are no longer cut at the top and bottom.
  The map area uses the same 1.7:1 aspect as its view box.
- **Hop cards.** The three plain hop columns are replaced by cards: a stock
  avatar for the user, a server icon for the endpoint, and an exit icon for the
  outbound hop, each with the country flag, country code, full IP (and server
  port), and country name. The cards distribute across the full Inspector width
  and the IPs are no longer truncated.
- **Wide-route screenshot.** The desktop preview now captures the flat-map mode
  with a Brazil exit at full window height.

## v1.7.5

- **Filtered endpoint DNS.** Endpoint hostnames are resolved with the system
  resolver first and then DNS-over-HTTPS (Cloudflare and Google), including a
  retry through the active SOCKS proxy after connect. The Inspector shows
  `Resolving…`/`Unresolved` instead of presenting a domain as an IP, and the
  resolved address drives the map and country lookup.
- **Exit hop visibility.** A differing outbound IP now creates a third route
  node even when the exit country is not known; the dot and line are drawn once
  the exit location is available.
- **Animated globe and map mode.** The route view is generated in two
  projections: a route-centered orthographic globe for local routes and a
  north-up flat map for routes that span too much of the world. View boxes
  animate on route changes, and the two layers crossfade when the mode changes.
  A wide-route screenshot (`bamdad-map.png`) covers the switch.
- **SOCKS5 UDP ASSOCIATE.** The desktop WireGuard/AmneziaWG sidecar now relays
  UDP associations through the userspace netstack, so tunnel mode carries UDP,
  QUIC, and DNS in addition to TCP. The Linux CI sidecar test sends a UDP echo
  through the relay.

## v1.7.4

- **Orthographic globe.** The Inspector route map is now a vector globe drawn
  from Natural Earth 1:50m country outlines instead of an equirectangular crop.
  Rings are clipped to the visible hemisphere at runtime, the globe centers on
  the route, and the great-circle path plus hop markers stay aligned with it at
  every window size.
- **Smaller time-based graph.** The traffic graph is 26 px tall, full width, and
  maps 90 samples onto a fixed left-to-right time axis with quadratic smoothing.
  Upload and download share the same axis and no longer sit in a separate panel.
- **Uptime in the disconnect controls.** Both the Inspector button and the
  compact connect square show the live connection time, so uptime no longer
  takes a row from the traffic card.
- **Desktop WireGuard/AmneziaWG probes.** `.conf` profiles start the bundled
  `bamdad-wg` userspace sidecar on a temporary SOCKS port, measure HTTP TTFB
  with the same strict prober used elsewhere, and tear it down. Desktop
  OpenVPN still shows `—` until it has a data-plane backend.

## v1.7.3

- **Zoomed hop map.** The map crops around the route with a minimum geographic
  span, so short routes stay readable. The route Path uses `fit: fill` and the
  point markers share the crop transform.
- **One-hop and two-hop routes.** Endpoint and exit IPs are compared directly:
  equal addresses draw User → Server; different addresses draw User → Server →
  Exit. The Inspector hides the exit column for a one-hop route.
- **Resolved endpoints.** Xray/sing-box endpoint hostnames (including custom
  config outbounds) are resolved to their real IP asynchronously and cached.
  The Inspector and map use the resolved endpoint, not the inbound domain.
- **Action icon layout.** SVG action icons are centered at 16 px with the label.
- **Full-width traffic graph.** The two-line graph stretches to the card width
  and maps samples onto a fixed 48-sample time axis from left (oldest) to right
  (newest), with no separate background panel.

## v1.7.2

- **World-map hop route.** The 3-hop path is drawn on an equirectangular world
  map. User, endpoint, and outbound points use the country capital from a
  generated Natural Earth table; exact IP geolocation will replace it later.
- **Inspector action polish.** Edit config, Rename, Share / QR, and Delete use
  SVG icons; the pencil next to the profile name now opens Rename.
- **Single close control.** Custom CSD keeps one `×` button in the top-right of
  the right pane; double-clicking the move strip still toggles maximize.
- **Two-line traffic graph.** Upload and download rates are tracked together
  and rendered in the Inspector with matching colors.

## v1.7.1

- **Ultrawide workspace cap.** The three-pane workspace is capped at 1440 px
  and centered. The Profiles list stays between 360 and 480 px and the right
  Inspector absorbs the remaining width, so the route path, traffic sparkline,
  and parameter fields stay readable without stretching the list.
- **Connection card inside the profile column.** Phones and tablets no longer
  render a full-width third bar. The connection controls are a floating card
  under the profile list, matching the rail and panes.
- **Local public-IP probe.** The Inspector's User IP hop is fetched directly
  from the device, not through the proxy or tunnel. The probe runs IPv4 and
  IPv6 in parallel across global, Iranian, Russian, and Chinese endpoints with
  retries and a second pass, then refreshes after a disconnect. Both families
  are displayed in the Inspector.
- **Traffic sparkline.** The Inspector keeps a short download-rate history and
  renders it as a live path above the protocol parameters.

## v1.7.0

- **Width-driven responsive shell.** The shell is derived from `root.width`:
  phones keep the single-pane profile list and bottom connection bar, tablets
  add the floating left navigation rail and keep the bottom bar, and desktops
  expand to a three-pane workspace with the rail, Profiles, and a right
  Inspector. The profiles header loses its settings button on tablet/desktop,
  and desktop profile rows drop their per-row action menus.
- **Right Inspector.** Desktop inspection shows the connection state, a 3-hop
  route path (User IP → Endpoint IP → Outbound IP), totals, uptime,
  protocol/core/endpoint details, and direct Edit, Rename, Share / QR, and
  Delete actions. Share / QR renders the profile payload as a QR image;
  Copy / Share still uses the native share sheet or clipboard.
- **Custom CSD window controls.** Desktop builds default to a frameless window
  with `—`, `□`, and `×` controls in the top-right of the right pane. The
  window can be moved from the rail or Inspector header and resized from the
  edges. Appearance → Window frame switches between custom controls and the
  system frame, and the preference is persisted.
- **Screenshot coverage.** A `Desktop UI` workflow runs the app under Xvfb and
  captures the 1280 px desktop workspace, 900 px tablet shell, 420 px phone
  shell, Appearance, and the QR dialog.

## v1.6.1

- **Adaptive desktop layout reverted.** The two-pane profile view, connection
  capsule, widget layout, settings rail, command palette, and desktop-only
  keyboard shortcuts were removed. Bamdad is a single-column layout again on
  every platform, with Profiles capped at 1100 px and Settings at 980 px and
  centered on wide windows.
- **Unified CIDR-only country bypass.** Iran, China, and Russia switches feed
  bundled aggregated IPv4 + IPv6 `geoip`-style lists into the existing bypass
  plumbing, so every transport behaves identically: proxy VpnService route
  subtraction, WireGuard/AmneziaWG `AllowedIPs`, OpenVPN and IPSec route
  subtraction, and the desktop TUN helper. Android 13+ uses
  `VpnService.Builder.excludeRoute` instead of installing thousands of
  complement routes; older releases still subtract prefixes. The desktop app
  passes the list in a file, and the Linux helper installs/removes it with a
  single `ip -batch` pass. No domain/geosite routing is added; users can still
  edit Xray/sing-box configs manually for domain rules.

## v1.6.0

- **Desktop WireGuard/AmneziaWG userspace data plane.** A cross-platform
  `bamdad-wg` sidecar runs the `.conf` through `amneziawg-go` + a gVisor
  netstack, exposes loopback SOCKS5, and reports up/down counters over a
  loopback HTTP endpoint. The app supervises it through the engine's
  `LaunchMode::Sidecar`, then the existing desktop TUN helper/tun2socks routes
  system traffic into it. Linux CI starts a real WireGuard server and verifies
  HTTP through the sidecar; macOS and Windows build and package it.
- **Adaptive desktop layout (reverted in v1.6.1).** v1.6.0 shipped a two-pane
  profile view, connection capsule, widget layout, settings rail, and command
  palette. The next release restores the single-column layout and keeps only
  the centered max-width content.

## Fixed in v1.5.11

- **16 KB runtime coverage.** A `google_apis_ps16k` API 35 emulator job installs
  the APK, asserts `getconf PAGE_SIZE` is 16384, launches the app, and runs the
  userspace WireGuard probe through the bundled native libraries and Go
  netstack. The job records `page-size-ok: 16384` and `native-probe-ok`.
- **16 KB bundle audit hardened.** `scripts/verify-android-16k.sh` now also
  checks stored (uncompressed) `.so` zip entries for 16 KiB alignment, so a
  future switch to `extractNativeLibs=false` or an AAB cannot regress silently.
- **Android API matrix.** The emulator workflow now runs the full native
  WireGuard probe/tunnel smoke on API 29, 33, and 35 (x86_64).
- **Local ANR capture.** A main-thread watchdog appends a stack trace to
  `crash.log` after a 5-second UI stall; the existing diagnostics export
  includes it. No remote telemetry.

## Fixed in v1.5.10

- **Editing a subscription node no longer detaches it.** The profile keeps its
  group, source and subscription identity, so a refresh replaces it in place
  instead of leaving a duplicate in Default.
- **Subscription refreshes are authoritative.** Provider configs and names
  replace local config edits and renames; only the user's order and selection
  are preserved by stable node identity.
- **Old detached duplicates are cleaned up.** If a previous build moved an
  edited node into Default, startup and the next refresh remove it once the
  subscription supplies a node with the same name.
- **Refresh keeps the selection valid** when a detached copy is removed.

## Fixed in v1.5.9

- **Probe samples reuse one SOCKS/TLS connection.** ureq 2.x did not return
  proxied connections to its pool: the return key omitted the proxy while the
  lookup key included it. Every warm-up and sample therefore paid a fresh
  SOCKS + TCP + TLS handshake, which inflated Xray/sing-box and native probe
  numbers to the 300–500 ms range. `httpprobe` now owns the SOCKS5/TLS
  connection itself, warms it once, and sends all three timed HEAD requests on
  that same connection. The clock still stops at the response headers.
- **Deferred TLS handshake is excluded.** The connection and TLS setup happen
  before the warm-up, so the displayed TTFB is a warm HTTP round trip, matching
  v2rayNG's warm real-ping.
- **No mux injection in batch probes.** The probe keeps each outbound exactly
  as configured; injecting `mux` added a multiplexing layer the real connection
  does not use.
- **CI live check.** A mock SOCKS proxy asserts that the warm-up and all three
  samples produce exactly one accepted SOCKS connection and still reach
  gstatic.

## Fixed in v1.5.8

- **OpenVPN profiles are probed end to end without the VPN slot.** OpenVPN 3's
  tun builder receives one end of a `SOCK_SEQPACKET` socketpair instead of the
  VpnService tun. The Go gVisor netstack reads the other end, exposes a
  loopback SOCKS5 listener, and the strict HTTP TTFB prober measures through
  it. Layer-2 (`dev tap`) profiles are rejected by the probe path.
- **OpenVPN transport sockets bind to the physical network** when Android can
  supply one, so a probe does not follow the active VPN path.
- **Emulator coverage.** The OpenVPN smoke workflow starts the userspace probe
  and asserts an HTTPS HEAD reaches gstatic (`native-probe-ok code=204`) before
  connecting the real VpnService tunnel.
- **L2TP clarification.** Bamdad's `.sswan` path is strongSwan IKEv2/IPSec, not
  L2TP. L2TP/IPSec remains unsupported: it is a separate PPP + L2TP + IPsec
  client, not something the existing charon backend can simply probe.

## Fixed in v1.5.7

- **WireGuard/AmneziaWG configs are probed end to end without the VPN slot.**
  The same `.conf` runs in `amneziawg-go` on a gVisor userspace netstack,
  exposed as a loopback SOCKS5 listener. The existing strict HTTP TTFB prober
  measures through it (warm-up + three samples, all three must succeed,
  minimum wins). OpenVPN/IPSec still show `—`.
- **The probe never uses the VPN path.** It is skipped while a native tunnel
  owns the VPN slot or a desktop TUN is active. Proxy probes keep using the
  app exclusion/physical path.
- **Emulator coverage.** The WireGuard and AmneziaWG smoke workflows start the
  userspace probe and assert an HTTPS HEAD reaches gstatic through the tunnel
  (`native-probe-ok code=204`), then connect the real VpnService tunnel.
- The implementation follows WG Tunnel's proxy-mode idea (`wireproxy-awg`
  runs the config in userspace and exposes SOCKS), not its ICMP endpoint ping,
  because an endpoint ping does not prove the config can carry HTTP.

## Fixed in v1.5.6

- **TTFB is measured at response headers, not body end.** The old clock kept
  running while the whole page was downloaded, which inflated slow pages by
  hundreds of milliseconds. HEAD requests now stop at the status line/headers.
- **Probe target matches v2rayNG.** `https://www.gstatic.com/generate_204` with
  HEAD is used instead of a GET to `example.com`, so HTTP numbers are
  comparable.
- Warm-up + strict best-of-three remains.

## Fixed in v1.5.5

- **No TCP/ICMP ping path.** Every displayed ping is a full-config HTTP TTFB
  probe; endpoint handshakes and ICMP estimates are no longer shown.
- **Strict best-of-three.** The warm-up is excluded, all three timed samples
  must succeed, and the result is their minimum. `[100, 110, 220]` displays
  `100 ms`; `[100, failed, 220]` displays `timeout`.
- **Native transports show `—`.** WireGuard/AmneziaWG/OpenVPN/IPSec cannot be
  exercised without taking the VPN slot, so they are not faked with a TCP
  handshake. Proxy/direct profiles run their real core config.
- **No VPN-path probes.** On Android the app is excluded from its own VPN, so
  probe cores use the physical network. On desktop, pings are skipped while the
  TUN is active rather than measured through the tunnel.

## Fixed in v1.5.4

- **Proxy latency is end to end.** Stored proxy profiles no longer show the
  direct server TCP handshake, which stayed green when DNS or the transport was
  broken. They now run the real config through a temporary/pooled core and
  report `timeout` on DNS/transport failure. Inactive native profiles still use
  the endpoint RTT because probing them would take the VPN slot.
- Custom JSON profiles with an endpoint now use the same full-config probe;
  under an active native tunnel they fall back to the endpoint RTT (or skip when
  no endpoint exists).

## Fixed in v1.5.3

- **DNS defaults no longer depend on DoH over the proxy.** Xray/sing-box now
  default to `tcp://1.1.1.1` / `tcp://8.8.8.8`. DoH uses HTTP/2, which some
  Shadowsocks WS/TLS transports close; that left every domain unresolved while
  IP probes still succeeded.
- **Latency probes now use a hostname** (`https://example.com/`) instead of
  `https://1.1.1.1/…`, so a profile with broken DNS cannot show a green ping.
- **DNS-only proxy checks say FAILED.** If `example.com:443` fails but
  `1.1.1.1:443` works, the log now reports a DNS/domain failure and tells the
  user to fix the config DNS or set Custom DNS.

## Fixed in v1.5.2

- **Live DNS/bypass checks for every native Android protocol.** WireGuard,
  AmneziaWG, OpenVPN, and IPSec smokes now seed `custom_dns: 9.9.9.9` and
  `bypass_cidrs: 203.0.113.0/24`, then assert the VPN LinkProperties carries the
  DNS, the bypass prefix is not captured, and a routed destination still uses
  the tunnel. IPSec uses its split `10.99.0.0/24` prefix for the latter.
- **Windows store-save race fixed.** `Store::save` no longer deletes the
  destination before renaming; Windows `rename` already replaces atomically.
  This fixes the concurrent-save test and a real race during simultaneous
  saves.

## Fixed in v1.5.1

- **Android always-on VPN ownership.** Only `KillSwitchService` advertises
  `android.net.VpnService`; proxy, OpenVPN, strongSwan, and native tunnel
  services keep `BIND_VPN_SERVICE` but no longer match the implicit always-on
  intent. Android therefore starts the sinkhole instead of a backend with no
  profile.
- **Always-on smoke.** The kill-switch emulator scenario enables always-on,
  reboots, verifies the sinkhole owns the slot, and asserts traffic is blocked.
- **Manifest guard** in the core CI job fails if another service starts
  advertising `android.net.VpnService`.

## Fixed in v1.5.0

- **Desktop IPv6 parity.** Linux, macOS, and Windows full tunnels now add
  `fd00::1/64` and capture IPv6 with the `::/1` + `8000::/1` split, leaving the
  real v6 default untouched. Endpoint IPv6 addresses stay on the physical link
  through gateway host routes. Split tunnels leave IPv6 alone unless an explicit
  `--route6` is configured. The macOS and Windows helper tests now assert the
  IPv6 address, route, state entry, and teardown.

## Fixed in v1.4.1

- **Desktop TUN actually starts the sidecar.** tun2socks uses `spf13/pflag`,
  where `-device`/`-proxy` are shorthand clusters (`-d evice`, `-p roxy`).
  v1.4.0 passed those flags, so the sidecar created an `evice` adapter instead
  of using the helper's TUN. The app and tests now use `--device`/`--proxy`,
  with a unit test guarding the argument list.
- **Windows helper routing works.** `netsh` address/DNS calls now use
  `name=<iface>`, Wintun adapters are looked up with `-IncludeHidden`, and
  `down --state` asks the helper to stop gracefully before force-killing it,
  so the sidecar and adapter are removed.
- **Windows TUN is a required CI check.** The hosted Windows runner now creates
  a real Wintun adapter, assigns address/MTU, installs a TEST-NET route, and
  verifies `down --state` and stop-file teardown.
- **Regression coverage** for the desktop sidecar's long flags and the Windows
  system-proxy registry round-trip.

## Fixed in v1.4.0

- **Unsigned desktop packaging.** macOS now ships an ad-hoc-signed
  `Bamdad.app` inside a DMG (plus a tarball); Windows ships a per-user Inno
  Setup installer plus the portable zip. Both include the helper, tun2socks,
  Xray, sing-box, and (on Windows) Wintun. CI runs the installer through a
  silent install/uninstall and verifies the bundled app starts.
- **Desktop TUN wiring.** macOS uses an `osascript` administrator prompt and
  Windows a UAC prompt; both use the same stop-file lifecycle. Unix sidecars
  drop to the app's uid/gid before exec. Linux gained a live DNS/stop-file test.
- **Accessibility and diagnostics.** Slint roles/labels for the main controls,
  banner/main landmarks, and an opt-in local diagnostics export with redacted
  logs and no profile secrets.
- **Android handover smoke.** The emulator job toggles airplane mode and checks
  that the VPN survives the loss and carries traffic again.

## Fixed in v1.3.9 — native Android 16 KiB pages

All native libraries in the arm64 and x86_64 release APKs now have 16 KiB
LOAD segments. The release workflow runs `scripts/verify-android-16k.sh` as a
blocking step and the v1.3.9 logs list every library as `16K`, including
AmneziaWG, OpenVPN 3, sing-box, strongSwan, tun2socks, and the JNI bridge.

The fix links with `-Wl,-z,max-page-size=16384` instead of patching ELF headers.
sing-box is built from source, and `scripts/patch-android-16k.sh` adds the
flags to the vendored AmneziaWG Gradle/CMake/Go build in CI. APK growth is
negligible: v1.3.9 arm64 is 5,392 bytes larger than v1.3.8 and x86_64 is 1,396
bytes larger.

## Open — packaging and signing (medium)

- macOS now ships `Bamdad.app` in a DMG and tarball, ad-hoc signed so Apple
  silicon runs it. There is still no Developer ID signature or notarization, so
  Gatekeeper requires right-click → Open the first time.
- Windows now ships a per-user Inno Setup installer and portable zip with
  Wintun. There is no Authenticode signature, so SmartScreen may warn.

Signing/notarization still needs external certificates or secrets. Desktop
self-update is implemented and checksum-verified, but published artifacts remain
unsigned and are tested that way in CI.

## Open — desktop tunnel validation (medium)

- Linux has the full TUN helper and namespace end-to-end coverage.
- macOS and Windows now ship the helper, sidecar, and elevation path, and the
  app wires tunnel mode through them. The macOS helper's utun/routing tests run
  in CI.
- The Windows helper is now validated on the hosted runner: Wintun adapter
  registration, address, MTU, routes, graceful `down --state`, and stop-file
  teardown all pass. The old failure was tun2socks parsing `-device`/`-proxy` as
  pflag shorthands (`-d evice`, `-p roxy`) plus `netsh name` syntax; the helper
  now uses `--device`/`--proxy` and `name=<iface>`.
- Windows packet-flow E2E still needs a real desktop or a VM; Linux remains the
  only CI path that proves traffic crosses the tunnel. The Windows CI test
  proves the device, address, route, and teardown contract.
- The macOS `osascript` administrator prompt and Windows UAC prompt still need a
  real interactive desktop validation pass; CI has no UI authorisation.
- IPv6 full-tunnel routing is implemented on all three desktops and exercised
  by the macOS/Windows helper tests. IPv6-only network environments still need
  a dedicated CI lab run (the helper tests prove addresses/routes, not upstream
  IPv6 connectivity).

## Open — live networking tests (medium-high)

- **Android handover/always-on:** the emulator smoke toggles airplane mode and
  asserts the VPN survives the loss and carries traffic again. A second phase
  clears the app-owned sinkhole, enables always-on, reboots, and verifies the
  sinkhole owns the slot and blocks traffic. Real Wi-Fi↔cellular roaming and
  captive portals still require a physical-device matrix.
- **Custom DNS/bypass live tests:** Linux applies custom DNS through a temporary
  resolv.conf and restores it; the Android WireGuard, AmneziaWG, OpenVPN, and
  IPSec smokes assert the VPN LinkProperties DNS and that a bypass CIDR stays
  off the tunnel. A destination inside the routed prefix is also asserted to
  use the tunnel (IPSec uses its split `10.99.0.0/24`).
- **Desktop proxy commands:** enable/disable command plans for GNOME gsettings,
  KDE kwriteconfig, macOS networksetup, and the Windows Registry are unit-tested
  on every host. The Windows registry round-trip runs live; macOS enumerates its
  network services and Linux performs a read-only gsettings query when a session
  bus is available. Live enable/disable on Linux/macOS still needs a desktop
  session or elevated network service changes.

## Open — secrets at rest (medium)

`profiles.json` is plaintext inside the app sandbox. The data and runtime
directories are now owner-only (`0700`) and the store, temporary core configs
and OpenVPN credential files are created `0600` on Unix; probe configs and
credentials are removed on every exit path. This matches the default storage
of v2rayNG and v2rayN:

- v2rayNG stores profiles/settings in app-private SharedPreferences/MMKV (and
  exports share links); it does not encrypt them with Android Keystore by
  default.
- v2rayN stores settings in `guiNConfig.json` and profiles in a SQLite database
  under the user's data directory; they are protected by OS file permissions,
  not a password/DPAPI layer by default.

Bamdad also has `allowBackup=false`. Keystore/keyring encryption is therefore a
hardening improvement, not a parity gap. It needs a migration/export story
before it can be enabled without making profiles unrecoverable.

## Open — accessibility, localization, telemetry (medium)

- The main controls expose Slint accessibility roles and labels and native
  Android dialogs include content descriptions. A full screen-reader pass with
  Orca/Narrator/VoiceOver is still needed, and some custom dialog controls
  still rely on visible text.
- Appearance has Default / Large / Extra large text scaling (persisted and
  multiplied with Android system font scale). A full responsive layout pass
  at extreme accessibility font scales is still desirable.
- Bundled `en`/`fa` translations cover the Slint shell, Android native
  resources and Rust user-facing messages; untranslated content falls back to
  English. Full RTL shell mirroring (three-pane layout direction) remains a
  design follow-up.
- **Export diagnostics** is an opt-in local bundle with app/core versions,
  platform, non-secret settings, the redacted log, and crash/previous-exit
  records (`ApplicationExitInfo`: ANR, native/Java crash, low memory). There is
  no remote telemetry; any remote reporting must stay opt-in.

## Open — CI matrix (medium)

The desktop matrix now also builds the helper, packages the unsigned macOS
DMG/app and Windows installer, and runs a silent install/uninstall round-trip.
The macOS helper job uses utun in a TEST-NET route. The Windows job creates a
real Wintun adapter, configures address/MTU/routes, and exercises both
`down --state` and stop-file teardown. The Android emulator suite covers
airplane-mode handover, always-on after reboot, per-protocol DNS/bypass for
WireGuard, AmneziaWG, OpenVPN, and IPSec, the userspace WireGuard probe on a
16 KiB-page API 35 image, and the full WireGuard probe/tunnel on API 29/33/35.

Still desired: a full VpnService tunnel on the 16 KiB image (the current 16 KiB
job runs the userspace probe because the `google_apis_ps16k` userdebug image's
Play Services process crashes independently), IPv6-only networks, and
captive-portal simulation. Android emulator jobs stay manual/scheduled because
of runner cost and KVM availability.

## Closed / already solid

- Android signed release APKs, notification permission, backup disabled,
  foreground-service type, split-tunnel package handling.
- Custom DNS for the VPN interface, OpenVPN, strongSwan, WireGuard, and the
  Xray/sing-box core.
- Bypass routes for proxy, WireGuard, OpenVPN, strongSwan, and the desktop TUN
  helper.
- Proxy-routed subscription fetches, endpoint-RTT probing, stable subscription
  order, protocol/core labels, and consistent color emoji + math fonts.


