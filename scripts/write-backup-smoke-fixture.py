#!/usr/bin/env python3
"""Writes a sanitized, full-size Bamdad backup fixture for smoke tests.

The shape mirrors a real 457-profile backup: proxy profiles with nested JSON
configs, native AmneziaWG/OpenVPN profiles with `config: null` and raw bodies,
flag/non-BMP profile names, subscription metadata, group ordering, and a ~1.5
MB UTF-8 payload. Every value is synthetic and safe to commit or upload.
"""
from __future__ import annotations

import json
import pathlib
import sys


def build(target_size: int = 1_491_323) -> dict:
    profiles = []
    group_main = "p18ef45f11faa827b0"
    group_selected = "p18efdcedb89c9c342"
    sub_keys = [f"https://sub.example.invalid/sub/{index}" for index in range(1, 5)]

    for index in range(451):
        host = f"node{index:03d}.example.invalid"
        profiles.append(
            {
                "id": f"p-main-{index:04d}",
                "name": f"Profile {index:03d}",
                "name_customized": index % 7 == 0,
                "core": "xray",
                "transport": "proxy",
                "protocol": "vless",
                "address": host,
                "port": 443,
                "config": {
                    "log": {"loglevel": "warning"},
                    "inbounds": [],
                    "outbounds": [
                        {
                            "tag": "proxy",
                            "protocol": "vless",
                            "settings": {
                                "vnext": [
                                    {
                                        "address": host,
                                        "port": 443,
                                        "users": [
                                            {
                                                "id": f"00000000-0000-4000-8000-{index:012d}",
                                                "encryption": "none",
                                            }
                                        ],
                                    }
                                ]
                            },
                            "streamSettings": {"network": "tcp", "security": "tls"},
                        },
                        {"tag": "direct", "protocol": "freedom"},
                    ],
                    "routing": {"rules": []},
                    "filler": "x" * (900 + (index % 5) * 250),
                },
                "source": f"vless://00000000-0000-4000-8000-{index:012d}@{host}:443?type=tcp#Profile%20{index:03d}",
                "group_id": group_main,
                "group_name": "Provider A",
                "group_url": sub_keys[0] if index % 3 else sub_keys[1],
                "config_customized": False,
            }
        )

    # Two custom proxy configs in the selected group.
    for offset in (0, 1):
        profiles.append(
            {
                "id": f"p-custom-{offset}",
                "name": f"🇩🇪 [DE] Custom {offset}",
                "name_customized": False,
                "core": "xray",
                "transport": "proxy",
                "protocol": "custom",
                "address": "",
                "port": 0,
                "config": {
                    "log": {"loglevel": "warning"},
                    "inbounds": [],
                    "outbounds": [{"tag": "direct", "protocol": "freedom"}],
                    "marker": f"custom-{offset}",
                },
                "source": "custom-config",
                "group_id": group_selected,
                "group_name": "Selected G",
                "group_url": sub_keys[2],
                "config_customized": True,
            }
        )

    # Two AmneziaWG native profiles: config: null, raw_config body.
    raw_wg = "[Interface]\nPrivateKey = AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=\nAddress = 10.0.0.2/32\n[Peer]\nPublicKey = BBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBB=\nEndpoint = wg.example.invalid:51820\nAllowedIPs = 0.0.0.0/0, ::/0\n"
    for offset in (0, 1):
        profiles.append(
            {
                "id": f"p-awg-{offset}",
                "name": f"🇫🇮 [FI] AmneziaWG {offset}",
                "name_customized": False,
                "core": "sing-box",
                "transport": "amneziawg",
                "protocol": "amneziawg",
                "address": "wg.example.invalid",
                "port": 51820,
                "config": None,
                "raw_config": raw_wg,
                "source": f"amneziawg://wg.example.invalid:51820#{offset}",
                "group_id": group_selected,
                "group_name": "Selected G",
                "group_url": sub_keys[2],
                "config_customized": False,
            }
        )

    # Two OpenVPN native profiles, one with auth_user.
    for offset in (0, 1):
        user = {"auth_user": "tester"} if offset == 0 else {}
        profiles.append(
            {
                "id": f"p-ovpn-{offset}",
                "name": f"🇩🇪 [DE] OpenVPN {offset}",
                "name_customized": False,
                "core": "sing-box",
                "transport": "openvpn",
                "protocol": "openvpn",
                "address": "vpn.example.invalid",
                "port": 443,
                "config": None,
                "raw_config": "client\ndev tun\nremote vpn.example.invalid 443 tcp\nauth-user-pass\n",
                "source": f"openvpn://vpn.example.invalid:443#{offset}",
                "group_id": group_selected,
                "group_name": "Selected G",
                "group_url": sub_keys[2],
                "config_customized": False,
                **user,
            }
        )

    selected = next(p for p in profiles if p["id"] == "p-ovpn-0")

    group_order = {
        group_selected: [
            "p-custom-0",
            "p-custom-1",
            "p-awg-0",
            "p-awg-1",
            "p-ovpn-0",
            "p-ovpn-1",
        ],
        group_main: [p["id"] for p in profiles[:451]],
    }
    for stale in range(11):
        group_order[f"p-stale-group-{stale}"] = [f"p-stale-{stale}-{i}" for i in range(stale + 1)]

    subscriptions = {
        sub_keys[0]: {
            "title": "Provider A",
            "web_page": "https://provider.example.invalid/",
            "support": "https://support.example.invalid/",
            "update_interval_hours": 12,
            "download": 35_896_151_722,
            "announce": "Welcome to the synthetic provider.",
            "updated_at": 1_798_016_156,
        },
        sub_keys[1]: {
            "title": "Provider B",
            "web_page": "https://provider-b.example.invalid/",
            "support": "https://support-b.example.invalid/",
            "update_interval_hours": 12,
            "download": 2_689_982,
            "total": 10_737_418_240,
            "expire": 1_799_323_655,
            "updated_at": 1_798_439_101,
        },
        sub_keys[2]: {
            "title": "Provider C",
            "web_page": "https://provider-c.example.invalid/",
            "update_interval_hours": 12,
            "download": 92_537_816_894,
            "total": 2_748_779_069_440,
            "expire": 1_805_015_870,
            "updated_at": 1_798_469_111,
        },
        sub_keys[3]: {
            "title": "Provider D",
            "web_page": "https://provider-d.example.invalid/",
            "update_interval_hours": 12,
            "total": 5_476_083_302_400,
            "expire": 1_799_323_655,
            "updated_at": 1_797_240_086,
        },
    }

    backup = {
        "format": "bamdad-backup",
        "version": 1,
        "app_version": "2.3.8",
        "exported_at": 1_798_493_740,
        "store": {
            "settings": {
                "socks_port": 10808,
                "http_port": 10809,
                "system_proxy": False,
                "api_addr": "127.0.0.1",
                "theme": "black",
                "accent": "cyan",
                "language": "en",
                "text_scale": "default",
                "kill_switch": False,
                "custom_dns": "",
                "split_mode": "exclude",
                "split_apps": [f"com.example.app{index}" for index in range(7)],
                "bypass_cidrs": "",
                "bypass_countries": ["IR"],
                "tunnel_mode": False,
                "tunnel_routes": "",
                "allow_lan": False,
                "reconnect_attempts": 30,
                "reconnect_max_delay_secs": 30,
                "dns_cache_enabled": True,
                "dns_cache_ttl_secs": 600,
                "compact_layout": True,
                "custom_csd": False,
                "raw_logs_warning": False,
                "http_warning": False,
                "subscription_ua": "",
                "frame_migrated": False,
            },
            "profiles": profiles,
            "selected": selected["name"],
            "selected_id": selected["id"],
            "default_group_name": "Default",
            "group_order": group_order,
            "group_name_customized": [group_selected],
            "subscriptions": subscriptions,
        },
    }

    # Trim/pad one filler string so the serialized UTF-8 file has the target
    # byte size, matching the 1.49 MB real-world backup.
    def encode(value: dict) -> bytes:
        return (json.dumps(value, ensure_ascii=False, indent=2) + "\n").encode("utf-8")

    encoded = encode(backup)
    delta = target_size - len(encoded)
    filler = backup["store"]["profiles"][0]["config"]["filler"]
    if len(filler) + delta < 0:
        raise ValueError("target size too small for generated fixture")
    backup["store"]["profiles"][0]["config"]["filler"] = filler + "x" * delta
    encoded = encode(backup)
    assert len(encoded) == target_size, (len(encoded), target_size)
    return backup, encoded


def main() -> None:
    output = pathlib.Path(sys.argv[1] if len(sys.argv) > 1 else "bamdad-backup-smoke.json")
    backup, encoded = build()
    output.write_bytes(encoded)
    store = backup["store"]
    print(
        f"wrote {output} ({len(encoded)} bytes, {len(store['profiles'])} profiles, "
        f"{len(store['subscriptions'])} subscriptions)"
    )


if __name__ == "__main__":
    main()
