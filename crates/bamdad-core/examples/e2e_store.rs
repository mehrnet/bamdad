//! Write a deterministic profile store for the desktop UI e2e matrix.
//!
//!   BAMDAD_E2E_SELECTED=xray-vless \
//!   BAMDAD_E2E_WG_CONF=... BAMDAD_E2E_OVPN_CONF=... \
//!   cargo run -p bamdad-core --example e2e_store -- /path/to/profiles.json

use std::path::PathBuf;

use bamdad_core::config::{AppSettings, Profile, Store};
use bamdad_core::{link, CoreKind, Transport};

const UUID: &str = "11111111-2222-3333-4444-555555555555";
const PASSWORD: &str = "bamdad-e2e-pass";

fn host() -> String {
    std::env::var("BAMDAD_E2E_HOST").unwrap_or_else(|_| "127.0.0.1".to_string())
}

fn vless(port: u16) -> String {
    format!(
        "vless://{UUID}@{}:{port}?security=none&type=tcp#e2e-vless",
        host()
    )
}

fn trojan(port: u16) -> String {
    format!(
        "trojan://{PASSWORD}@{}:{port}?security=none#e2e-trojan",
        host()
    )
}

fn shadowsocks(port: u16) -> String {
    use base64::Engine as _;
    let userinfo =
        base64::engine::general_purpose::STANDARD.encode(format!("aes-256-gcm:{PASSWORD}"));
    format!("ss://{userinfo}@{}:{port}#e2e-ss", host())
}

fn vmess(port: u16) -> String {
    use base64::Engine as _;
    let body = serde_json::json!({
        "v": "2",
        "ps": "e2e-vmess",
        "add": host(),
        "port": port.to_string(),
        "id": UUID,
        "aid": "0",
        "scy": "auto",
        "net": "tcp",
        "type": "none",
        "host": "",
        "path": "",
        "tls": "",
    });
    format!(
        "vmess://{}",
        base64::engine::general_purpose::STANDARD.encode(serde_json::to_string(&body).unwrap())
    )
}

fn proxy_profile(core: CoreKind, id: &str, url: &str) -> Profile {
    let spec = link::parse(Some(id), url).expect("test link");
    let mut profile = Profile::from_spec(&spec, core);
    profile.id = id.to_string();
    profile.name = format!("E2E {id}");
    // The test servers live on loopback. Xray's private-IP rule is for the
    // destination, not the outbound server, but keeping the rule here made
    // the macOS VMess path silently stall. The data matrix still exercises
    // the full generated config; this store only drives the UI.
    if core == CoreKind::Xray {
        if let Some(routing) = profile
            .config
            .get_mut("routing")
            .and_then(|value| value.as_object_mut())
        {
            routing.insert("rules".into(), serde_json::json!([]));
        }
    }
    profile
}

fn native_profile(id: &str, name: &str, transport: Transport, raw: Option<String>) -> Profile {
    Profile {
        id: id.to_string(),
        name: name.to_string(),
        name_customized: false,
        core: CoreKind::SingBox,
        transport,
        protocol: match transport {
            Transport::WireGuard => "wireguard",
            Transport::AmneziaWg => "amneziawg",
            Transport::OpenVpn => "openvpn",
            _ => "native",
        }
        .to_string(),
        address: host(),
        port: match transport {
            Transport::OpenVpn => 1194,
            Transport::WireGuard | Transport::AmneziaWg => 51820,
            _ => 0,
        },
        config: serde_json::Value::Null,
        raw_config: raw,
        source: None,
        group_id: None,
        group_name: None,
        group_url: None,
        auth_user: if transport == Transport::OpenVpn {
            Some("bamdad".to_string())
        } else {
            None
        },
        auth_pass: if transport == Transport::OpenVpn {
            Some("ovpn-secret".to_string())
        } else {
            None
        },
        subscription_state: None,
        config_customized: false,
    }
}

fn main() {
    let path: PathBuf = std::env::args()
        .nth(1)
        .expect("usage: e2e_store <profiles.json>")
        .into();
    let selected = std::env::var("BAMDAD_E2E_SELECTED").unwrap_or_else(|_| "xray-vless".into());
    let mut profiles = Vec::new();
    for (core, prefix, base) in [
        (CoreKind::Xray, "xray", 11443u16),
        (CoreKind::SingBox, "singbox", 15443u16),
    ] {
        profiles.push(proxy_profile(
            core,
            &format!("{prefix}-vless"),
            &vless(base),
        ));
        profiles.push(proxy_profile(
            core,
            &format!("{prefix}-vmess"),
            &vmess(base + 1000),
        ));
        profiles.push(proxy_profile(
            core,
            &format!("{prefix}-trojan"),
            &trojan(base + 2000),
        ));
        profiles.push(proxy_profile(
            core,
            &format!("{prefix}-shadowsocks"),
            &shadowsocks(base + 3000),
        ));
    }
    // A core can open its local SOCKS listener while the remote endpoint is
    // unreachable. The UI regression check connects this profile and asserts
    // that verification failure stays not-connected.
    profiles.push(proxy_profile(CoreKind::Xray, "xray-dead", &vless(65534)));
    if let Ok(conf) = std::env::var("BAMDAD_E2E_WG_CONF") {
        if let Ok(raw) = std::fs::read_to_string(conf) {
            profiles.push(native_profile(
                "wireguard",
                "E2E WireGuard",
                Transport::WireGuard,
                Some(raw),
            ));
        }
    }
    if let Ok(conf) = std::env::var("BAMDAD_E2E_OVPN_CONF") {
        if let Ok(raw) = std::fs::read_to_string(conf) {
            profiles.push(native_profile(
                "openvpn",
                "E2E OpenVPN",
                Transport::OpenVpn,
                Some(raw),
            ));
        }
    }
    let mut settings = AppSettings::default();
    settings.socks_port = 10808;
    settings.http_port = 10809;
    settings.system_proxy = std::env::var("BAMDAD_E2E_SYSTEM_PROXY").is_ok();
    if std::env::var("BAMDAD_E2E_TUNNEL").is_ok() {
        settings.tunnel_mode = true;
    }
    if let Ok(routes) = std::env::var("BAMDAD_E2E_TUNNEL_ROUTES") {
        settings.tunnel_routes = routes;
    }
    settings.theme = "dark".to_string();
    let store = Store {
        settings,
        profiles,
        selected: None,
        selected_id: Some(selected),
        ..Store::default()
    };
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    std::fs::write(&path, serde_json::to_string_pretty(&store).unwrap()).unwrap();
}
