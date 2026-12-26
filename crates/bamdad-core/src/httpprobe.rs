//! HTTP latency probing through a tunnel.
//!
//! One prober is used everywhere a tunnel exists: the active proxy (its SOCKS
//! listener), the active native tunnel (this process, straight through the
//! VPN), and every stored proxy config (a temporary or pooled core). Each
//! measurement warms the path with one request, takes three timed requests on
//! the warm connection, and reports the lowest TTFB.
//!
//! Batch probes (the ping button on a group or "ping all") merge many profiles
//! into one core instance with one SOCKS inbound/outbound pair per profile,
//! like v2rayNG and radar-node's pooled xray jobs, so hundreds of configs can
//! be measured without paying one process start each.
//!
//! Core startup is excluded from each measurement.

use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream, ToSocketAddrs};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use rustls::pki_types::ServerName;
use rustls::{ClientConfig, ClientConnection, RootCertStore, StreamOwned};
use serde_json::{json, Value};

use crate::config::{self, AppSettings};
use crate::error::{CoreError, Result};
use crate::{binary, paths, CoreKind};

/// A domain-based target, deliberately not an IP.
///
/// Probing an IP only proves that the proxy can carry a TCP stream. A profile
/// whose DNS is broken still showed a green ping this way; using a hostname
/// makes the latency column reflect whether ordinary domain traffic works.
/// This is the same endpoint v2rayNG's real-ping uses, so HTTP numbers are
/// comparable.
pub const TARGET: &str = "https://www.gstatic.com/generate_204";

/// Profiles merged into a single core instance per batch.
const CHUNK: usize = 128;
/// How many extra core starts a batch may spend isolating rejected configs
/// before giving up on the rest (a pathologically broken subscription).
const MAX_SPLITS: usize = 64;
/// Concurrent HTTP requests within a batch.
const REQUESTS: usize = 64;
/// Timed samples taken after the warm-up request.
const SAMPLES: usize = 3;
/// Never let a single sample eat the whole budget.
const SAMPLE_CAP: Duration = Duration::from_millis(1_500);

pub struct BatchJob {
    pub id: String,
    pub core: CoreKind,
    pub config: Value,
}

pub struct BatchResult {
    pub id: String,
    pub latency_ms: Option<u64>,
}

/// Probe a whole batch. Jobs are grouped by core and chunked so one merged
/// instance never grows unbounded.
pub fn measure_batch(jobs: Vec<BatchJob>, timeout: Duration) -> Vec<BatchResult> {
    measure_batch_with_settings(jobs, timeout, &AppSettings::default())
}

/// Batch probe using the user's current Custom DNS / network settings.
pub fn measure_batch_with_settings(
    jobs: Vec<BatchJob>,
    timeout: Duration,
    settings: &AppSettings,
) -> Vec<BatchResult> {
    let order: HashMap<String, usize> = jobs
        .iter()
        .enumerate()
        .map(|(index, job)| (job.id.clone(), index))
        .collect();
    let collected = Mutex::new(Vec::with_capacity(jobs.len()));
    measure_batch_stream_with_settings(jobs, timeout, settings, |result| {
        if let Ok(mut results) = collected.lock() {
            results.push(result);
        }
    });
    let mut results = collected.into_inner().unwrap_or_default();
    results.sort_by_key(|result| order.get(&result.id).copied().unwrap_or(usize::MAX));
    results
}

/// Like [measure_batch], but reports each result as soon as its request
/// finishes. The UI paints rows progressively instead of waiting for the
/// slowest config in the group.
pub fn measure_batch_stream<F>(jobs: Vec<BatchJob>, timeout: Duration, on_result: F)
where
    F: Fn(BatchResult) + Send,
{
    measure_batch_stream_with_settings(jobs, timeout, &AppSettings::default(), on_result);
}

pub fn measure_batch_stream_with_settings<F>(
    jobs: Vec<BatchJob>,
    timeout: Duration,
    settings: &AppSettings,
    on_result: F,
) where
    F: Fn(BatchResult) + Send,
{
    let sink = Mutex::new(on_result);
    for core in [CoreKind::Xray, CoreKind::SingBox] {
        let group: Vec<BatchJob> = jobs
            .iter()
            .filter(|job| job.core == core)
            .map(|job| BatchJob {
                id: job.id.clone(),
                core: job.core,
                config: job.config.clone(),
            })
            .collect();
        for chunk in group.chunks(CHUNK) {
            let chunk: Vec<BatchJob> = chunk
                .iter()
                .map(|job| BatchJob {
                    id: job.id.clone(),
                    core: job.core,
                    config: job.config.clone(),
                })
                .collect();
            let mut splits = 0;
            measure_chunk(core, chunk, timeout, settings, &mut splits, &sink);
        }
    }
}

fn measure_chunk<F>(
    core: CoreKind,
    jobs: Vec<BatchJob>,
    timeout: Duration,
    settings: &AppSettings,
    splits: &mut usize,
    sink: &Mutex<F>,
) where
    F: Fn(BatchResult) + Send,
{
    // A merged core is all-or-nothing: one config Xray rejects (a placeholder
    // node, an unsupported combination) makes the whole process exit and
    // every job in the chunk look dead. Isolate the bad config by retrying
    // smaller groups instead of reporting the whole subscription as failed.
    if run_chunk(core, &jobs, timeout, settings, sink) {
        return;
    }
    if jobs.len() > 1 && *splits < MAX_SPLITS {
        *splits += 1;
        let mut jobs = jobs;
        let right = jobs.split_off(jobs.len() / 2);
        measure_chunk(core, jobs, timeout, settings, splits, sink);
        measure_chunk(core, right, timeout, settings, splits, sink);
        return;
    }
    for job in jobs {
        emit(
            sink,
            BatchResult {
                id: job.id,
                latency_ms: None,
            },
        );
    }
}

/// Runs one merged core. `true` means it started and streamed its results;
/// `false` means it could not start (config rejected, port conflict, binary
/// missing), so the caller should split the group and retry.
fn run_chunk<F>(
    core: CoreKind,
    jobs: &[BatchJob],
    timeout: Duration,
    settings: &AppSettings,
    sink: &Mutex<F>,
) -> bool
where
    F: Fn(BatchResult) + Send,
{
    let Some(binary_path) = binary::resolve_kind(core) else {
        return false;
    };
    let Ok(ports) = reserve_ports(jobs.len()) else {
        return false;
    };
    let Ok(config) = merged_config(core, jobs, &ports, settings) else {
        return false;
    };

    let work = paths::run_dir().join(format!("probe-{}", config::new_id()));
    if std::fs::create_dir_all(&work).is_err() {
        return false;
    }
    let child = match spawn_raw(core, &binary_path, &config, &work) {
        Ok(child) => child,
        Err(_) => {
            let _ = std::fs::remove_dir_all(&work);
            return false;
        }
    };
    let mut guard = KillOnDrop(child);

    let ready = wait_for_ports_or_exit(&mut guard.0, &ports, timeout.min(Duration::from_secs(8)));
    if ready {
        request_all(&ports, jobs, timeout, sink);
    }

    let _ = std::fs::remove_dir_all(&work);
    ready
}

fn request_all<F>(ports: &[u16], jobs: &[BatchJob], timeout: Duration, sink: &Mutex<F>)
where
    F: Fn(BatchResult) + Send,
{
    let next = AtomicUsize::new(0);
    let workers = ports.len().min(REQUESTS);

    std::thread::scope(|scope| {
        for _ in 0..workers {
            scope.spawn(|| loop {
                let index = next.fetch_add(1, Ordering::Relaxed);
                if index >= ports.len() {
                    break;
                }
                let latency = request(ports[index], timeout).ok();
                emit(
                    sink,
                    BatchResult {
                        id: jobs[index].id.clone(),
                        latency_ms: latency,
                    },
                );
            });
        }
    });
}

fn emit<F>(sink: &Mutex<F>, result: BatchResult)
where
    F: Fn(BatchResult) + Send,
{
    if let Ok(call) = sink.lock() {
        call(result);
    }
}

fn reserve_ports(count: usize) -> Result<Vec<u16>> {
    let mut listeners = Vec::with_capacity(count);
    for _ in 0..count {
        listeners.push(TcpListener::bind("127.0.0.1:0").map_err(CoreError::Io)?);
    }
    let ports = listeners
        .iter()
        .map(|listener| {
            listener
                .local_addr()
                .map(|addr| addr.port())
                .map_err(CoreError::Io)
        })
        .collect::<Result<Vec<u16>>>()?;
    drop(listeners);
    Ok(ports)
}

/// Probe one profile by running its real config, not a synthesized one.
///
/// The batched prober above keeps one shared core for speed, but it drops the
/// profile's own DNS, routing and mux settings. Shadowsocks-2022 and custom
/// Xray configs need those settings (DoH, routing rules, disabled mux), so a
/// timeout there did not mean the profile was dead. This path starts the
/// profile's config with a single temporary SOCKS inbound and probes through
/// it. Used for single-profile pings and for SS/custom profiles in a batch.
pub fn measure_profile(core: CoreKind, config: &Value, timeout: Duration) -> Result<u64> {
    measure_profile_with_settings(core, config, &AppSettings::default(), timeout)
}

/// Probe one profile using a copy of the user's current settings (Custom DNS
/// and network options) while keeping probe ports and system proxy isolated.
pub fn measure_profile_with_settings(
    core: CoreKind,
    config: &Value,
    settings: &AppSettings,
    timeout: Duration,
) -> Result<u64> {
    let Some(binary_path) = binary::resolve_kind(core) else {
        return Err(CoreError::Spawn("core binary is not available".to_string()));
    };
    let socks_port = config::free_port()?;
    let http_port = config::free_port()?;
    let api_port = config::free_port()?;
    let mut settings = settings.clone();
    settings.socks_port = socks_port;
    settings.http_port = http_port;
    settings.system_proxy = false;
    // An isolated probe core does not own the desktop tunnel helper or its
    // loopback DNS relay, so it must keep its real DNS upstreams.
    settings.tunnel_mode = false;

    // prepare_config injects the same DNS/geodata/API handling the real
    // engine uses. Replace the inbounds afterwards so a custom config's fixed
    // ports cannot collide with the running session.
    let mut prepared = config::prepare_config(core, config, &settings, api_port)?;
    let proxy_tag = primary_outbound_tag(core, &mut prepared)?;
    install_probe_inbound(core, &mut prepared, socks_port)?;
    install_probe_route(core, &mut prepared, &proxy_tag)?;
    let work = paths::run_dir().join(format!("probe-{}", config::new_id()));
    std::fs::create_dir_all(&work).map_err(CoreError::Io)?;
    let child = match spawn_raw(core, &binary_path, &prepared, &work) {
        Ok(child) => child,
        Err(error) => {
            let _ = std::fs::remove_dir_all(&work);
            return Err(error);
        }
    };
    let mut guard = KillOnDrop(child);
    let startup = timeout
        .saturating_add(Duration::from_secs(2))
        .min(Duration::from_secs(8));
    let ready = wait_for_ports_or_exit(&mut guard.0, &[socks_port], startup);
    let result = if ready {
        request(socks_port, timeout)
    } else {
        Err(CoreError::Spawn("probe core did not start".to_string()))
    };
    let _ = std::fs::remove_dir_all(&work);
    result
}

fn is_bypass_outbound(outbound: &Value) -> bool {
    let tag = outbound
        .get("tag")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_ascii_lowercase();
    let protocol = outbound
        .get("protocol")
        .or_else(|| outbound.get("type"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_ascii_lowercase();
    matches!(
        protocol.as_str(),
        "freedom" | "blackhole" | "dns" | "direct" | "block"
    ) || matches!(tag.as_str(), "direct" | "block" | "dns")
}

fn primary_outbound_tag(core: CoreKind, config: &mut Value) -> Result<String> {
    let _ = core;
    let outbounds = config
        .get_mut("outbounds")
        .and_then(Value::as_array_mut)
        .ok_or_else(|| CoreError::Spawn("probe config has no outbounds".to_string()))?;
    let position = outbounds
        .iter()
        .position(|outbound| !is_bypass_outbound(outbound))
        .or_else(|| (!outbounds.is_empty()).then_some(0))
        .ok_or_else(|| CoreError::Spawn("probe config has no outbound".to_string()))?;
    let tag = outbounds[position]
        .get("tag")
        .and_then(Value::as_str)
        .map(str::to_string)
        .filter(|tag| !tag.is_empty());
    match tag {
        Some(tag) => Ok(tag),
        None => {
            outbounds[position]["tag"] = json!("probe-proxy");
            Ok("probe-proxy".to_string())
        }
    }
}

fn install_probe_inbound(core: CoreKind, config: &mut Value, port: u16) -> Result<()> {
    let object = config
        .as_object_mut()
        .ok_or_else(|| CoreError::Spawn("probe config is not an object".to_string()))?;
    object.insert(
        "inbounds".into(),
        match core {
            CoreKind::Xray => json!([{
                "tag": "probe-in",
                "listen": "127.0.0.1",
                "port": port,
                "protocol": "socks",
                "settings": { "auth": "noauth", "udp": false }
            }]),
            CoreKind::SingBox => json!([{
                "type": "socks",
                "tag": "probe-in",
                "listen": "127.0.0.1",
                "listen_port": port
            }]),
        },
    );
    Ok(())
}

fn install_probe_route(core: CoreKind, config: &mut Value, proxy_tag: &str) -> Result<()> {
    let object = config
        .as_object_mut()
        .ok_or_else(|| CoreError::Spawn("probe config is not an object".to_string()))?;
    match core {
        CoreKind::Xray => {
            let routing = object
                .entry("routing")
                .or_insert_with(|| json!({ "rules": [] }));
            let routing = routing
                .as_object_mut()
                .ok_or_else(|| CoreError::Spawn("probe routing is not an object".to_string()))?;
            let rules = routing
                .entry("rules")
                .or_insert_with(|| json!([]))
                .as_array_mut()
                .ok_or_else(|| {
                    CoreError::Spawn("probe routing rules are not an array".to_string())
                })?;
            rules.insert(
                0,
                json!({
                    "type": "field",
                    "inboundTag": ["probe-in"],
                    "outboundTag": proxy_tag
                }),
            );
        }
        CoreKind::SingBox => {
            let route = object
                .entry("route")
                .or_insert_with(|| json!({ "rules": [] }));
            let route = route
                .as_object_mut()
                .ok_or_else(|| CoreError::Spawn("probe route is not an object".to_string()))?;
            let rules = route
                .entry("rules")
                .or_insert_with(|| json!([]))
                .as_array_mut()
                .ok_or_else(|| {
                    CoreError::Spawn("probe route rules are not an array".to_string())
                })?;
            rules.insert(0, json!({ "inbound": ["probe-in"], "outbound": proxy_tag }));
            route.insert("final".into(), json!(proxy_tag));
        }
    }
    Ok(())
}

fn primary_outbound(core: CoreKind, config: &Value) -> Option<Value> {
    let outbounds = config.get("outbounds")?.as_array()?;
    let bypass = |outbound: &&Value| {
        let tag = outbound
            .get("tag")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_ascii_lowercase();
        let protocol = outbound
            .get("protocol")
            .or_else(|| outbound.get("type"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_ascii_lowercase();
        matches!(
            protocol.as_str(),
            "freedom" | "blackhole" | "dns" | "direct" | "block"
        ) || matches!(tag.as_str(), "direct" | "block" | "dns")
    };
    let _ = core;
    outbounds
        .iter()
        .find(|outbound| !bypass(outbound))
        .or_else(|| outbounds.first())
        .cloned()
}

fn merged_config(
    core: CoreKind,
    jobs: &[BatchJob],
    ports: &[u16],
    settings: &AppSettings,
) -> Result<Value> {
    let mut inbounds = Vec::with_capacity(jobs.len());
    let mut outbounds = Vec::with_capacity(jobs.len());
    let mut rules = Vec::with_capacity(jobs.len());

    for (index, job) in jobs.iter().enumerate() {
        let mut outbound = primary_outbound(core, &job.config)
            .ok_or_else(|| CoreError::Spawn(format!("probe {} has no outbound", job.id)))?;
        let out_tag = format!("probe-out-{index}");
        outbound["tag"] = json!(out_tag);
        // Keep the outbound exactly as the profile configured it. The HTTP
        // probe now reuses one SOCKS/TLS connection, so injecting mux would
        // only add a multiplexing layer that the real connection does not use.
        outbounds.push(outbound);

        let in_tag = format!("probe-in-{index}");
        let port = ports[index];
        match core {
            CoreKind::Xray => {
                inbounds.push(json!({
                    "tag": in_tag,
                    "listen": "127.0.0.1",
                    "port": port,
                    "protocol": "socks",
                    "settings": { "auth": "noauth", "udp": false }
                }));
                rules.push(json!({
                    "type": "field",
                    "inboundTag": [in_tag],
                    "outboundTag": out_tag
                }));
            }
            CoreKind::SingBox => {
                inbounds.push(json!({
                    "type": "socks",
                    "tag": in_tag,
                    "listen": "127.0.0.1",
                    "listen_port": port
                }));
                rules.push(json!({
                    "inbound": [in_tag],
                    "outbound": out_tag
                }));
            }
        }
    }

    let mut config = match core {
        CoreKind::Xray => json!({
            "log": { "loglevel": "warning" },
            "inbounds": inbounds,
            "outbounds": outbounds,
            "routing": {
                "domainStrategy": "IPIfNonMatch",
                "rules": rules
            }
        }),
        CoreKind::SingBox => json!({
            "log": { "level": "warn", "timestamp": false },
            "inbounds": inbounds,
            "outbounds": outbounds,
            "route": {
                "rules": rules,
                "final": "probe-out-0"
            }
        }),
    };
    // Apply the same managed DNS settings the live session uses. Merged
    // batches otherwise ignored Custom DNS and could report a latency that
    // the real connection would never achieve (or fail to resolve at all).
    if let Some(object) = config.as_object_mut() {
        config::ensure_dns_route(core, object, settings);
    }
    Ok(config)
}

struct KillOnDrop(Child);

impl Drop for KillOnDrop {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn spawn_raw(core: CoreKind, binary_path: &Path, config: &Value, work: &Path) -> Result<Child> {
    let mut command = Command::new(binary_path);
    crate::process::hide_console(&mut command);
    command
        .env("XRAY_LOCATION_ASSET", binary::asset_dir())
        .current_dir(work)
        .stdout(Stdio::null())
        .stderr(if std::env::var("BAMBAD_PROBE_STDERR").is_ok() {
            Stdio::inherit()
        } else {
            Stdio::null()
        });

    match core {
        CoreKind::Xray => {
            command.stdin(Stdio::piped());
        }
        CoreKind::SingBox => {
            let path = work.join("config.json");
            std::fs::write(&path, config.to_string()).map_err(CoreError::Io)?;
            command.arg("run").arg("-c").arg(&path).stdin(Stdio::null());
        }
    }

    let mut child = command.spawn().map_err(CoreError::Io)?;
    if core == CoreKind::Xray {
        if let Some(mut stdin) = child.stdin.take() {
            stdin
                .write_all(config.to_string().as_bytes())
                .map_err(CoreError::Io)?;
        }
    }
    Ok(child)
}

fn wait_for_ports_or_exit(child: &mut Child, ports: &[u16], timeout: Duration) -> bool {
    let start = Instant::now();
    let mut pending: Vec<u16> = ports.to_vec();
    loop {
        pending.retain(|port| {
            TcpStream::connect_timeout(
                &SocketAddr::from(([127, 0, 0, 1], *port)),
                Duration::from_millis(80),
            )
            .is_err()
        });
        if pending.is_empty() {
            return true;
        }
        // A rejected config exits in well under a second; do not wait the
        // whole timeout before splitting the group.
        match child.try_wait() {
            Ok(Some(_)) | Err(_) => return false,
            Ok(None) => {}
        }
        if start.elapsed() > timeout {
            return false;
        }
        std::thread::sleep(Duration::from_millis(40));
    }
}

/// Where a probe has to travel to reach the target.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Route {
    /// Through a local SOCKS listener: a temporary core or the active proxy.
    Socks(u16),
    /// Straight from this process: the active native tunnel.
    Direct,
}

const TARGET_HOST: &str = "www.gstatic.com";
const TARGET_PORT: u16 = 443;
const TARGET_PATH: &str = "/generate_204";
const MAX_HEADER_BYTES: usize = 32 * 1024;

/// A warm HTTP/1.1 connection to the probe target.
///
/// ureq 2.x did not return proxied connections to its pool: the return key
/// omitted the proxy while the lookup key included it. That made every sample
/// pay a fresh SOCKS + TLS handshake and inflated the displayed latency. This
/// type owns the SOCKS/TLS connection and reuses it for the warm-up and all
/// samples.
struct ProbeConnection {
    stream: StreamOwned<ClientConnection, TcpStream>,
}

impl ProbeConnection {
    fn connect(route: Route, timeout: Duration) -> Result<Self> {
        let tcp = match route {
            Route::Socks(port) => socks_connect(port, timeout)?,
            Route::Direct => direct_connect(timeout)?,
        };
        let _ = tcp.set_nodelay(true);
        let _ = tcp.set_read_timeout(Some(timeout));
        let _ = tcp.set_write_timeout(Some(timeout));
        let server_name = ServerName::try_from(TARGET_HOST.to_string())
            .map_err(|error| CoreError::Spawn(format!("invalid probe target: {error}")))?;
        let connection = ClientConnection::new(tls_config(), server_name)
            .map_err(|error| CoreError::Spawn(format!("TLS setup failed: {error}")))?;
        Ok(Self {
            stream: StreamOwned::new(connection, tcp),
        })
    }

    /// Send one HEAD request and stop the clock at the response headers.
    fn request(&mut self, timeout: Duration) -> Result<u64> {
        let _ = self.stream.get_mut().set_read_timeout(Some(timeout));
        let _ = self.stream.get_mut().set_write_timeout(Some(timeout));
        let request = format!(
            "HEAD {TARGET_PATH} HTTP/1.1\r\nHost: {TARGET_HOST}\r\nUser-Agent: Bamdad\r\nAccept: */*\r\nConnection: keep-alive\r\n\r\n"
        );
        let started = Instant::now();
        self.stream
            .write_all(request.as_bytes())
            .map_err(CoreError::Io)?;
        self.stream.flush().map_err(CoreError::Io)?;
        let headers = read_headers(&mut self.stream)?;
        let elapsed = started.elapsed().as_millis() as u64;
        let status = parse_status(&headers)?;
        if !(200..400).contains(&status) {
            return Err(CoreError::Spawn(format!(
                "probe target returned HTTP {status}"
            )));
        }
        Ok(elapsed.max(1))
    }
}

/// The unified latency prober.
///
/// Opens one SOCKS/TLS connection, sends a warm-up request (excluded from the
/// result), then takes [SAMPLES] timed requests on that same connection and
/// returns the lowest TTFB. The whole call is bounded by `timeout`.
pub fn measure(route: Route, timeout: Duration) -> Result<u64> {
    let deadline = Instant::now() + timeout;
    let mut connection = ProbeConnection::connect(route, remaining(&deadline))?;
    // The first request pays the proxy's outbound setup and DNS. Exclude it.
    // One retry covers a transient failure; the budget still bounds the call.
    if connection.request(remaining(&deadline)).is_err() {
        connection = ProbeConnection::connect(route, remaining(&deadline))?;
        connection
            .request(remaining(&deadline))
            .map_err(|_| CoreError::Spawn("probe request failed".to_string()))?;
    }

    // All three timed samples must succeed. One failed sample is a timeout,
    // even if the other two returned a number; otherwise a flaky or partially
    // working config could still display a misleadingly low ping.
    let mut samples = [None; SAMPLES];
    for slot in &mut samples {
        let left = remaining(&deadline).min(SAMPLE_CAP);
        if left < Duration::from_millis(50) {
            break;
        }
        *slot = connection.request(left).ok();
    }
    let best = strict_best(&samples)
        .ok_or_else(|| CoreError::Spawn("one or more probe samples failed".to_string()))?;
    Ok(best.max(1))
}

fn request(socks_port: u16, timeout: Duration) -> Result<u64> {
    measure(Route::Socks(socks_port), timeout)
}

/// Best of exactly [SAMPLES] successful samples. Any missing/failed sample
/// makes the whole measurement a timeout.
fn strict_best(samples: &[Option<u64>]) -> Option<u64> {
    if samples.len() != SAMPLES || samples.iter().any(Option::is_none) {
        return None;
    }
    samples.iter().filter_map(|sample| *sample).min()
}

fn remaining(deadline: &Instant) -> Duration {
    deadline.saturating_duration_since(Instant::now())
}

fn tls_config() -> Arc<ClientConfig> {
    static CONFIG: OnceLock<Arc<ClientConfig>> = OnceLock::new();
    CONFIG
        .get_or_init(|| {
            let mut roots = RootCertStore::empty();
            roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
            Arc::new(
                ClientConfig::builder_with_provider(crate::http::crypto_provider())
                    .with_safe_default_protocol_versions()
                    .expect("ring provider supports the default TLS versions")
                    .with_root_certificates(roots)
                    .with_no_client_auth(),
            )
        })
        .clone()
}

fn socks_connect(port: u16, timeout: Duration) -> Result<TcpStream> {
    let address = SocketAddr::from(([127, 0, 0, 1], port));
    let mut stream = TcpStream::connect_timeout(&address, timeout).map_err(CoreError::Io)?;
    let _ = stream.set_read_timeout(Some(timeout));
    let _ = stream.set_write_timeout(Some(timeout));

    stream.write_all(&[5, 1, 0]).map_err(CoreError::Io)?;
    let mut greeting = [0u8; 2];
    stream.read_exact(&mut greeting).map_err(CoreError::Io)?;
    if greeting != [5, 0] {
        return Err(CoreError::Spawn(
            "SOCKS5 proxy rejected the probe".to_string(),
        ));
    }

    let mut request = Vec::with_capacity(7 + TARGET_HOST.len());
    request.extend_from_slice(&[5, 1, 0, 3]);
    request.push(TARGET_HOST.len() as u8);
    request.extend_from_slice(TARGET_HOST.as_bytes());
    request.extend_from_slice(&TARGET_PORT.to_be_bytes());
    stream.write_all(&request).map_err(CoreError::Io)?;

    let mut reply = [0u8; 4];
    stream.read_exact(&mut reply).map_err(CoreError::Io)?;
    if reply[0] != 5 || reply[1] != 0 {
        return Err(CoreError::Spawn(format!(
            "SOCKS5 proxy connect failed with status {}",
            reply[1]
        )));
    }
    match reply[3] {
        1 => {
            let mut skip = [0u8; 4];
            stream.read_exact(&mut skip).map_err(CoreError::Io)?;
        }
        3 => {
            let mut length = [0u8; 1];
            stream.read_exact(&mut length).map_err(CoreError::Io)?;
            let mut skip = vec![0u8; usize::from(length[0])];
            stream.read_exact(&mut skip).map_err(CoreError::Io)?;
        }
        4 => {
            let mut skip = [0u8; 16];
            stream.read_exact(&mut skip).map_err(CoreError::Io)?;
        }
        other => {
            return Err(CoreError::Spawn(format!(
                "SOCKS5 proxy returned address type {other}"
            )));
        }
    }
    let mut port_bytes = [0u8; 2];
    stream.read_exact(&mut port_bytes).map_err(CoreError::Io)?;
    Ok(stream)
}

fn direct_connect(timeout: Duration) -> Result<TcpStream> {
    let addresses: Vec<SocketAddr> = (TARGET_HOST, TARGET_PORT)
        .to_socket_addrs()
        .map_err(CoreError::Io)?
        .collect();
    if addresses.is_empty() {
        return Err(CoreError::Spawn("probe target did not resolve".to_string()));
    }
    let per_address = (timeout / addresses.len() as u32).max(Duration::from_millis(100));
    let mut last_error = None;
    for address in addresses {
        match TcpStream::connect_timeout(&address, per_address) {
            Ok(stream) => return Ok(stream),
            Err(error) => last_error = Some(error),
        }
    }
    Err(CoreError::Io(last_error.unwrap_or_else(|| {
        std::io::Error::new(std::io::ErrorKind::NotFound, "no probe address")
    })))
}

fn read_headers(stream: &mut impl Read) -> Result<Vec<u8>> {
    let mut buffer = Vec::with_capacity(2048);
    let mut chunk = [0u8; 1024];
    loop {
        let read = stream.read(&mut chunk).map_err(CoreError::Io)?;
        if read == 0 {
            return Err(CoreError::Spawn(
                "probe connection closed before headers".to_string(),
            ));
        }
        buffer.extend_from_slice(&chunk[..read]);
        if let Some(end) = headers_end(&buffer) {
            return Ok(buffer[..end].to_vec());
        }
        if buffer.len() > MAX_HEADER_BYTES {
            return Err(CoreError::Spawn(
                "probe response headers are too large".to_string(),
            ));
        }
    }
}

fn headers_end(buffer: &[u8]) -> Option<usize> {
    buffer
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .map(|index| index + 4)
}

fn parse_status(headers: &[u8]) -> Result<u16> {
    let text = String::from_utf8_lossy(headers);
    let line = text
        .lines()
        .next()
        .ok_or_else(|| CoreError::Spawn("empty probe response".to_string()))?;
    let mut parts = line.split_whitespace();
    let version = parts.next().unwrap_or("");
    if !version.starts_with("HTTP/") {
        return Err(CoreError::Spawn(
            "probe target did not return HTTP".to_string(),
        ));
    }
    parts
        .next()
        .and_then(|code| code.parse::<u16>().ok())
        .ok_or_else(|| CoreError::Spawn("probe response has no status".to_string()))
}

#[cfg(test)]
mod probe_tests {
    use super::*;

    #[test]
    fn strict_probe_needs_all_three_samples() {
        assert_eq!(strict_best(&[Some(100), Some(110), Some(220)]), Some(100));
        assert_eq!(strict_best(&[Some(100), None, Some(220)]), None);
        assert_eq!(strict_best(&[Some(100), Some(110)]), None);
    }

    #[test]
    fn merged_config_applies_custom_dns() {
        let mut settings = AppSettings::default();
        settings.custom_dns = "9.9.9.9, 149.112.112.112".to_string();
        let xray_jobs = vec![BatchJob {
            id: "x".to_string(),
            core: CoreKind::Xray,
            config: json!({
                "outbounds": [{ "tag": "proxy", "protocol": "vless" }]
            }),
        }];
        let config = merged_config(CoreKind::Xray, &xray_jobs, &[41000], &settings).unwrap();
        assert_eq!(
            config["dns"]["servers"],
            json!(["tcp://9.9.9.9", "tcp://149.112.112.112"])
        );
        assert!(config["outbounds"]
            .as_array()
            .unwrap()
            .iter()
            .any(|outbound| outbound["protocol"] == "dns"));

        let singbox_jobs = vec![BatchJob {
            id: "s".to_string(),
            core: CoreKind::SingBox,
            config: json!({
                "outbounds": [{ "tag": "proxy", "type": "vless" }]
            }),
        }];
        let config = merged_config(CoreKind::SingBox, &singbox_jobs, &[41001], &settings).unwrap();
        assert_eq!(config["dns"]["servers"][0]["tag"], "dns-1");
        assert_eq!(config["dns"]["servers"][0]["server"], "9.9.9.9");
        assert_eq!(config["route"]["default_domain_resolver"], "dns-1");
    }

    #[test]
    fn parses_probe_response_headers() {
        let headers = b"HTTP/1.1 204 No Content\r\nContent-Length: 0\r\n\r\n";
        assert_eq!(headers_end(headers), Some(headers.len()));
        assert_eq!(parse_status(headers).unwrap(), 204);
        assert!(headers_end(b"HTTP/1.1 200 OK\r\n").is_none());
    }

    /// Live check that the warm-up and all timed samples share one SOCKS
    /// connection. Without reuse every sample pays a fresh proxy/TLS
    /// handshake, which is exactly the high-latency regression this guards.
    #[test]
    fn live_probe_reuses_one_socks_connection() {
        if std::env::var("BAMBAD_PROBE_LIVE").is_err() {
            return;
        }
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock socks");
        let port = listener.local_addr().expect("mock socks addr").port();
        let accepts = Arc::new(AtomicUsize::new(0));
        let accepted = accepts.clone();
        let server = std::thread::spawn(move || {
            let (mut client, _) = listener.accept().expect("accept probe");
            accepted.fetch_add(1, Ordering::SeqCst);

            let mut greeting = [0u8; 2];
            client.read_exact(&mut greeting).expect("greeting");
            let mut methods = vec![0u8; usize::from(greeting[1])];
            client.read_exact(&mut methods).expect("methods");
            client.write_all(&[5, 0]).expect("method reply");

            let mut head = [0u8; 4];
            client.read_exact(&mut head).expect("request head");
            assert_eq!(head[3], 3, "probe must send a domain to the proxy");
            let mut length = [0u8; 1];
            client.read_exact(&mut length).expect("host length");
            let mut host = vec![0u8; usize::from(length[0])];
            client.read_exact(&mut host).expect("host");
            let mut port_bytes = [0u8; 2];
            client.read_exact(&mut port_bytes).expect("port");
            let host = String::from_utf8(host).expect("host text");
            let port = u16::from_be_bytes(port_bytes);
            let mut remote = TcpStream::connect((host.as_str(), port)).expect("target connect");
            client
                .write_all(&[5, 0, 0, 1, 0, 0, 0, 0, 0, 0])
                .expect("socks success");

            let mut client_reader = client.try_clone().expect("clone client");
            let mut remote_writer = remote.try_clone().expect("clone remote");
            let upstream = std::thread::spawn(move || {
                let _ = std::io::copy(&mut remote_writer, &mut client_reader);
            });
            let _ = std::io::copy(&mut client, &mut remote);
            // Closing the client half is not enough: the upstream copy still
            // holds a clone of the remote socket and would wait for gstatic's
            // idle keep-alive timeout.
            let _ = client.shutdown(std::net::Shutdown::Both);
            let _ = remote.shutdown(std::net::Shutdown::Both);
            let _ = upstream.join();
        });

        let latency = measure(Route::Socks(port), Duration::from_secs(10)).expect("live probe");
        assert!(latency >= 1, "latency was {latency}");
        server.join().expect("mock socks server");
        assert_eq!(
            accepts.load(Ordering::SeqCst),
            1,
            "warm-up and samples must reuse one SOCKS connection"
        );
        println!("live probe ttfb {latency} ms");
    }

    /// Manual check: run the real config through the full-config probe.
    #[test]
    #[ignore]
    fn full_config_probe_reports_ttfb() {
        let path = std::env::var("BAMDAD_PROBE_CONFIG").expect("set BAMDAD_PROBE_CONFIG");
        let text = std::fs::read_to_string(path).expect("read probe config");
        let config: Value = serde_json::from_str(&text).expect("parse probe config");
        let ms = measure_profile(CoreKind::Xray, &config, Duration::from_secs(10))
            .expect("full-config probe");
        assert!(ms >= 1, "ttfb was {ms}");
        println!("full-config ttfb {ms} ms");
    }

    /// Manual check: the direct route is the active-native path. Ignored by
    /// default because it needs internet access.
    #[test]
    #[ignore]
    fn direct_route_reports_a_ttfb() {
        let ms = measure(Route::Direct, Duration::from_secs(4)).unwrap();
        assert!(ms >= 1, "ttfb was {ms}");
        println!("direct ttfb {ms} ms");
    }
}
