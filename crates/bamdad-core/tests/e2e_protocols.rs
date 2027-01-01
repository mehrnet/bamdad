//! End-to-end protocol/core matrix.
//!
//! Requires the local servers from `scripts/e2e-proxy-servers.sh` and the
//! Xray/sing-box binaries. Set `BAMDAD_E2E_SERVERS=1` plus
//! `BAMDAD_XRAY_BIN`/`BAMDAD_SINGBOX_BIN` to run it. Without the opt-in it is
//! skipped, so the normal `cargo test` does not need network servers.

use std::path::PathBuf;
use std::time::Duration;

use base64::Engine as _;
use bamdad_core::{config, httpprobe, link, CoreKind};

const UUID: &str = "11111111-2222-3333-4444-555555555555";
const PASSWORD: &str = "bamdad-e2e-pass";

fn vless(port: u16) -> String {
    format!("vless://{UUID}@127.0.0.1:{port}?security=none&type=tcp#e2e-vless")
}

fn trojan(port: u16) -> String {
    format!("trojan://{PASSWORD}@127.0.0.1:{port}?security=none#e2e-trojan")
}

fn trojan_ws(port: u16) -> String {
    format!(
        "trojan://{PASSWORD}@127.0.0.1:{port}?security=none&type=ws&host=example.com&path=%2Ftrojan-ws%3Fed%3D2048#e2e-trojan-ws"
    )
}

fn shadowsocks(port: u16) -> String {
    let userinfo = base64::engine::general_purpose::STANDARD
        .encode(format!("aes-256-gcm:{PASSWORD}"));
    format!("ss://{userinfo}@127.0.0.1:{port}#e2e-ss")
}

fn vmess(port: u16) -> String {
    let body = serde_json::json!({
        "v": "2",
        "ps": "e2e-vmess",
        "add": "127.0.0.1",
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
    let encoded = base64::engine::general_purpose::STANDARD
        .encode(serde_json::to_string(&body).unwrap());
    format!("vmess://{encoded}")
}

fn e2e_dir() -> PathBuf {
    std::env::var_os("BAMDAD_E2E_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/tmp/bamdad-e2e"))
}

fn trojan_wss(port: u16) -> Option<String> {
    let fingerprint =
        std::fs::read_to_string(e2e_dir().join("trojan-wss.sha256")).ok()?;
    let fingerprint = fingerprint.trim();
    if fingerprint.is_empty() {
        return None;
    }
    Some(format!(
        "trojan://{PASSWORD}@127.0.0.1:{port}?security=tls&type=ws&host=example.com&sni=example.com&path=%2Ftrojan-wss%3Fed%3D2048&pcs={fingerprint}#e2e-trojan-wss"
    ))
}

fn run_case(core: CoreKind, protocol: &str, url: &str) {
    let spec = link::parse(Some("e2e"), url)
        .unwrap_or_else(|error| panic!("{core:?} {protocol}: parse: {error}"));
    let config = config::config_from_spec(core, &spec);
    let outbound = config["outbounds"]
        .as_array()
        .and_then(|outbounds| outbounds.first())
        .unwrap_or_else(|| panic!("{core:?} {protocol}: no outbound"));
    let protocol_name = if protocol.starts_with("trojan") {
        "trojan"
    } else {
        protocol
    };
    match core {
        CoreKind::Xray => {
            assert_eq!(
                outbound["protocol"].as_str(),
                Some(protocol_name),
                "{core:?} {protocol}: wrong Xray protocol"
            );
        }
        CoreKind::SingBox => {
            assert_eq!(
                outbound["type"].as_str(),
                Some(protocol_name),
                "{core:?} {protocol}: wrong sing-box type"
            );
        }
    }
    let latency = httpprobe::measure_profile(core, &config, Duration::from_secs(20))
        .unwrap_or_else(|error| panic!("{core:?} {protocol}: data failed: {error}"));
    println!("{core:?} {protocol}: {latency} ms");
}

fn matrix(core: CoreKind, base_port: u16) {
    let cases = [
        ("vless", vless(base_port)),
        ("vmess", vmess(base_port + 1000)),
        ("trojan", trojan(base_port + 2000)),
        ("shadowsocks", shadowsocks(base_port + 3000)),
        ("trojan-ws", trojan_ws(base_port + 8000)),
    ];
    for (protocol, url) in cases {
        run_case(core, protocol, &url);
    }
    if core == CoreKind::Xray {
        if let Some(url) = trojan_wss(base_port + 10000) {
            run_case(core, "trojan-wss", &url);
        }
    }
}

#[test]
fn desktop_proxy_protocol_matrix() {
    if std::env::var("BAMDAD_E2E_SERVERS").as_deref() != Ok("1") {
        eprintln!("BAMDAD_E2E_SERVERS is not set; skipping the proxy matrix");
        return;
    }
    matrix(CoreKind::Xray, 11443);
    matrix(CoreKind::SingBox, 15443);
}
