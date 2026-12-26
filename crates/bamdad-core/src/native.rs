//! Detection and profile construction for native tunnel configs.
//!
//! Phase 1 covers WireGuard and AmneziaWG `.conf` files. The raw config is
//! kept intact and handed to the Android `amneziawg-android` backend.

use std::collections::HashMap;

use serde_json::Value;

use crate::config::{new_id, Profile};
use crate::kind::CoreKind;
use crate::link;
use crate::transport::Transport;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NativeConfig {
    pub transport: Transport,
    pub address: String,
    pub port: u16,
}

/// Detect whether `text` is a WireGuard/AmneziaWG config.
pub fn detect(text: &str) -> Option<NativeConfig> {
    let trimmed = text
        .trim_start_matches(['\u{feff}', '\u{200b}'])
        .trim_start();
    if looks_like_sswan(trimmed) {
        let address = xml_value(trimmed, "server").unwrap_or_default();
        let port = xml_value(trimmed, "port")
            .and_then(|value| value.parse().ok())
            .unwrap_or(500);
        return Some(NativeConfig {
            transport: Transport::IpSec,
            address,
            port,
        });
    }
    let has_wireguard_interface = trimmed
        .lines()
        .any(|line| line.trim().eq_ignore_ascii_case("[Interface]"));
    if !has_wireguard_interface {
        let lower = trimmed.to_ascii_lowercase();
        if lower.contains("client")
            && (lower.contains("remote ")
                || lower.contains("<ca>")
                || lower.contains("<tls-crypt>"))
        {
            let (address, port) = parse_openvpn_remote(trimmed);
            return Some(NativeConfig {
                transport: Transport::OpenVpn,
                address,
                port,
            });
        }
        return None;
    }
    if !trimmed.to_ascii_lowercase().contains("privatekey") {
        return None;
    }

    let mut transport = Transport::WireGuard;
    for line in trimmed.lines() {
        let key = line
            .split_once('=')
            .map(|(key, _)| key.trim())
            .unwrap_or("");
        if matches!(
            key,
            "Jc" | "Jmin"
                | "Jmax"
                | "S1"
                | "S2"
                | "S3"
                | "S4"
                | "H1"
                | "H2"
                | "H3"
                | "H4"
                | "I1"
                | "I2"
                | "I3"
                | "I4"
                | "I5"
        ) {
            transport = Transport::AmneziaWg;
            break;
        }
    }

    let (address, port) = parse_endpoint(trimmed);
    Some(NativeConfig {
        transport,
        address,
        port,
    })
}

/// strongSwan `.sswan` profiles are XML; Bamdad also accepts the same XML with
/// embedded `<ca>`/`<cert>`/`<key>` blocks so a profile can be self-contained.
fn looks_like_sswan(text: &str) -> bool {
    text.contains("<vpnprofile")
        || xml_value(text, "type").is_some_and(|value| value.starts_with("ikev2"))
}

/// Reads the first `<tag>value</tag>` pair. Good enough for the flat
/// `.sswan` document; no XML dependency needed.
fn xml_value(text: &str, tag: &str) -> Option<String> {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    let start = text.find(&open)? + open.len();
    let rest = &text[start..];
    let end = rest.find(&close)?;
    let value = rest[..end].trim();
    if value.is_empty() {
        None
    } else {
        Some(value.to_string())
    }
}

fn parse_openvpn_remote(text: &str) -> (String, u16) {
    for line in text.lines() {
        let mut parts = line.split_whitespace();
        if !parts
            .next()
            .is_some_and(|part| part.eq_ignore_ascii_case("remote"))
        {
            continue;
        }
        let Some(host) = parts.next() else { continue };
        let port = parts
            .next()
            .and_then(|value| value.parse().ok())
            .unwrap_or(1194);
        return (host.to_string(), port);
    }
    (String::new(), 0)
}

fn parse_endpoint(text: &str) -> (String, u16) {
    let mut in_peer = false;
    for line in text.lines() {
        let line = line.trim();
        if line.eq_ignore_ascii_case("[Peer]") {
            in_peer = true;
            continue;
        }
        if line.eq_ignore_ascii_case("[Interface]") {
            in_peer = false;
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let key = key.trim();
        let value = value.trim();
        if in_peer && key.eq_ignore_ascii_case("Endpoint") {
            if let Some((host, port)) = value.rsplit_once(':') {
                if let Ok(port) = port.parse() {
                    return (host.trim_matches(['[', ']']).to_string(), port);
                }
            }
        }
    }
    (String::new(), 0)
}

/// Build a native profile from a pasted/imported config body.
pub fn profile_from_config(name_hint: Option<&str>, text: &str) -> Option<Profile> {
    let detected = detect(text)?;
    let name = name_hint
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .map(ToOwned::to_owned)
        .unwrap_or_else(|| {
            if detected.address.is_empty() {
                format!("{} config", detected.transport.label())
            } else {
                format!(
                    "{} · {}:{}",
                    detected.transport.label(),
                    detected.address,
                    detected.port
                )
            }
        });
    Some(Profile {
        id: new_id(),
        name,
        core: crate::kind::CoreKind::SingBox,
        transport: detected.transport,
        protocol: detected.transport.label().to_string(),
        address: detected.address,
        port: detected.port,
        config: Value::Null,
        raw_config: Some(text.to_string()),
        source: None,
        group_id: None,
        group_name: None,
        group_url: None,
        auth_user: None,
        auth_pass: None,
        name_customized: false,
        subscription_state: None,
        config_customized: false,
    })
}

/// Parse an `awg://` / `wg://` / `ovpn://` subscription URI into a native
/// profile. Returns `None` for other schemes so callers can fall back to
/// [`crate::link::parse`].
///
/// ```text
/// awg://<client-key>@<host>:<port>?publickey=…&address=10.66.0.3/32&mtu=1280
///     &keepalive=25&jc=4&jmin=40&jmax=70&s1=50&s2=100&h1=…&h2=…&h3=…&h4=…#Name
/// ovpn://<base64 of the complete .ovpn>?user=…&pass=…#Name
/// ```
pub fn from_uri(name_hint: Option<&str>, uri: &str) -> Option<Profile> {
    let uri = uri.trim();
    let (scheme, rest) = uri.split_once("://")?;
    match scheme.to_ascii_lowercase().as_str() {
        "awg" | "amneziawg" | "wg" | "wireguard" => {
            let transport = if matches!(scheme.to_ascii_lowercase().as_str(), "awg" | "amneziawg")
            {
                Transport::AmneziaWg
            } else {
                Transport::WireGuard
            };
            let wireguard = parse_wireguard_uri(name_hint, transport, rest)?;
            Some(native_profile(
                wireguard.name,
                transport,
                wireguard.config,
                wireguard.address,
                wireguard.port,
                uri,
            ))
        }
        "ovpn" | "openvpn" => {
            let openvpn = parse_openvpn_uri(name_hint, rest)?;
            let detected = detect(&openvpn.config)?;
            if detected.transport != Transport::OpenVpn {
                return None;
            }
            let mut profile = native_profile(
                openvpn.name,
                Transport::OpenVpn,
                openvpn.config,
                detected.address,
                detected.port,
                uri,
            );
            profile.auth_user = openvpn.user;
            profile.auth_pass = openvpn.pass;
            Some(profile)
        }
        _ => None,
    }
}

/// Build a profile from any subscription link: a native `awg://`/`ovpn://`
/// URI, or a `vless://`/`vmess://`/`trojan://`/`ss://` share link.
pub fn profile_from_link(name_hint: Option<&str>, link_text: &str) -> Option<Profile> {
    if let Some(profile) = from_uri(name_hint, link_text) {
        return Some(profile);
    }
    let spec = link::parse(name_hint, link_text).ok()?;
    // SIP003 plugins (for example v2ray-plugin) only exist in sing-box's
    // shadowsocks outbound; everything else renders for Xray.
    let core = if spec.plugin.is_empty() {
        CoreKind::Xray
    } else {
        CoreKind::SingBox
    };
    Some(Profile::from_spec(&spec, core))
}

fn native_profile(
    name: String,
    transport: Transport,
    config: String,
    address: String,
    port: u16,
    source: &str,
) -> Profile {
    Profile {
        id: new_id(),
        name,
        core: CoreKind::SingBox,
        transport,
        protocol: transport.label().to_string(),
        address,
        port,
        config: Value::Null,
        raw_config: Some(config),
        source: Some(source.to_string()),
        group_id: None,
        group_name: None,
        group_url: None,
        auth_user: None,
        auth_pass: None,
        name_customized: false,
        subscription_state: None,
        config_customized: false,
    }
}

struct WireGuardUri {
    config: String,
    address: String,
    port: u16,
    name: String,
}

fn parse_wireguard_uri(
    name_hint: Option<&str>,
    transport: Transport,
    rest: &str,
) -> Option<WireGuardUri> {
    let rest = rest.trim_start_matches('/');
    let (body, fragment) = match rest.split_once('#') {
        Some((body, fragment)) => (body, decode_percent(fragment)),
        None => (rest, String::new()),
    };
    let (body, query) = match body.split_once('?') {
        Some((body, query)) => (body, query),
        None => (body, ""),
    };
    let (key, host_port) = body.rsplit_once('@')?;
    let private_key = decode_percent(key);
    if private_key.is_empty() {
        return None;
    }
    let (host, port) = link::parse_host_port(host_port).ok()?;
    let params = query_map(query);
    let public_key = params
        .get("publickey")
        .or_else(|| params.get("public_key"))
        .or_else(|| params.get("public-key"))
        .filter(|value| !value.is_empty())?
        .clone();

    let address = params
        .get("address")
        .filter(|value| !value.is_empty())
        .cloned()
        .unwrap_or_else(|| "10.66.0.2/32".to_string());

    let mut config = String::from("[Interface]\n");
    config.push_str(&format!("PrivateKey = {private_key}\n"));
    config.push_str(&format!("Address = {address}\n"));
    if let Some(mtu) = params.get("mtu").filter(|value| !value.is_empty()) {
        config.push_str(&format!("MTU = {mtu}\n"));
    }
    if let Some(dns) = params.get("dns").filter(|value| !value.is_empty()) {
        config.push_str(&format!("DNS = {dns}\n"));
    }
    for (query_key, field) in [
        ("jc", "Jc"),
        ("jmin", "Jmin"),
        ("jmax", "Jmax"),
        ("s1", "S1"),
        ("s2", "S2"),
        ("s3", "S3"),
        ("s4", "S4"),
        ("h1", "H1"),
        ("h2", "H2"),
        ("h3", "H3"),
        ("h4", "H4"),
        ("i1", "I1"),
        ("i2", "I2"),
        ("i3", "I3"),
        ("i4", "I4"),
        ("i5", "I5"),
    ] {
        if let Some(value) = params.get(query_key).filter(|value| !value.is_empty()) {
            config.push_str(&format!("{field} = {value}\n"));
        }
    }
    config.push_str("\n[Peer]\n");
    config.push_str(&format!("PublicKey = {public_key}\n"));
    if let Some(preshared) = params
        .get("presharedkey")
        .or_else(|| params.get("preshared_key"))
        .or_else(|| params.get("preshared-key"))
        .filter(|value| !value.is_empty())
    {
        config.push_str(&format!("PresharedKey = {preshared}\n"));
    }
    let allowed = params
        .get("allowedips")
        .or_else(|| params.get("allowed_ips"))
        .filter(|value| !value.is_empty())
        .map(String::as_str)
        .unwrap_or("0.0.0.0/0, ::/0");
    config.push_str(&format!("AllowedIPs = {allowed}\n"));
    let endpoint = if host.contains(':') {
        format!("[{host}]:{port}")
    } else {
        format!("{host}:{port}")
    };
    config.push_str(&format!("Endpoint = {endpoint}\n"));
    if let Some(keepalive) = params.get("keepalive").filter(|value| !value.is_empty()) {
        config.push_str(&format!("PersistentKeepalive = {keepalive}\n"));
    }

    let name = if !fragment.trim().is_empty() {
        fragment
    } else if let Some(hint) = name_hint.map(str::trim).filter(|value| !value.is_empty()) {
        hint.to_string()
    } else {
        format!("{} · {endpoint}", transport.label())
    };

    Some(WireGuardUri {
        config,
        // Profile.address is the server endpoint, not the tunnel address.
        address: host,
        port,
        name,
    })
}

struct OpenVpnUri {
    config: String,
    user: Option<String>,
    pass: Option<String>,
    name: String,
}

fn parse_openvpn_uri(name_hint: Option<&str>, rest: &str) -> Option<OpenVpnUri> {
    let rest = rest.trim_start_matches('/');
    let (body, fragment) = match rest.split_once('#') {
        Some((body, fragment)) => (body, decode_percent(fragment)),
        None => (rest, String::new()),
    };
    let (payload, query) = match body.split_once('?') {
        Some((payload, query)) => (payload, query),
        None => (body, ""),
    };
    let payload = decode_percent(payload);
    let decoded = decode_base64_any(&payload)?;
    let config = String::from_utf8(decoded).ok()?;
    if !config.contains("client") {
        return None;
    }
    let params = query_map(query);
    let user = params
        .get("user")
        .or_else(|| params.get("username"))
        .filter(|value| !value.is_empty())
        .cloned();
    let pass = params
        .get("pass")
        .or_else(|| params.get("password"))
        .filter(|value| !value.is_empty())
        .cloned();
    let name = if !fragment.trim().is_empty() {
        fragment
    } else if let Some(hint) = name_hint.map(str::trim).filter(|value| !value.is_empty()) {
        hint.to_string()
    } else {
        let detected = detect(&config);
        match detected {
            Some(found) if !found.address.is_empty() => {
                format!("OpenVPN · {}:{}", found.address, found.port)
            }
            _ => "OpenVPN".to_string(),
        }
    };
    Some(OpenVpnUri {
        config,
        user,
        pass,
        name,
    })
}

fn query_map(query: &str) -> HashMap<String, String> {
    let mut params = HashMap::new();
    for pair in query.split('&') {
        if pair.is_empty() {
            continue;
        }
        let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
        params.insert(
            decode_percent(key).to_ascii_lowercase(),
            decode_percent(value),
        );
    }
    params
}

fn decode_percent(value: &str) -> String {
    percent_encoding::percent_decode_str(value)
        .decode_utf8_lossy()
        .into_owned()
}

fn decode_base64_any(text: &str) -> Option<Vec<u8>> {
    let cleaned: String = text.chars().filter(|character| !character.is_whitespace()).collect();
    if cleaned.is_empty() {
        return None;
    }
    [
        base64::engine::general_purpose::STANDARD,
        base64::engine::general_purpose::STANDARD_NO_PAD,
        base64::engine::general_purpose::URL_SAFE,
        base64::engine::general_purpose::URL_SAFE_NO_PAD,
    ]
    .iter()
    .find_map(|engine| base64::Engine::decode(engine, cleaned.as_bytes()).ok())
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::Engine as _;

    const WG: &str = r#"[Interface]
PrivateKey = aGVsbG8=
Address = 10.0.0.2/32
DNS = 1.1.1.1

[Peer]
PublicKey = d29ybGQ=
AllowedIPs = 0.0.0.0/0, ::/0
Endpoint = engage.example.com:51820
"#;

    #[test]
    fn detects_wireguard() {
        let config = detect(WG).unwrap();
        assert_eq!(config.transport, Transport::WireGuard);
        assert_eq!(config.address, "engage.example.com");
        assert_eq!(config.port, 51820);
    }

    #[test]
    fn parses_awg_uri() {
        let uri = "awg://M3%2F9Ov6yLF9sDgz7abmxk7vZb7fLMpcfiUwcFECx74U%3D@91.107.162.214:51820?publickey=mKzk0ZMeXcmftXs9Qj7uZSozKskqB4U7BOarYM1VUW8%3D&address=10.66.0.3%2F32&mtu=1280&keepalive=25&jc=4&jmin=40&jmax=70&s1=50&s2=100&h1=1949153070&h2=535425083&h3=1299879869&h4=1179591913#lab-wg%20%C2%B7%20Germany%20%C2%B7%20Frankfurt";
        let profile = from_uri(None, uri).unwrap();
        assert_eq!(profile.transport, Transport::AmneziaWg);
        assert_eq!(profile.address, "91.107.162.214");
        assert_eq!(profile.port, 51820);
        assert_eq!(profile.name, "lab-wg · Germany · Frankfurt");
        let config = profile.raw_config.unwrap();
        assert!(config.contains("PrivateKey = M3/9Ov6yLF9sDgz7abmxk7vZb7fLMpcfiUwcFECx74U="));
        assert!(config.contains("PublicKey = mKzk0ZMeXcmftXs9Qj7uZSozKskqB4U7BOarYM1VUW8="));
        assert!(config.contains("Address = 10.66.0.3/32"));
        assert!(config.contains("MTU = 1280"));
        assert!(config.contains("Endpoint = 91.107.162.214:51820"));
        assert!(config.contains("Jc = 4"));
        assert!(config.contains("H4 = 1179591913"));
        assert!(config.contains("PersistentKeepalive = 25"));
    }

    #[test]
    fn parses_openvpn_uri() {
        let body = "client\ndev tun\nproto tcp\nremote 198.51.100.9 443\n";
        let encoded = base64::engine::general_purpose::STANDARD.encode(body);
        let uri = format!("ovpn://{encoded}?user=u2&pass=p%40ss#Lab%20OVPN");
        let profile = from_uri(None, &uri).unwrap();
        assert_eq!(profile.transport, Transport::OpenVpn);
        assert_eq!(profile.address, "198.51.100.9");
        assert_eq!(profile.port, 443);
        assert_eq!(profile.name, "Lab OVPN");
        assert_eq!(profile.auth_user.as_deref(), Some("u2"));
        assert_eq!(profile.auth_pass.as_deref(), Some("p@ss"));
        assert!(profile.raw_config.unwrap().contains("remote 198.51.100.9 443"));
        assert_eq!(profile.source.as_deref(), Some(uri.as_str()));
    }

    #[test]
    fn rejects_other_uri_schemes() {
        assert!(from_uri(None, "vless://abc@example.com:443").is_none());
    }

    #[test]
    fn detects_amneziawg() {
        let text = WG.replace("Address = 10.0.0.2/32", "Address = 10.0.0.2/32\nJc = 3");
        let config = detect(&text).unwrap();
        assert_eq!(config.transport, Transport::AmneziaWg);
    }

    #[test]
    fn handles_bom_and_quick_style_options() {
        let text = format!(
            "\u{feff}{}",
            WG.replace(
                "DNS = 1.1.1.1",
                "MTU = 1300\nDNS = 208.67.222.222,208.67.220.220"
            )
        );
        let config = detect(&text).unwrap();
        assert_eq!(config.transport, Transport::WireGuard);
        assert_eq!(config.port, 51820);
    }

    #[test]
    fn detects_openvpn() {
        let text = r#"client
dev tun
proto udp
remote vpn.example.com 1194
<ca>
-----BEGIN CERTIFICATE-----
...
-----END CERTIFICATE-----
</ca>
"#;
        let config = detect(text).unwrap();
        assert_eq!(config.transport, Transport::OpenVpn);
        assert_eq!(config.address, "vpn.example.com");
        assert_eq!(config.port, 1194);
    }

    #[test]
    fn rejects_proxy_json() {
        assert!(detect("{\"outbounds\": []}").is_none());
    }

    #[test]
    fn builds_native_profile() {
        let profile = profile_from_config(Some("Test WG"), WG).unwrap();
        assert_eq!(profile.name, "Test WG");
        assert_eq!(profile.transport, Transport::WireGuard);
        assert_eq!(profile.raw_config.as_deref(), Some(WG));
        assert!(profile.is_proxy() == false);
    }
}
