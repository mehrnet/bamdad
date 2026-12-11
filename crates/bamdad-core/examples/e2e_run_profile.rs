//! Run a stored profile through the same prepared config the app uses, then
//! measure HTTP through its SOCKS listener. This is the bisect harness for
//! app-only failures (for example macOS Xray VMess).
//!
//!   cargo run -p bamdad-core --example e2e_run_profile -- profiles.json xray-vmess
//!
//! Optional environment switches for bisecting:
//!   BAMDAD_E2E_NO_HTTP=1   remove the HTTP/mixed inbound
//!   BAMDAD_E2E_NO_DNS=1    remove the DNS object, dns-out, and DNS rules
//!   BAMDAD_E2E_NO_API=1    remove api/stats/policy or clash_api
//!   BAMDAD_E2E_NO_SNIFF=1  remove inbound sniffing

use std::net::TcpStream;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use bamdad_core::{binary, config, httpprobe, AppSettings, Store};

fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

fn strip_string_array(value: &mut serde_json::Value, keys: &[&str]) {
    if let Some(object) = value.as_object_mut() {
        for key in keys {
            object.remove(*key);
        }
    }
}

fn main() {
    let store_path: PathBuf = std::env::args()
        .nth(1)
        .expect("usage: e2e_run_profile <profiles.json> <id>")
        .into();
    let id = std::env::args().nth(2).expect("profile id");
    let store: Store = serde_json::from_str(&std::fs::read_to_string(&store_path).unwrap()).unwrap();
    let mut store = store;
    // Mirror the app's load path: link-based profiles are re-rendered from
    // their source, so this is the config the real UI would pass.
    store.ensure_defaults();
    let profile = store
        .profiles
        .iter()
        .find(|profile| profile.id == id)
        .expect("profile id not found");

    let socks_port = free_port();
    let http_port = free_port();
    let api_port = free_port();
    let mut settings = AppSettings::default();
    settings.socks_port = socks_port;
    settings.http_port = http_port;
    let mut prepared = config::prepare_config(profile.core, &profile.config, &settings, api_port)
        .expect("prepare config");

    if std::env::var("BAMDAD_E2E_NO_HTTP").is_ok() {
        if let Some(inbounds) = prepared.get_mut("inbounds").and_then(|v| v.as_array_mut()) {
            inbounds.retain(|inbound| {
                let kind = inbound
                    .get("protocol")
                    .or_else(|| inbound.get("type"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                kind != "http" && kind != "mixed"
            });
        }
    }
    if std::env::var("BAMDAD_E2E_NO_DNS").is_ok() {
        if let Some(object) = prepared.as_object_mut() {
            object.remove("dns");
            if let Some(outbounds) = object.get_mut("outbounds").and_then(|v| v.as_array_mut()) {
                outbounds.retain(|outbound| {
                    let kind = outbound
                        .get("protocol")
                        .or_else(|| outbound.get("type"))
                        .and_then(|v| v.as_str())
                        .unwrap_or("");
                    kind != "dns"
                });
            }
            if let Some(rules) = object
                .get_mut("routing")
                .and_then(|v| v.get_mut("rules"))
                .and_then(|v| v.as_array_mut())
            {
                rules.retain(|rule| rule.get("outboundTag").and_then(|v| v.as_str()) != Some("dns-out"));
            }
        }
    }
    if std::env::var("BAMDAD_E2E_NO_API").is_ok() {
        if let Some(object) = prepared.as_object_mut() {
            object.remove("api");
            object.remove("stats");
            object.remove("policy");
            if let Some(experimental) = object.get_mut("experimental").and_then(|v| v.as_object_mut()) {
                experimental.remove("clash_api");
            }
        }
    }
    if std::env::var("BAMDAD_E2E_NO_SNIFF").is_ok() {
        if let Some(inbounds) = prepared.get_mut("inbounds").and_then(|v| v.as_array_mut()) {
            for inbound in inbounds {
                strip_string_array(inbound, &["sniffing"]);
            }
        }
    }

    let core = profile.core;
    let binary_path = binary::resolve_kind(core).expect("core binary");
    let path = std::env::temp_dir().join(format!("bamdad-e2e-{}.json", std::process::id()));
    let config_text = serde_json::to_string_pretty(&prepared).unwrap();
    if let Ok(dir) = std::env::var("BAMDAD_E2E_DUMP_CONFIG") {
        let _ = std::fs::create_dir_all(&dir);
        let _ = std::fs::write(
            std::path::Path::new(&dir).join(format!("bisect-{id}.json")),
            &config_text,
        );
        eprintln!("{id} config:\n{config_text}");
    }
    let use_stdin = std::env::var("BAMDAD_E2E_STDIN").is_ok();
    let mut command = Command::new(binary_path);
    command
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    if let Ok(assets) = std::env::var("BAMDAD_E2E_ASSET_DIR") {
        command.env("XRAY_LOCATION_ASSET", assets);
    }
    if let Ok(home) = std::env::var("BAMDAD_E2E_CHILD_HOME") {
        command.env("HOME", home);
    }
    if let Ok(dir) = std::env::var("BAMDAD_E2E_CWD") {
        command.current_dir(dir);
    }
    if use_stdin {
        command.stdin(Stdio::piped());
    } else {
        std::fs::write(&path, &config_text).unwrap();
        command.arg("run").arg("-c").arg(&path).stdin(Stdio::null());
    }
    let mut child = command.spawn().expect("spawn core");
    if use_stdin {
        use std::io::Write as _;
        if let Some(mut stdin) = child.stdin.take() {
            let _ = stdin.write_all(config_text.as_bytes());
            let _ = stdin.flush();
        }
    }

    let deadline = Instant::now() + Duration::from_secs(10);
    let mut ready = false;
    while Instant::now() < deadline {
        if TcpStream::connect(("127.0.0.1", socks_port)).is_ok() {
            ready = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    let result = if ready {
        httpprobe::measure(httpprobe::Route::Socks(socks_port), Duration::from_secs(20))
    } else {
        Err(bamdad_core::CoreError::Spawn("core did not start".into()))
    };
    let _ = child.kill();
    let _ = child.wait();
    let _ = std::fs::remove_file(path);
    match result {
        Ok(ms) => println!("{id}: {ms} ms"),
        Err(error) => {
            eprintln!("{id}: {error}");
            std::process::exit(1);
        }
    }
}
