# Bamdad

A cross-platform proxy/VPN client with a **Slint UI** and a **Rust core**.

Bamdad runs each proxy engine as an isolated child process instead of linking it
via FFI — the stability-first approach used by
[SimpleXray](https://github.com/lhear/SimpleXray), adapted for desktop, tablet
and phone-sized windows. Two engines are supported today:

- **Xray-core** — configuration via stdin, telemetry via gRPC `StatsService`.
- **sing-box** — configuration via a private temp file, telemetry via the
  Clash-compatible HTTP API.

The same profile, import, latency, lifecycle and UI code is shared by both.

```
┌──────────────────────────────────────────────────────────────┐
│ bamdad-app  (Slint)                                          │
│                                                              │
│  responsive shell: phone / tablet / desktop                  │
│  Profiles · Settings (logs) · responsive nav + connect orb  │
│  UI callbacks ──► EngineHandle ──┐                           │
│  UI properties ◄── bridge thread ◄┼── std::sync::mpsc        │
└──────────────────────────────────┼───────────────────────────┘
                                   │
┌──────────────────────────────────▼───────────────────────────┐
│ bamdad-core                                                  │
│                                                              │
│  kind          CoreKind::{Xray, SingBox} adapters            │
│  binary        resolve / install / version per core          │
│  link          one ProxySpec for vless/vmess/trojan/ss       │
│  config        native config generation + telemetry inject   │
│  engine        spawn, lifecycle, logs, per-core telemetry    │
│  probe         protocol-aware latency                        │
│  system_proxy  GNOME / KDE / macOS / Windows toggles         │
└──────────────────────────────────┬───────────────────────────┘
                                   │ child process
                 ┌─────────────────▼─────────────────┐
                 │ Xray-core  or  sing-box           │
                 │ SOCKS/HTTP inbounds               │
                 │ gRPC API / Clash API              │
                 └───────────────────────────────────┘
```

## Responsive UI

The window has **no fixed width/height**. It sets `preferred-width`,
`preferred-height`, `min-width` and `min-height`, so the compositor or desktop
environment is free to tile, maximize, or resize it — including phone and
tablet surfaces.

Breakpoints are derived from `root.width`:

| Width          | Shell |
| -------------- | ----- |
| `< 700 px`     | Phone: top bar, single-pane profile list, and a floating connection card inside the profile column. |
| `700–1023 px`  | Tablet: floating left navigation rail plus the profile column; the connection card is a second small pane under the list, and the profiles header drops its settings button. |
| `≥ 1024 px`    | Desktop: three-pane workspace with the left rail, Profiles, and the right Inspector. The profiles pane has no connection card and profile rows drop their per-row `…` menus; actions live in the Inspector. |

The rail opens Profiles, Network, Appearance, Logs, Backup, and About. On
desktop the right Inspector shows the connection state, an animated route map,
a compact two-line upload/download sparkline, and protocol/core details, plus
direct Edit config, Rename, Share / QR, and Delete actions with icons. The map
uses vector path geometry generated from Natural Earth 1:50m country outlines:
an orthographic globe centered on the route for local routes, and a zoomed flat
map for routes that span too much of the world to read on a globe. The route is
User → Server when the endpoint and exit IP are the same, and User → Server →
Exit when they differ; the exit hop is shown even when its country is not yet
known. The view zooms to the route, the legs are drawn as visibly arched
great-circle paths, and each hop is a compact two-line card placed beside its
actual point on the map: a role icon and `USER`/`SERVER`/`EXIT`, then the
country flag and the IP. When two or more hops resolve to the same country they
share one card, separated by rules, so all three can appear in a single card.
Clicking a card opens a details dialog with masked IPv4/IPv6 values, a reveal
toggle, and a copy control that copies the real address without unmasking it.
IPs are masked in the cards and the connection bar;
the eye control reveals them. The cards are colour-coded: white for the user,
cyan for the server, and green for the exit. The traffic card sits above the map, and the map fills the remaining panel or
sheet height to the bottom; its edges fade into the panel. The mouse
wheel zooms, Shift+wheel pans, drag pans, and pinch zooms. A top-right
`− / 100% / +` control shows the zoom level, and the reset arrow restores the
default position and zoom. While disconnected the map shows only the server
location; the user and exit cards and the route lines appear after connecting. Endpoint hostnames are resolved to their actual IP, with
DNS-over-HTTPS as a fallback when the system resolver is filtered. The map uses
country-capital coordinates (Natural Earth fallback) until exact IP geolocation
lands. Share / QR renders the profile payload as a scannable QR code.

The three-pane workspace is capped at **1440 px** and centered on ultrawide
displays. Within that cap the middle list stays comfortable (360–480 px) and
the Inspector absorbs the remaining width, so the route path, sparkline, and
parameter fields grow before the list does.

The User IP hop is fetched from the local network, not through the proxy or
tunnel. The probe tries global endpoints first, then Iranian, Russian, and
Chinese fallbacks, with retries and a second pass; IPv4 and IPv6 are probed in
parallel and both are shown in the Inspector. The result is refreshed at
startup and after a disconnect.

On phones and tablets the connection bar is tappable: it opens the Inspector as
a bottom sheet with a round close control. The eye button on the bar toggles
IP masking; tapping the bar itself no longer hides or reveals addresses. The
Inspector header carries protocol/core under the name plus edit, rename,
share/QR, and delete icons. The separate details card is gone and the traffic
card spans the width, so the sheet fits without scrolling. Download and upload
totals sit in two equal columns on one row, and the graph lines are filled with
a translucent version of their colours. The close control always lives on the
rightmost visible pane: the right pane in the three-pane layout, and the
Profiles page header when only one or two panes are visible. The rail footer
shows “Bamdad” before the version and a GitHub icon that asks before opening or
copying the project URL. The window close button opens a confirmation dialog,
including when the window manager asks to close the window. The traffic graph
scrolls continuously from right to left as new samples arrive.

The left rail and both content panes are floating cards. Desktop builds default
to custom client-side decorations: a single `×` close button sits in the
top-right of the rightmost visible pane, and the window can be moved from the
rail or Inspector header and resized from its edges. Appearance → Window frame
switches back to the system frame at any time.

The layout applies `safe-area-insets`, so phones with notches and gesture bars
are handled correctly, including the full-screen Logs and Open-source licenses
views.

Settings values use an explicit edit cycle: the pencil next to a port, custom
DNS, bypass routes or tunnel routes opens a draft, and only the checkmark (or
Enter) commits it. Switches and pills apply immediately, so there is no separate
Save button. Split tunneling uses a themed native Android app picker and shows
the selected apps as a read-only icon strip: as many launcher icons as fit, with
the last slot becoming a "+N" tile. If only one app would overflow, that icon is
shown instead of a useless "+1". Short listener fields follow the Appearance →
Layout choice (Comfortable or Compact); custom DNS and bypass routes always
remain full-width. Kill switch lives in the Network card next to Allow LAN, the
proxy/tunnel switches, and the IR/CN/RU country bypass switches. On desktop and
tablet the floating settings panel sizes to its content up to the available
workspace height and scrolls only when the page is taller; phones keep the
full-height scrolling list.

The default screen is **Profiles**. On phones and tablets the connect control
and session totals live in the connection bar at the bottom; on desktop they
live in the Inspector. Logs are
part of Settings and sync whenever the visible settings surface contains them
(including the all-cards phone Settings scroll), with a centered empty-state
hint when there are no entries yet; **Share logs** writes
`bamdad-log-<timestamp>.txt` and shares it as a document through Android's
FileProvider, rather than sending the log body as plain text. **Export
diagnostics** is the opt-in local support bundle: app and core versions,
platform, non-secret settings, and the redacted log, saved as a text file
(shared as a document on Android). It never includes profile addresses,
credentials, subscription URLs, or raw configs. Rust panics are appended to
`crash.log` in the data directory, and the diagnostics text includes a redacted
tail of that file; nothing is uploaded automatically. The About card
uses dedicated SVG marks for Bamdad, Xray, sing-box, WireGuard and OpenVPN.
Navigation uses SVG icons (including the moon app mark), and profile names/emoji
use bundled fonts: Noto Emoji on desktop and Noto Color Emoji on Android
(including country flags), Noto Sans Math for stylised mathematical letters,
and Vazirmatn for Farsi/Arabic. The bundled families are selected explicitly
instead of relying on system fallbacks, and are registered from memory even
when a system font has the same name. Farsi/Arabic names get a leading RTL
mark so leading flags stay on the right; long names wrap to two lines with
`...`.

When a new release is available, a blue **New update** pill appears beside the
Profiles title on desktop/tablet and in the phone top bar; on phones it also
appears beside the Settings title with compact labels. Clicking download gives
immediate starting feedback (spinner/text) while release metadata and checksums
load, serializes repeated clicks, and honors pause/resume/cancel during
preparation. In-progress downloads show progress with pause/resume/retry in
place and switch to **Install update** after SHA-256 verification. The centered,
width-capped Settings → About banner keeps the full download controls and
release-page link, and the **Open-source licenses** control is centered below.

On desktop, **Install update** now verifies the staged binary, gracefully stops
the active core/sidecar and privileged tunnel, restores the OS proxy, flushes
state, and hands off to a detached updater that waits for Bamdad to exit before
replacing files. Linux replaces the portable files transactionally (keeping
unrelated files in a shared directory), macOS swaps the app bundle with an
administrator fallback when `/Applications` needs authorization, and Windows
uses a silent per-user Inno Setup update for installed copies or a transactional
PowerShell file swap for portable zips. Failures roll back and relaunch the
previous version; the next launch reports success or failure in the toast and
log, with details in `updates/update-apply.log`.

Update checks, checksum fetches and asset downloads try the active connection's
local HTTP proxy inbound first and fall back to a direct request, so updates
still work on networks that only reach GitHub through the selected profile.

## Backup and restore

Settings → **Backup** exports a versioned JSON file containing every profile,
subscription URL, custom name, group order and preference. Importing it
replaces the current store after a confirmation dialog. Device-local settings
stay on the current machine: Android split tunneling and the kill switch,
desktop tunnel mode/routes, window layout/frame, system-proxy state, endpoint
DNS cache policy, and warning acknowledgements are not overwritten by a backup
from another device. The file
contains credentials and subscription tokens in plain text, so it should be
treated like a password vault. The Android picker uses the system document UI;
it accepts any openable document because chat/download providers often label
`.json` files as `text/plain` or `application/octet-stream`. Android reads the
selected file off the UI thread with a 16 MB limit and dispatches the import
onto the Slint event loop (including if the UI is still attaching); failures
show a toast and status instead of doing nothing. Desktop uses the native
save/open dialog.

The app's own data and runtime directories are owner-only (`0700` on Unix) and
`profiles.json`, temporary core configs and OpenVPN credential files are
created `0600`. Probe configs and probe credentials are removed on success,
errors and spawn failures, so they do not linger in the runtime directory.

## Multi-core profiles

A profile is a distinct object with a stable id:

```rust
Profile {
    id, name, name_customized,
    core: Xray | SingBox,
    protocol: "vless" | "vmess" | "trojan" | "shadowsocks" | "custom",
    address, port,
    config: <native JSON for that core>,
    source: Option<share-link>,
}
```

* Importing a share link lets you choose **Xray** or **sing-box**; the same
  parsed `ProxySpec` is rendered into the native configuration for that core.
* Profiles with the same name are still distinct entries (id-based, not
  name-based).
* The UI shows a protocol badge and a core badge per profile.
* Existing stores are migrated in place: missing ids, `core` and protocol
  metadata are filled, and name-based selection becomes id-based selection.

### Importing and editing profiles

The **+** menu has five entry points:

- **Add from file or zip** — the Android document picker (with password prompts
  for protected ZIPs) or the desktop file dialog. Every supported config in the
  archive becomes a profile; a ZIP groups its profiles under the archive name.
- **Add from QR code** (Android) — the embedded ZXing scanner. A share link or
  config is imported directly; an `http(s)` subscription URL opens the normal
  confirmation dialog.
- **Add from clipboard** — loads the clipboard into the review dialog.
- **Add from URL** — a share link or config is imported immediately; an
  `http(s)` URL is treated as a subscription and fetched in the background.
- **Create manually** — builds a VLESS, VMess, Trojan, Shadowsocks, WireGuard or
  AmneziaWG profile. Imported file names drop `.ovpn`, `.conf` and `.sswan`, so
  `test.ovpn` becomes `test`. The form exposes TLS/Reality (SNI, fingerprint, ALPN,
  Reality key/short id, SpiderX, allow-insecure), TCP HTTP headers, WebSocket
  early data, gRPC multi mode, HTTP/2, XHTTP modes, VLESS Vision, VMess alter
  id/cipher, and WireGuard MTU/keepalive/allowed IPs/preshared key.

Each config row's **…** menu can **Edit config** and **Share config**.
Editing accepts a share link, a native `.conf`/`.ovpn`/`.sswan` body, or a full
Xray/sing-box JSON object. On Android a native editor highlights JSON,
key/value configs and share links as you type, with soft wrapping, a fixed
line-number gutter, and native scrolling. The save icon next to the close X
saves; there is no separate bottom button row. On desktop the editor is a single full-width
text pane with wrapping and a problems panel. The linter validates the body
against its detected format and the profile’s core/protocol: JSON shape and
required outbounds for Xray/sing-box, inline tag balance and required directives
for OpenVPN, section/key checks for WireGuard, and the real share-link parser
for URLs. There is no separate Highlight mode.
Editing a subscription profile keeps it in its subscription group. The edit is
local until the next refresh; reconnect to apply it to a live session.
**Share config** sends the config text itself — Android uses the normal share
sheet, desktop copies it to the clipboard — rather than producing a file.

A subscription refresh is authoritative. It replaces every node object, so the
provider's config and name overwrite a local config edit or rename. Nodes are
matched by a stable identity (protocol, server, port and credential) only to
keep the user's order and selection, not to keep stale names. Group names
renamed by the user are stored separately and survive refreshes. Older builds
that detached an edited node into Default are cleaned up once the subscription
provides a node with the same name.

Subscription URLs may carry a fragment: `https://example.com/abcdef#test` is
fetched from `/abcdef` and names the group `test`; without a fragment the host
is used.

A subscription is visible immediately, before the network request finishes: a
placeholder row shows a spinner, and a failed fetch becomes a red,
retryable "Subscription failed" row (Update subscription retries it). The loading
flag is persisted, so an app restart converts an interrupted fetch into the
same retryable failed state.

Every subscription name also has a thin update line: a yellow bar slides across
the track while the subscription is fetching, turns full green for three
seconds after success (with a success toast), and full red for ten seconds
after failure (with an error toast). Toasts slide in below the header, fade in,
carry a close button and a shrinking timeout bar, and auto-hide after two
seconds. When a proxy tunnel is active, the fetch goes through its managed HTTP
proxy, so the proxy core resolves the provider hostname as well as carrying the
request.

### Custom DNS and bypass routes

Custom DNS accepts IPv4/IPv6 addresses separated by commas or whitespace. It is
applied to every transport: the proxy VpnService, OpenVPN, strongSwan, and
WireGuard, and it is also injected into Xray/sing-box as `tcp://<resolver>` (or
a sing-box TCP DNS server) so the proxy core itself resolves through the chosen
resolver. Invalid entries are ignored; an empty setting keeps the provider's
DNS or the built-in plain-TCP defaults (`1.1.1.1`/`8.8.8.8`). TCP DNS avoids the
DoH/HTTP2 streams that some Shadowsocks WS/TLS servers close; if an IP check
succeeds but domains fail, set Custom DNS to a working TCP resolver (or edit the
profile's DNS block). The latency probe uses a hostname, not an IP, so a
DNS-broken profile no longer shows a green result.

Bypass routes accept IPv4/IPv6 CIDRs separated by commas or whitespace. The
proxy VpnService subtracts them from `0.0.0.0/0` and `::/0`, WireGuard edits
`AllowedIPs`, and the native OpenVPN/IPSec builders subtract them from the
pushed routes. Android 13+ uses `VpnService.Builder.excludeRoute`; older
releases install the complement prefixes. The desktop TUN helper reads the
same list from a file and applies the same subtraction (Linux installs it in a
single `ip -batch` pass). Allow LAN adds RFC1918, link-local and ULA ranges to
the same list.

### Country bypass profiles (CIDR-only)

The Network settings card has **Iran (IR)**, **China (CN)** and **Russia (RU)**
switches. Turning one on appends that country's bundled, aggregated IPv4 + IPv6
CIDR blocks to the same bypass list used by every transport. "Bypass IR, proxy
everything else" therefore behaves the same for Xray, sing-box,
WireGuard/AmneziaWG, OpenVPN, IPSec, the Android proxy VpnService, and the
desktop TUN helper. Since the lists contain thousands of prefixes, Android 13+
uses `excludeRoute`, and the desktop helpers receive the list as a file rather
than as command-line arguments.

Routing is deliberately **CIDR-only**. Bamdad does not add domain or geosite
rules for these profiles, so there is no protocol-specific routing behavior to
explain. A `.ir` domain that resolves to a foreign IP is still proxied; only
traffic to an IP inside the IR CIDR list stays on the physical network. Users
who need domain rules can edit an Xray/sing-box config directly.

Country bypass needs a route-level tunnel. In system-proxy-only mode there are
no routes to subtract, so switch to tunnel/VPN mode to use it.

### Local network and split tunneling

- **Allow LAN** keeps RFC1918, IPv4 link-local and IPv6 ULA/link-local prefixes
  on the physical network. It is applied to every transport: the proxy
  VpnService, WireGuard/AmneziaWG `AllowedIPs`, the OpenVPN and strongSwan route
  builders, and the desktop TUN helper's bypass routes.
- **Split tunneling** offers off / only selected / exclude selected and feeds
  the themed native Android picker. The selected packages are shown as a
  responsive launcher-icon strip with a "+N" overflow tile, so the list and the
  saved setting cannot drift apart. Bamdad's own package is never offered or
  added to either list: its core shares the app UID and must use the physical
  network, and an allow-only selection with no effective app (empty or only
  Bamdad) is rejected rather than widening the VPN to every app. Choosing a
  split mode also replaces any `IncludedApplications` /
  `ExcludedApplications` from a native WireGuard/AmneziaWG config.
- **Bypass precedence over split tunnels.** Profile endpoints, LAN ranges, and
  country bypass lists are cut out of split routes on every platform: Android
  VpnService builders subtract them with `excludeRoute` or complement routes,
  WireGuard/AmneziaWG subtract them from `AllowedIPs`, and the desktop TUN
  helpers subtract them from `--route` prefixes. Bypassed traffic therefore
  stays on the physical interface even when it falls inside a selected split
  prefix, including updates from profiles added while connected.
- **Endpoint DNS cache.** Settings → Network enables caching of resolved
  profile server addresses (enabled by default, 10 minute / 600 second TTL,
  configurable `30..=86400`, and a **Clear DNS cache** button). Selecting or
  importing a profile resolves its endpoint in the background; cached addresses
  feed the bypass routes immediately on later connects, while only uncached
  hostnames wait for DNS (capped at 2.2 s on Android). The cache lives in the
  owner-only `dns-cache.json` file and is included in device-local settings.

### How each core is launched

| Core     | Launch                                   | Telemetry                  |
| -------- | ---------------------------------------- | -------------------------- |
| Xray     | binary with config streamed on **stdin**  | gRPC `StatsService`        |
| sing-box | `sing-box run -c <private temp file>`     | Clash API `/traffic`       |

sing-box configs are written with mode `0600` into the app's run directory and
removed when the session ends. Xray configs never touch disk.

## Connection state

The bar is driven by one rule: the click is acknowledged before anything that
can block, and only the current attempt may change it.

- `start_connection` enters the busy state *before* locking the store or
  touching the engine, so a slow lock can no longer swallow the first click.
- The yellow `Connecting…` floor is measured from the click: if setup already
  exceeded 450 ms, the busy state clears immediately when the core reaches
  `Running` instead of adding a fixed 450 ms tail delay.
- Every attempt bumps a session counter. Proxied probes, exit-IP lookups, the
  "keep Connecting visible" timer, and the start watchdog capture it and drop
  their result if it no longer matches — a previous session can't paint
  "Proxy unreachable" or an old IP over a new connection.
- Picking another profile while a connection is still coming up is deferred and
  applied once it is up, instead of leaving the bar showing one profile and the
  tunnel running another.
- A second tap within 700 ms of a start is ignored (it used to silently cancel
  the connection the user just started). Later taps still cancel.
- A start that never reaches `Running` fails after 20 s with
  `Connection timed out` instead of sitting in `Connecting…` forever, and an
  aborted start restores the kill-switch sinkhole.
- On Android, switching transports waits for the previous backend to actually
  release the single VPN slot (the OpenVPN and IPSec services report their
  teardown; the WireGuard backend keeps a fixed settle time) instead of always
  sleeping 800 ms.
- Recreating the Android activity reattaches to the running session: the bar,
  counters, logs, and exit IP are repainted from the live session, and a
  re-attach in the middle of a switch still wires the event bridge.
- A proxy `VpnService` that cannot take the slot (permission denied, Android
  12+ background start rejection, `establish()` failure, forwarder failure)
  now reports an error instead of leaving the bar green over a dead tunnel.
- A native connect is cancellable: stop, or picking another profile, interrupts
  it immediately. The OpenVPN core stops retrying after a few refused
  transports and reports `OpenVPN could not connect` instead of reconnecting
  forever behind a bar that cannot stop it.
- An OpenVPN **transport drop after connecting** is a reconnect, not a failure:
  the VpnService stays alive across the core's tun teardown, the bar shows
  **Reconnecting…**, and the core re-establishes on its own schedule. Only when
  its retry budget is exhausted is a `OpenVPN connection lost` error reported
  and the core stopped. The TCP reconnect path is covered by an emulator smoke
  that drops a live server and restores it, asserts the Reconnecting state,
  then runs three stop/start cycles.
- An unexpected core, sidecar, or native tunnel drop after a connection is
  established also enters **Reconnecting…** and retries with backoff. The
  default budget is 30 attempts, configurable under Settings → Network
  (`Reconnect attempts`, with `0` retrying until you disconnect). Deliberate
  disconnects, startup failures before the first connection, and external VPN
  takeovers do not auto-reconnect.
- Each OpenVPN session is tagged with a native generation. A destroyed
  service's late events or tun requests are dropped, so a rapid profile
  switch cannot feed the old core's state into the next session. The native
  bridge also stops a live client before joining it instead of waiting
  forever.
- The OpenVPN core is stopped and joined (bounded) **before** its VpnService
  is destroyed. The tun fd is owned by the core; without this wait, a wedged
  core could leave Android's VPN "connected" with no service, notification, or
  way to stop it.
- Recreating the Android activity resets the native event dedupe, so a running
  WireGuard/AmneziaWG/OpenVPN/IPSec tunnel repaints as Connected instead of
  leaving the fresh window on Disconnected.
- Android foreground state is reconciled on Activity resume and once per
  second while connecting; events posted while Slint was paused are replayed.
  WireGuard/AmneziaWG kick their first real handshake with a tiny in-route UDP
  packet instead of waiting for user traffic, while dead peers still time out.
- Android rendering avoids hidden log-model rebuilds/redaction, stops hidden
  sparkline repaints, disables mobile blur shadows, and keeps version probes
  and launcher-icon updates off the startup UI thread.
- Selecting a profile updates only the affected list rows instead of
  rebuilding every profile row; collapsed groups skip node-row models, hidden
  traffic ticks skip sparkline formatting, and the VPN notification caches
  its channel/icon and skips unchanged updates.
- OpenVPN 3's mbedTLS backend cannot export TLS keying material. The pinned
  library is patched at build time to stop advertising `aead-epoch` and
  `dyn-tls-crypt`, which otherwise make the first rekey fail with
  `TLS Keying material export error` and desynchronize the TCP stream
  (`TCP_SIZE_ERROR`). The OpenVPN test server renegotiates every 10 s and the
  reconnect smoke holds the session through it.
- Picking a profile while a connection is still coming up switches to it right
  away; the pick is no longer deferred until a tunnel that may never arrive.
- A failed connection never switches to another profile. The selected config
  stays exactly where you put it; retry it, or pick another row.

## Appearance and layout

Appearance offers **Comfortable** (one field per row) and **Compact** (short
paired fields such as the SOCKS/HTTP ports and WireGuard MTU/keepalive side by
side). Custom DNS and bypass routes always stay full-width because their values
are long. The choice is saved with the other settings.

## Unified latency

**Ping** and **Ping all** always run a real config and always measure HTTP
TTFB; there is no TCP/ICMP ping path:

- The prober opens one SOCKS/TLS connection, warms it with one request
  (connection, DNS, TLS; not counted), then takes **three timed requests on
  that same warm connection**. A new proxy/TLS handshake is never charged to a
  sample. The whole measurement is bounded by one timeout.
- **All three timed samples must succeed.** The displayed result is the minimum
  when they do; if any sample fails, the row shows `timeout`. A config cannot
  look healthy because one lucky request answered.
- **Stored proxy and direct profiles run their real config** through a
  temporary or pooled core, including DNS, routing, transport and TLS. A config
  whose backend, DNS, or transport is broken shows `timeout` instead of a
  misleadingly low server handshake. Single-profile pings and
  Shadowsocks/custom/direct configs always use the full config; larger batches
  share cores.
- A **custom JSON** follows the same rule and is probed through its real config
  (`CUSTOM · XRAY` / `CUSTOM · SING-BOX` in the row), so its DNS servers and
  routing rules apply.
- The Ping button shows `…` while the measurement is running, then the
  measured latency or `timeout`; the row detail stays focused on the profile.
- **WireGuard and AmneziaWG profiles run in a userspace netstack** while the
  app stays disconnected. The probe starts the same `.conf` in `amneziawg-go`
  with a gVisor userspace TCP/IP stack, exposes it as a loopback SOCKS5
  listener, and then measures HTTP TTFB through it with the same strict
  best-of-three rule. It never takes the VpnService slot, so a stored native
  config can be measured without dropping the live connection. On desktop the
  same measurement runs through the bundled `bamdad-wg` sidecar on a temporary
  loopback SOCKS port, so `.conf` profiles are probe-able there too. The
  desktop sidecar also implements SOCKS5 UDP ASSOCIATE, so tunnel mode carries
  UDP (including QUIC and DNS) as well as TCP. This is the same idea as WG
  Tunnel's `wireproxy-awg` proxy mode: the config carries real traffic in
  userspace instead of only answering a handshake.
- **Probes work while connected.** The active proxy profile is measured through
  the live local SOCKS listener; other profiles use isolated temporary
  cores/sidecars. Saved profile endpoint host routes are kept outside the
  active desktop TUN/Android VpnService, so those probe transports use the
  physical network instead of looping through the live tunnel. On desktop the
  tunnel helper's control file adds bypass routes for profiles added or edited
  while connected before they are probed; Android cannot change an active
  VpnService route set without reconnecting, so it shows a reconnect notice.
  Normal traffic still follows the VPN, and native WireGuard/OpenVPN probes
  never take the live VPN slot.
- **OpenVPN runs in userspace on Android and desktop.** Android gives OpenVPN 3
  one end of a packet socketpair instead of the VpnService tun. On Linux and
  macOS the bundled `bamdad-ovpn` sidecar runs the same official OpenVPN 3 core
  and bridges its packet fd to a Go gVisor netstack over localhost UDP, then
  exposes SOCKS5 to the app. The same strict HTTP TTFB rule applies, and the
  transport/rekey behavior matches the official core. `dev tap` (layer-2)
  profiles are rejected with a clear message. On Windows the POSIX packet fd is
  replaced by the official `ExternalTun` hook driving a Winsock UDP bridge into
  the same Go netstack; tunnel mode uses the bundled Wintun/tun2socks path.
  Credentials are handed over in a mode-0600 file rather than argv, and
  `auth-user-pass` file references are inlined at import when the file is part
  of the same ZIP. `scripts/bench-ovpn-throughput.sh` (see the
  `Throughput benchmarks` workflow) measures the same local OpenVPN server
  through the official client with DCO, the official client with `--disable-dco`,
  and Bamdad's userspace netstack, so regressions and the userspace overhead
  are visible instead of guessed. Both ends run on one runner, so the official
  kernel path is memory-bound; treat the numbers as a regression baseline, not
  as a prediction for a real WAN link. The sidecar also exposes an HTTP proxy
  on the configured HTTP port, so macOS/Linux system proxy settings and
  Windows' single manual proxy work for OpenVPN too.
- **IPSec/IKEv2** still needs the charon VpnService tun and shows `—`.
  Bamdad does not currently implement L2TP/IPSec; `.sswan` profiles are
  strongSwan IKEv2, not L2TP. L2TP would be a separate PPP/L2TP/IPSec backend,
  not a probe-only change.
This deliberately gives up the lowest-possible proxy latency number in exchange
for not showing a green ping for a config that cannot resolve or carry traffic.

Results are shown per row (green/amber/red) and stream in as each probe
finishes, so a slow config no longer holds back the rest of the list.

## Repository layout

```
crates/
  bamdad-core/
    proto/command.proto       Xray StatsService definition
    src/kind.rs               core adapter identity / paths / env vars
    src/binary.rs             resolve + install per core
    src/link.rs               ProxySpec + Xray/sing-box renderers
    src/config.rs             profiles, migration, telemetry injection
    src/engine.rs             process lifecycle + per-core telemetry
    src/probe.rs              protocol-aware latency probes
    src/stats.rs              Xray gRPC + sing-box Clash HTTP
    src/system_proxy.rs       OS proxy toggles
  bamdad-app/
    ui/app.slint              responsive shell
    ui/pages.slint            profiles / settings (with logs)
    ui/components.slint       primitives, profile rows, ping button
    ui/theme.slint            design tokens
    ui/models.slint           ProfileRow
    src/controller.rs         UI ↔ engine bridge, profiles, pings
crates/bamdad-app/android/   NativeActivity + Gradle Android project
.github/workflows/           desktop matrix, Android APK, tagged releases
scripts/
  fetch-xray.sh               install Xray-core
  fetch-singbox.sh            install sing-box
  fetch-android-cores.sh      package Android cores as libbamdad_*.so
  caged-preview.sh            headless cage + nested niri preview harness
```

## Run it

```bash
./scripts/fetch-xray.sh
./scripts/fetch-singbox.sh     # optional, enables the second core
cargo run -p bamdad-app
```

Linux build prerequisites are the usual Slint/winit ones (C toolchain,
fontconfig, Wayland/X11 headers). Windows (MSVC) and macOS build with the same
commands.

A fresh store starts empty: import a share link, a `.conf`/`.ovpn`/`.sswan`, or
a JSON config with the **+** button. The emulator smokes seed two local
"direct" profiles (`freedom`/`direct` outbound plus local SOCKS/HTTP inbounds)
to exercise the pipeline without a remote server.

### Core resolution

1. `BAMDAD_XRAY_BIN` / `BAMDAD_SINGBOX_BIN`
2. `<data>/bin/xray[.exe]` / `<data>/bin/sing-box[.exe]`
3. `xray` / `sing-box` on `PATH`

Data directory:

| OS      | Path                                               |
| ------- | -------------------------------------------------- |
| Linux   | `$XDG_DATA_HOME/bamdad` or `~/.local/share/bamdad` |
| macOS   | `~/Library/Application Support/bamdad`             |
| Windows | `%APPDATA%\bamdad`                                 |

### Build directory

`target/` is disposable and can grow to many gigabytes: every `cargo` invocation
with a different `-p`/`--target`/environment fingerprint leaves its own copy of
the workspace artifacts, and each one links the whole Slint/wgpu stack.

- `cargo clean` removes everything (a cold debug build takes a few minutes).
- `cargo clean -p bamdad-app` drops the workspace artifacts and generated UI
  directories while keeping the dependency cache warm.
- `scripts/prune-target.sh` is the periodic option: it lists (dry run) and, with
  `--apply`, deletes workspace artifacts untouched for 14 days
  (`--days N` to change, `--aggressive` to include dependency artifacts).
  Test binaries are stripped via `[profile.test] strip = "symbols"`, so they no
  longer dominate the directory.

## Cross builds and releases

CI is in `.github/workflows/native.yml` (push/PR) and `release.yml` (tags).

Desktop matrix:

| Runner | Artifact | Bundled cores |
| --- | --- | --- |
| `ubuntu-latest` | `linux-x86_64` tarball | Xray + sing-box |
| `ubuntu-24.04-arm` | `linux-aarch64` tarball | Xray + sing-box |
| `windows-latest` | `windows-x86_64` installer + portable zip | Xray + sing-box + Wintun |
| `macos-15` | `macos-aarch64` DMG + app tarball | Xray + sing-box |

macOS jobs run on GitHub-hosted `macos-15` arm64 runners first. If GitHub fails
to allocate a hosted runner (a cancelled job with no assigned runner), the
runner-fallback workflow retries the run with `macos-latest` as the fallback
pool while preserving the `macos-15` matrix/image and artifact names.

Release archives contain the app plus `bin/xray` and `bin/sing-box`; the app
resolves cores next to the executable, so a download is self-contained. The
macOS bundle contains `Bamdad.app` with the helper and sidecar, and the Windows
installer places the same payload under `%LOCALAPPDATA%\Programs\Bamdad`.

The macOS and Windows builds are **unsigned** because no signing certificates
are used. macOS bundles are ad-hoc signed, which Apple silicon requires, but
Gatekeeper still asks for a right-click → **Open** on first launch. Windows
SmartScreen may ask for **More info → Run anyway**. The installer is per-user,
so it does not require an administrator account.

Android is built as an APK with the Slint `cdylib` (`bamdad_app`) and a
`NativeActivity`. Xray and sing-box are packaged as
`jniLibs/<abi>/libbamdad_xray.so` and `libbamdad_singbox.so`. Android extracts
those to `nativeLibraryDir` with the executable bit set, and the resolver starts
them as child processes. `jniLibs` and signing files are gitignored.

Create a release by advancing the version, merging to `main`, waiting for the
native workflow to rebuild the strongSwan artifact, then pushing a tag:

```bash
./scripts/bump-version.sh
git tag vX.Y.Z
git push origin vX.Y.Z
```

The workflow produces signed APKs (`arm64-v8a`, `x86_64`, universal) and
desktop archives, then creates a GitHub Release with a checksum file. Android
signing is configured through repository secrets:

- `ANDROID_KEYSTORE_BASE64`
- `ANDROID_KEYSTORE_PASSWORD`
- `ANDROID_KEY_PASSWORD`
- `ANDROID_KEYSTORE_ALIAS`

The Android build reads `BAMDAD_VERSION_NAME`/`BAMDAD_VERSION_CODE` (the release
workflow fills them from the tag and run number). The app also supports
`bamdad --version` before starting the GUI.

## Caged Wayland previews

> **Never test the GUI in your live session.** Do not run the app, `grim`,
> `wtype`, or `ydotool` against your working Wayland/niri desktop. Use the
> caged stack below for every run, screenshot, and interaction test. See
> `AGENTS.md` for the full rule.

`scripts/caged-preview.sh` starts an **isolated** compositor stack:

```
cage (headless wlroots) → nested niri → Bamdad
```

It does not render into or control the caller's live session, and by default it
uses a throwaway data dir under `/tmp`, so real profiles are never touched.

```bash
# Start and capture a desktop-sized screenshot
./scripts/caged-preview.sh start
./scripts/caged-preview.sh shot /tmp/bamdad.png 1100

# Phone-sized preview with an isolated profile store
BAMDAD_PREVIEW_PAGE=0 BAMDAD_PREVIEW_PING=1 \
  ./scripts/caged-preview.sh start
./scripts/caged-preview.sh shot /tmp/bamdad-phone.png 380
./scripts/caged-preview.sh stop
```

Useful options:

- `BAMDAD_CAGE_DATA=/path/to/data` — reuse a specific data dir (app reads
  `<data>/bamdad`).
- `BAMDAD_CAGE_BIN=/path/to/bamdad` — use a release build.
- `BAMDAD_PREVIEW_PAGE=0..1` — open Profiles or Settings.
- `BAMDAD_PREVIEW_PING=1` — run "Ping all" at startup.
- `BAMDAD_PREVIEW_LOGS=1` — open the fullscreen log view at startup.
- `BAMDAD_PREVIEW_LOG_FILE=1` — mirror app log lines to `preview.log` in the
  data directory (caged runs cannot scroll the log view).
- `BAMDAD_PREVIEW_LICENSES=1` — open the open-source licenses screen.
- `BAMDAD_PREVIEW_CONNECT=1` — connect the selected profile at startup.
- `BAMDAD_PREVIEW_MOBILE=1` — force the phone layout on the desktop build.
- `BAMDAD_PREVIEW_SETTINGS_SCROLL=-430` — scroll Settings by that many pixels
  (negative scrolls down).
- `BAMDAD_PREVIEW_OPEN=menu|manual|import|subscription` — open an overlay.
- `BAMDAD_PREVIEW_TOAST="success:message"` or `"error:message"` — show a toast
  on startup (used to check the fade-in, close button, and progress bar).
- `BAMDAD_PREVIEW_WARNING=1|backup` — open the sensitive-log or backup warning dialog.
- `BAMDAD_PREVIEW_SPLIT_APPS="pkg.one, pkg.two"` — feed a split-apps selection.

The preview hooks are development-only environment variables.

## Tests

```bash
cargo test -p bamdad-core
```

The suite includes:

- share-link parsing and both native renderers,
- profile migration and telemetry injection for both cores,
- protocol-aware latency,
- a real Xray smoke test (stdin config, SOCKS listener, gRPC stats, clean stop),
- a real sing-box smoke test (file config, SOCKS listener, Clash API, clean stop).

Both smoke tests skip automatically when the corresponding core is not
installed. Android behavior is covered by emulator jobs in
`.github/workflows/android-smoke.yml`: the launch/VPN smoke
(`scripts/android-smoke.sh`) plus a UI smoke (`scripts/android-ui-smoke.sh`)
that opens Settings, saves a split-apps selection, opens the document picker,
launches the QR scanner, and renders the manual profile form.

## Supported profiles

Custom Xray JSON configs may use `geosite:`, `geoip:` and `ext:*.dat` routing
rules. Android bundles `geosite.dat`, `geoip.dat` and
`geoip-only-cn-private.dat` in the APK and copies them to `<data>/assets` on
first launch; desktop `scripts/fetch-xray.sh` installs the same files next to
the bundled cores. A config's `remarks` field becomes the profile name when it
is present.


| Input | Status |
|---|---|
| VLESS over TCP/Reality, WS, gRPC, HTTP/2, HTTPUpgrade, XHTTP/SpliHTTP | supported |
| VLESS TLS/Reality, `flow`, WS early data (`ed`/`eh`), gRPC `mode=multi`, XHTTP `mode`/`extra` | supported |
| VMess (TCP/WS/gRPC/HTTP) | supported |
| Trojan (TLS/WS/gRPC) | supported |
| Shadowsocks SIP002 / legacy links | supported |
| Custom Xray or sing-box JSON | paste it into the Import box (must contain an `outbounds` array) |
| Subscriptions | supported (import, refresh, reorder) |
| Libre `node.conf` | imported from a file or ZIP |
| `.ovpn` (inline or external CA/cert/key/tls-auth/tls-crypt/dh/pkcs12) | supported on Android |
| WireGuard / AmneziaWG `.conf` | supported on Android and Linux/macOS/Windows |
| SSR, SIP003 plugins (`obfs`, `v2ray-plugin`) | not yet |
| Hysteria2, TUIC | not yet |
| IPSec/IKEv2 `.sswan` | Android: certificates (tested) and EAP username/password (plumbed, untested); no PSK, IKEv1, or L2TP |

XHTTP is Xray-only; imports that select sing-box are switched to Xray
automatically. Link-based profiles are regenerated from their stored share link
on startup, so config fixes apply without re-importing.

A subscription's group name comes from its `profile-title` header (decoded when
the provider sends `base64:...`). Providers that ship the generic word
"Subscription" fall back to the subscription URL's domain instead of showing
the raw header value.

## Android VPN

Android has no general app-level proxy setting. Local SOCKS/HTTP listeners are
only useful to apps that can be configured manually. For system-wide routing,
Bamdad uses an Android `VpnService` TUN and forwards it to the core's local
SOCKS listener with the MIT
[hev-socks5-tunnel](https://github.com/heiher/hev-socks5-tunnel) C library
loaded in-process (`libbamdad_hev.so`, built by `scripts/fetch-android-hev.sh`).
That replaces the old separate Go tun2socks child process and its extra runtime,
network stack and loopback process hop with a lightweight lwIP forwarder that
reads the VpnService descriptor directly. The core process stays excluded from
the VPN so its outbound connections use the physical network.

The VPN is started automatically when the core reaches `Running`; Android asks
for VPN consent on first use. Desktop keeps the system-proxy path.

Native protocols take the same slot instead of the proxy forwarder: WireGuard and
AmneziaWG through `amneziawg-android`, OpenVPN through the pinned OpenVPN 3
core with a Bamdad-owned `VpnService`. Global settings apply to all of them:
custom DNS, per-app split tunneling, bypass CIDRs, and the kill-switch sinkhole
that holds the slot whenever no tunnel is connected. The split-tunneling picker
is searchable, shows each app's icon, display name and package, and sorts by
name, package, system/user apps or current selection. Emulator smoke tests
verify the VPN lifecycle (sinkhole → tunnel → sinkhole), and the native
WireGuard, AmneziaWG, OpenVPN, and IPSec smokes seed custom DNS and a bypass
CIDR, then assert the VPN carries the DNS and leaves the bypass prefix on the
physical link. User-like native smokes also cover default DNS (`1.1.1.1`) with
an endpoint bypass collision, split-exclude mode, IPv4-only AmneziaWG profiles
whose `AllowedIPs` include `::/0` (no IPv6 route/leak), API 33+
`excludeRoute` handling, and fast app-UID HTTP while a userspace probe runs
with a distinct peer identity.

`KillSwitchService` is the only service advertising `android.net.VpnService`,
so Android always-on starts the sinkhole deterministically instead of a
backend without a profile. The emulator smoke enables always-on, reboots, and
checks that the sinkhole owns the slot and blocks traffic until the user
connects.

## Desktop OpenVPN

Linux and macOS run `.ovpn` profiles through a bundled sidecar built on the
same official OpenVPN 3 Core Library used on Android. `bamdad-ovpn-core` is a
thin host around the upstream client API: it supplies a `TunBuilder` that
returns a connected localhost UDP socket instead of a kernel TUN, then
`bamdad-ovpn` pumps those raw IP packets into gVisor and exposes SOCKS5 plus
traffic counters. Protocol, TLS, `tls-auth`/`tls-crypt`, `.ovpn` parsing and
rekeying remain upstream code. Proxy mode needs no elevation; the existing
desktop TUN helper and tun2socks can carry system traffic as usual. The
sidecar is built and smoke-tested against the repository OpenVPN test server
(`tls-crypt`, user/password, UDP and 10-second rekey).

## Desktop native WireGuard / AmneziaWG

Linux, macOS, and Windows run the same `.conf` through a bundled userspace
sidecar (`bamdad-wg`). The sidecar uses `amneziawg-go` and a gVisor netstack,
exposes a loopback SOCKS5 listener, and reports byte counters on a loopback
HTTP endpoint. Bamdad supervises it like a core, then the existing desktop TUN
helper/tun2socks routes system traffic into it. The WireGuard endpoint is
bypassed from the TUN so the UDP transport cannot loop back into the tunnel.
This needs no kernel WireGuard module and no platform VPN API. OpenVPN uses
the same userspace model on Linux/macOS through `bamdad-ovpn`; Windows and
IPSec remain pending.

## IPSec/IKEv2 protocol support

| Flavour | Status |
|---|---|
| IKEv2, certificate auth (`ikev2-cert`, `ikev2-cert-eap`) | works; the emulator smoke covers `ikev2-cert` end to end |
| IKEv2, EAP username/password (`ikev2-eap`) | plumbed through the profile (`<type>`, `<username>`, `<password>`); needs a server that accepts EAP, so it is not exercised in CI |
| IKEv2, PSK | not supported |
| IKEv1 (aggressive/main mode, XAuth) | not supported |
| L2TP/IPSec | not supported |

Why: Bamdad drives strongSwan's own Android frontend, and that frontend
hard-codes IKEv2 (`android_service.c`) and only builds certificate or EAP
authentication configs. There is no PSK credential lookup and no IKEv1
initiator in it, so those modes would need a native patch (PSK: a
`get_shared` credential implementation plus an auth-class config) rather than
app-side code. L2TP is a different protocol stack altogether — it needs an L2TP
daemon and PPP, which neither strongSwan nor Android expose to apps; Android's
built-in L2TP/IPsec system VPN cannot be created by third-party apps either.

## IPSec/IKEv2 groundwork

strongSwan 6.0.4 is vendored as a submodule and its Android frontend is built by
`scripts/build-strongswan-android.sh`, which stages a copy of the tree,
generates the sources the autotools build normally produces (ASN.1 OIDs,
static proposal keywords, the settings parser/lexer), builds a static
`libcrypto` from OpenSSL 3.5.4, and runs strongSwan's own `ndk-build` project.

The result is one set of libraries per ABI — `libcharon.so`,
`libandroidbridge.so` (the JNI layer used by `CharonVpnService`),
`libstrongswan.so`, `libipsec.so`, and the plugins — uploaded from CI as
`bamdad-strongswan-android`.

APKs package those libraries (debug builds from the same workflow, release
builds from the last CI artifact) and the IpSec backend drives
`org.strongswan.android.logic.CharonVpnService`, the class name the JNI symbols
bind to.

The backend is now wired: `.sswan` profiles are detected on import, the Kotlin
`IpSecBackend` starts `CharonVpnService`, charon negotiates IKEv2 with a
generated connection config, and its state codes map onto Bamdad's tunnel
events. Certificate-based profiles can embed their CA, client certificate, and
PKCS#8 key directly in the XML, so a profile is self-contained; strongSwan's
Android frontend itself does not support PSK, so neither does Bamdad yet.

An emulator smoke runs a strongSwan responder with a throwaway CA, connects,
checks that the CHILD_SA is ESTABLISHED on both ends, that charon built the tun
device, and that disconnecting releases it again.

## Desktop TUN

Desktop traffic can leave through a real TUN device instead of the system
proxy (Settings → Local listeners → **Tunnel mode**). The chain is:

```
bamdad (user) -> elevation -> bamdad-tun-helper (root) -> tun2socks -> core SOCKS
```

Elevation is `pkexec` on Linux, an `osascript` administrator prompt on macOS,
and a UAC prompt through PowerShell on Windows.

- `bamdad-tun-helper` opens the TUN device, assigns `10.255.0.1/24`, points the
  default route at it, keeps the profile endpoint on the physical link with
  host routes, and holds the descriptor open. On Linux it opens
  `/dev/net/tun`; macOS uses a `utun` device; Windows lets the sidecar create a
  Wintun adapter and then configures it. On SIGINT/SIGTERM or when the app's
  stop file appears it restores the previous routing and removes its routes. A
  state file lets `down --state FILE` recover after an interrupted run.
- `bamdad-tun2socks` is xjasonlyu/tun2socks built for the host by
  `scripts/fetch-desktop-tun2socks.sh`; the helper hands it the tun descriptor
  as fd 3 and it forwards into the core's SOCKS listener. On Linux and macOS
  the helper keeps root only for the device and routing, then drops the
  sidecar to the app's uid/gid (including supplementary groups) before exec.
  On Windows the sidecar stays in the elevated process.
- DNS follows the tunnel. On Linux the helper points systemd-resolved at the
  tunnel device with a `~.` routing domain when that is available, otherwise it
  swaps `/etc/resolv.conf` for the configured servers and keeps the original
  next to it. macOS rewrites the DNS servers of every active network service
  with `networksetup` and restores the previous values on the way down;
  Windows sets the resolver on the Wintun adapter, which disappears with the
  adapter. Xray/sing-box tunnel-mode DNS upstreams point at a helper-owned
  loopback DNS-over-TCP relay whose outbound sockets bind to the physical
  interface, so the core's own DNS queries cannot be captured by its TUN and
  looped back through tun2socks.
- IPv6 cannot bypass a full tunnel on any desktop: every helper adds
  `fd00::1/64` and captures IPv6 with the `::/1` + `8000::/1` split (leaving the
  real v6 default untouched), so v6 flows go through tun2socks too and fail
  closed if the core has no v6 egress. Split tunnels leave IPv6 alone unless an
  explicit IPv6 route is configured.
- The app passes its process id (`--parent-pid`); if it dies, the helper tears
  the tunnel down and restores routing, resolver settings, and the state file
  instead of leaving the machine pointing at a dead device.
- Failures are visible before the bar turns green: tunnel mode stays
  Connecting until the helper TUN is live and its traffic path is checked, and
  system-proxy mode stays Connecting until the OS proxy command succeeds. A
  failure reports `Desktop tunnel failed` or `System proxy failed` instead of
  pretending to protect the session.
- The kill switch means the same thing as on Android: when the core dies the
  tunnel stays up and traffic is blocked (`Core error · traffic blocked`)
  instead of silently falling back to the physical route. A reconnect keeps the
  same helper TUN in place while the core restarts on the same listener, so the
  blocked gap has no routing handover, and a helper or tunnel-start failure is
  fed back into the connection state machine instead of leaving a green status
  over unprotected traffic. If tun2socks or a native sidecar payload exits, the
  helper keeps the TUN/routes/DNS and respawns it while notifying the app to
  reconnect, and a failed through-tunnel health check likewise reconnects
  without dropping an active helper TUN under the kill switch; the helper
  process crashing itself remains the documented privileged-sinkhole residual.
- Core `freedom`/`direct` outbounds are bound to the physical interface in
  desktop tunnel mode and sing-box's dynamic interface detection is disabled,
  so direct rules (including the generated private-IP rule) and Direct
  profiles cannot loop through the core's own TUN. Native OpenVPN hostname
  remotes are resolved and added as physical endpoint bypasses before the
  helper installs routes/DNS, and helpers ignore server-pushed route commands
  so they cannot widen split capture or replace a bypass.
- In tunnel mode the helper (and its DNS relay) starts after the core opens its
  local listener but before proxy verification, so the core's relay-backed DNS
  is live for bootstrap and the OS path is checked before Connected. The UI
  stays in Connecting until both the HTTPS probe through the core and the OS
  proxy/TUN path succeed, and stops the helper on disconnect or error, which
  restores routing.

The DNS servers come from Settings → Custom DNS (falling back to 1.1.1.1 and
8.8.8.8). The helper and sidecar ship inside every desktop package; the Windows
package also includes `wintun.dll`.

**Tunnel routes** (Settings → Local listeners, desktop) turns the tunnel into a
split tunnel: when the field holds one or more CIDRs, only those prefixes are
routed into the device — the default route, DNS, and IPv6 stay untouched.
Bypass prefixes (profile endpoints, Allow LAN, country ranges) are subtracted
from those routes before installation and on live bypass updates. Leave it
empty to route everything.

### macOS

`bamdad-tun-helper` also builds for macOS: it opens a `utun` device through
`PF_SYSTEM`, assigns the address/MTU, routes either a list of prefixes
(`--route`) or everything (`--default`, via the `0.0.0.0/1` + `128.0.0.0/1`
split so the original default is untouched) with the endpoint kept on the
physical gateway, and removes everything on stop or when the parent process
disappears. `scripts/test-macos-tun-helper.sh` runs that on a macOS runner
using only a TEST-NET prefix, so the runner's default route is never at risk.

utun frames carry a 4-byte address-family header that tun2socks does not
expect, so the helper interposes a socketpair: packets read from utun are
stripped to plain IP, forwarded to the sidecar on fd 3, and the header is
re-added on the way back. The helper also writes its pid into the state file so
a privileged `kill` can stop it after a crash.

DNS is applied with `networksetup -setdnsservers` for every active network
service, remembering the previous servers so custom DNS settings are restored
on the way down.

The app asks for an administrator password once per connection with
`osascript ... with administrator privileges`. Disconnecting writes a stop file
instead of prompting again; the helper restores routing and DNS and exits. The
helper, sidecar and cores ship inside `Bamdad.app`. The helper's routing and
utun frame adapter are exercised on the macOS CI runner; the password prompt
itself needs a real desktop session.

### Windows

`bamdad-tun-helper` compiles for Windows and drives the chain in the same way:
the sidecar creates a Wintun adapter (`--device tun://bamdad0`), and the helper
waits for it, assigns the address/MTU, installs routes (`--route`, or the same
`/1` split for `--default` with endpoint host routes) and per-interface DNS, and
tears everything down on exit.

The app raises a UAC prompt through PowerShell, waits for the helper's state
file, and stops it with the same stop file used on macOS. The Wintun user-space
driver is now shipped next to `bamdad-tun2socks.exe`, and the installer puts
both in `%LOCALAPPDATA%\Programs\Bamdad`.

`scripts/test-windows-tun-helper.sh` runs on the hosted Windows runner and
checks the Wintun adapter, address, MTU, route, graceful `down --state`, and
stop-file teardown. The only Windows-specific step that still needs a real
desktop is the interactive UAC prompt.

Outside tunnel mode the Windows system proxy uses WinINET's per-connection
options for the LAN connection and every dial-up/PPPoE/VPN connectoid, announces
the change so running applications refresh, and restores any user PAC/auto
flags on disconnect. The Windows proxy protocol matrix in CI runs the Xray and
sing-box protocol cases, including Trojan WebSocket/TLS, on `windows-latest`.

`scripts/test-desktop-tunnel.sh` proves the whole chain in CI: a network
namespace with a veth "internet", a real sing-box SOCKS core, the helper and
tun2socks, then `curl` must reach a host HTTP server through the tunnel and the
original routing must be back after the helper stops.

## Current limits / roadmap

1. **Desktop TUN** — Linux, macOS and Windows: tunnel mode, helper, sidecar,
   DNS, and CI coverage. Linux has the end-to-end namespace test, macOS has
   utun/routing tests, and Windows now has a blocking Wintun/route/stop-file
   test. macOS and Windows still need an interactive UAC/password pass; IPv6 is
   covered on all three desktops.
2. ~~**Subscriptions**~~ — imports, refresh, reordering, and latency sorting
   are in place.
3. ~~**Real-delay probe**~~ — proxied `generate_204` requests now drive the
   proxy latency numbers.
4. **Routing editor** — per-app split tunneling, custom DNS, and bypass
   routes already apply to the proxy, WireGuard/AmneziaWG, OpenVPN, and IPSec
   tunnels; a profile-aware routing editor is next.
5. **Packaging** — bundle sidecars, AppImage/MSI/.app, auto-update, tray mode.
6. **Kernel acceleration** — kernel WireGuard and OpenVPN DCO/native TUN on
   Linux/Windows, plus a macOS NetworkExtension; AmneziaWG stays userspace.
   The phased plan, safety rules, and benchmark matrix are in
   [`docs/KERNEL_BACKENDS.md`](docs/KERNEL_BACKENDS.md).

## Licensing

Bamdad is GPL-3.0-only. Settings → **Open-source licenses** lists every
bundled component with its version and license. Proxy cores are shipped as
separate executables:
Xray-core is MPL-2.0 and sing-box is GPL-3.0. Android native transports use
Apache-2.0 `amneziawg-android`, MPL-2.0 OpenVPN 3, and GPL-2.0-or-later
strongSwan. Include each component's license and the
`geoip.dat`/`geosite.dat` notices in release artifacts.

## Versioning

Bamdad uses an odometer-style version: `major.minor.patch`, where `patch` is a
single digit and rolls over into `minor`:

```
0.3.8 -> 0.3.9 -> 0.4.0
```

There is no standard SemVer name for this; it is a base-10 (odometer) carry
scheme. Use `scripts/bump-version.sh` to advance it. For a milestone release
(for example `0.10.0 -> 1.1.0`) set the version by hand in `Cargo.toml`, run
`cargo update -w` so `Cargo.lock` follows, and update the default in
`crates/bamdad-app/android/app/build.gradle.kts`. After a release, advance the
version before starting the next cycle.
