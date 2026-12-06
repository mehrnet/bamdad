#!/usr/bin/env bash
# Android always-on VPN starts the package's VpnService by action. With several
# matching services the choice is ambiguous, so exactly one service must own
# android.net.VpnService and it must be the sinkhole.
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
MANIFEST="${1:-$ROOT/crates/bamdad-app/android/app/src/main/AndroidManifest.xml}"

python3 - "$MANIFEST" <<'PY'
import sys
import xml.etree.ElementTree as ET

path = sys.argv[1]
android = "{http://schemas.android.com/apk/res/android}"
tools = "{http://schemas.android.com/tools}"
root = ET.parse(path).getroot()
owners = []
for service in root.findall(".//service"):
    for action in service.findall("./intent-filter/action"):
        if action.get(tools + "node") == "remove":
            continue
        if action.get(android + "name") == "android.net.VpnService":
            owners.append(service.get(android + "name"))
            break

# Source manifests use ".KillSwitchService"; merged manifests use the fully
# qualified "com.mehrnet.bamdad.KillSwitchService".
short = [name.rsplit(".", 1)[-1] for name in owners if name]
if short != ["KillSwitchService"]:
    print("android-vpn-services: expected only KillSwitchService, found", owners)
    sys.exit(1)
print("android-vpn-service-ok")
PY
