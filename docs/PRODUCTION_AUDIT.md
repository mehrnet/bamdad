# Production audit

This is the working list of cross-platform production gaps that are not covered
by the normal release tests. It is intentionally concrete: a finding is only
closed when there is a test or a reproducible CI check for it.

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

## Open — native Android 16 KiB pages (high)

Android 15 devices may use 16 KiB pages. All native libraries loaded by the app
must have LOAD segments aligned to at least `0x4000`. The v1.3.6 arm64 audit was:

```
16K  libbamdad_app.so
16K  libbamdad_xray.so
4K   libandroidbridge.so
4K   libbamdad_awg_go.so
4K   libbamdad_openvpn3.so
4K   libbamdad_singbox.so
4K   libbamdad_tun2socks.so
4K   libcharon.so / libimcv.so / libipsec.so / libstrongswan.so / libtnccs.so / libtncif.so / libtpmtss.so
```

Required work:

- Pass `-Wl,-z,max-page-size=16384` to the CMake/autotools/NDK link steps for
  OpenVPN 3, strongSwan, and the JNI bridge.
- Add `-ldflags=-extldflags=-Wl,-z,max-page-size=16384` (and external linking
  where needed) to the AmneziaWG and tun2socks Go builds.
- Build sing-box from source with the same linker page size instead of using
  the upstream prebuilt binary.
- Run `scripts/verify-android-16k.sh` on both release APKs and make it a
  blocking release step.

Until this is done, 16 KiB-page Android 15 devices are unsupported even though
the app and Xray are already aligned.

## Open — packaging and signing (high)

- macOS: release is a bare `.tar.gz`; no `.app` bundle, no Developer ID
  signature, no notarization. Gatekeeper warns users.
- Windows: release is a `.zip`; no Authenticode signature, MSI/NSIS installer,
  or SmartScreen reputation.
- No in-app update check or update channel. Users must manually replace files.

These need external certificates/secrets. The workflow should build the
unsigned installer/bundle unconditionally and run signing/notarization only
when the corresponding secrets are present.

## Open — desktop tunnel parity (high)

- Linux has the full TUN helper and CI end-to-end coverage.
- macOS has a helper implementation but the app still uses the proxy path.
- Windows has helper code but no shipped Wintun path/installer.

Linux is the only desktop platform with full-tunnel mode today. Proxy/system-
proxy mode remains available on macOS/Windows.

## Open — live networking tests (medium-high)

- **Android handover/always-on:** hosted emulators can simulate airplane mode,
  Wi-Fi/data toggles, and always-on VPN settings, but cannot reproduce real
  Wi-Fi↔cellular roaming or carrier captive portals. Add an emulator smoke test
  for reconnect and always-on, and keep a physical-device matrix for the rest.
- **Custom DNS/bypass live tests:** add a lab test that resolves through the
  configured resolver and verifies a bypass CIDR leaves over the physical
  interface for proxy, WireGuard, OpenVPN, and strongSwan. Config-generation
  tests already pass; live route/DNS assertions do not.
- **Desktop proxy commands:** `gsettings`/KDE/macOS `networksetup`/Windows
  `netsh` vary by desktop environment; test the command paths and startup
  cleanup on each runner.

## Open — secrets at rest (medium)

`profiles.json` is plaintext inside the app sandbox. This matches the default
storage of v2rayNG and v2rayN:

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

- Slint does not yet expose screen-reader labels/roles for the main controls.
- Font sizes are fixed px values; a large-text/UI-scale mode is not available.
- UI strings are English-only; profile names already support RTL, but the shell
  does not.
- No crash/ANR reporting or tunnel-failure diagnostics export. An opt-in local
  diagnostics bundle (logs + versions + last status) should be added before
  considering any remote telemetry.

## Open — CI matrix (medium)

Desired matrix: Android API 29/33/35 plus a 16 KiB-page emulator, macOS/Windows
TUN helpers, IPv6-only networks, and captive-portal simulation. The existing
Linux TUN end-to-end test is the model; the Android emulator jobs should be
manual/scheduled because of runner cost and KVM availability.

## Closed / already solid

- Android signed release APKs, notification permission, backup disabled,
  foreground-service type, split-tunnel package handling.
- Custom DNS for the VPN interface, OpenVPN, strongSwan, WireGuard, and the
  Xray/sing-box core.
- Bypass routes for proxy, WireGuard, OpenVPN, strongSwan, and the desktop TUN
  helper.
- Proxy-routed subscription fetches, endpoint-RTT probing, stable subscription
  order, protocol/core labels, and consistent color emoji + math fonts.
