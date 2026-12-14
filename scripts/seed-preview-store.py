#!/usr/bin/env python3
"""Write a deterministic preview store for the caged desktop screenshots."""

import json
import os
import sys
import time

path = sys.argv[1]
os.makedirs(os.path.dirname(path), exist_ok=True)

awg = """[Interface]
PrivateKey = cHJldmlldy1wcml2YXRlLWtleQ==
Address = 10.0.0.2/32
DNS = 9.9.9.9

[Peer]
PublicKey = cHJldmlldy1wZWVyLWtleQ==
Endpoint = 91.107.162.214:51820
AllowedIPs = 0.0.0.0/0
PersistentKeepalive = 25
"""

ovpn = """client
dev tun
proto udp
remote 91.107.162.214 4443
resolv-retry infinite
nobind
persist-key
persist-tun
remote-cert-tls server
cipher AES-256-GCM
verb 3
"""

ss_config = {
    "outbounds": [
        {
            "type": "shadowsocks",
            "tag": "proxy",
            "server": "91.107.162.214",
            "server_port": 8388,
            "method": "aes-256-gcm",
            "password": "preview",
        }
    ]
}


def profile(**values):
    base = {
        "core": "sing-box",
        "transport": "proxy",
        "protocol": "shadowsocks",
        "address": "",
        "port": 0,
        "config": {},
        "raw_config": None,
        "source": None,
        "group_id": None,
        "group_name": None,
        "group_url": None,
        "auth_user": None,
        "auth_pass": None,
        "name_customized": False,
        "subscription_state": None,
        "config_customized": False,
    }
    base.update(values)
    return base


store = {
    "settings": {
        "socks_port": 10808,
        "http_port": 10809,
        "system_proxy": False,
        "api_addr": "127.0.0.1",
        "accent": "cyan",
        "theme": "dark",
        "custom_csd": True,
        "custom_dns": "9.9.9.9",
    },
    "profiles": [
        profile(
            id="preview-awg",
            name="sheed.conf",
            transport="amneziawg",
            protocol="amneziawg",
            address="91.107.162.214",
            port=51820,
            raw_config=awg,
        ),
        profile(
            id="preview-ss",
            name="lab-ss · Germany · Frankfurt",
            core="sing-box",
            transport="proxy",
            protocol="shadowsocks",
            address="91.107.162.214",
            port=8388,
            config=ss_config,
            source="ss://preview",
        ),
        profile(
            id="preview-fonts",
            name="🇩🇪 𝔾𝔼ℝ𝕄𝔸ℕ𝕐 𝗧𝘂𝗻 😀",
            core="sing-box",
            transport="proxy",
            protocol="shadowsocks",
            address="91.107.162.214",
            port=8388,
            config=ss_config,
            source="ss://preview",
        ),
        profile(
            id="preview-fa",
            name="🇮🇷 تهران | سرور",
            core="sing-box",
            transport="proxy",
            protocol="shadowsocks",
            address="91.107.162.214",
            port=8388,
            config=ss_config,
            source="ss://preview",
        ),
        profile(
            id="preview-ovpn",
            name="sheed.1.ovpn",
            transport="openvpn",
            protocol="openvpn",
            address="91.107.162.214",
            port=4443,
            raw_config=ovpn,
        ),
        profile(
            id="preview-sub-premium",
            name="premium node",
            group_id="sub-premium",
            group_name="premium-sub",
            group_url="https://premium.example.com/sub",
            address="198.51.100.10",
            port=443,
            config=ss_config,
        ),
        profile(
            id="preview-sub-moon",
            name="moon node",
            group_id="sub-moon",
            group_name="moon2.kovira3.ir",
            address="198.51.100.11",
            port=443,
            config=ss_config,
        ),
        profile(
            id="preview-sub-padid",
            name="padid node",
            group_id="sub-padid",
            group_name="padid-test.mehrnet.com",
            address="198.51.100.12",
            port=443,
            config=ss_config,
        ),
    ],
    "selected": "lab-ss · Germany · Frankfurt",
    "selected_id": "preview-ss",
    "default_group_name": "Default",
    "group_order": {},
    "group_name_customized": [],
    "subscriptions": {
        "https://premium.example.com/sub": {
            "title": "Premium VPN · Provider",
            "web_page": "https://premium.example.com",
            "support": "https://premium.example.com/support",
            "update_interval_hours": 12,
            "upload": 1073741824,
            "download": 34359738368,
            "total": 107374182400,
            "expire": int(time.time()) + 60 * 86400,
            "reset_day": 15,
            "announce": "EU nodes restart for maintenance at 02:00 UTC.",
            "announce_url": "https://premium.example.com/status",
            "updated_at": 4102444800,
        }
    },
}

with open(path, "w", encoding="utf-8") as handle:
    json.dump(store, handle, indent=2, ensure_ascii=False)
    handle.write("\n")
