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
use std::io::Write;
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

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
    let order: HashMap<String, usize> = jobs
        .iter()
        .enumerate()
        .map(|(index, job)| (job.id.clone(), index))
        .collect();
    let collected = Mutex::new(Vec::with_capacity(jobs.len()));
    measure_batch_stream(jobs, timeout, |result| {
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
            measure_chunk(core, chunk, timeout, &mut splits, &sink);
        }
    }
}

fn measure_chunk<F>(
    core: CoreKind,
    jobs: Vec<BatchJob>,
    timeout: Duration,
    splits: &mut usize,
    sink: &Mutex<F>,
) where
    F: Fn(BatchResult) + Send,
{
    // A merged core is all-or-nothing: one config Xray rejects (a placeholder
    // node, an unsupported combination) makes the whole process exit and
    // every job in the chunk look dead. Isolate the bad config by retrying
    // smaller groups instead of reporting the whole subscription as failed.
    if run_chunk(core, &jobs, timeout, sink) {
        return;
    }
    if jobs.len() > 1 && *splits < MAX_SPLITS {
        *splits += 1;
        let mut jobs = jobs;
        let right = jobs.split_off(jobs.len() / 2);
        measure_chunk(core, jobs, timeout, splits, sink);
        measure_chunk(core, right, timeout, splits, sink);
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
fn run_chunk<F>(core: CoreKind, jobs: &[BatchJob], timeout: Duration, sink: &Mutex<F>) -> bool
where
    F: Fn(BatchResult) + Send,
{
    let Some(binary_path) = binary::resolve_kind(core) else {
        return false;
    };
    let Ok(ports) = reserve_ports(jobs.len()) else {
        return false;
    };
    let Ok(config) = merged_config(core, jobs, &ports) else {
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
    let Some(binary_path) = binary::resolve_kind(core) else {
        return Err(CoreError::Spawn("core binary is not available".to_string()));
    };
    let socks_port = config::free_port()?;
    let http_port = config::free_port()?;
    let api_port = config::free_port()?;
    let mut settings = AppSettings::default();
    settings.socks_port = socks_port;
    settings.http_port = http_port;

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

fn merged_config(core: CoreKind, jobs: &[BatchJob], ports: &[u16]) -> Result<Value> {
    let mut inbounds = Vec::with_capacity(jobs.len());
    let mut outbounds = Vec::with_capacity(jobs.len());
    let mut rules = Vec::with_capacity(jobs.len());

    for (index, job) in jobs.iter().enumerate() {
        let mut outbound = primary_outbound(core, &job.config)
            .ok_or_else(|| CoreError::Spawn(format!("probe {} has no outbound", job.id)))?;
        let out_tag = format!("probe-out-{index}");
        outbound["tag"] = json!(out_tag);
        // Mux keeps a warm connection to the proxy server between samples and
        // across configs, which is what makes warm TTFB meaningful. Not used
        // with XHTTP (own multiplexing) or REALITY (known failures).
        let stream = outbound.get("streamSettings");
        let network = stream
            .and_then(|stream| stream.get("network"))
            .and_then(Value::as_str)
            .unwrap_or("");
        let security = stream
            .and_then(|stream| stream.get("security"))
            .and_then(Value::as_str)
            .unwrap_or("");
        let protocol = outbound
            .get("protocol")
            .or_else(|| outbound.get("type"))
            .and_then(Value::as_str)
            .unwrap_or("");
        let bypass = matches!(
            protocol,
            "freedom" | "blackhole" | "direct" | "block" | "dns"
        );
        let mux_disabled = outbound
            .get("mux")
            .and_then(|mux| mux.get("enabled"))
            .and_then(Value::as_bool)
            == Some(false);
        if core == CoreKind::Xray
            && !bypass
            && !mux_disabled
            && !protocol.eq_ignore_ascii_case("shadowsocks")
            && !network.eq_ignore_ascii_case("xhttp")
            && !security.eq_ignore_ascii_case("reality")
        {
            outbound["mux"] = json!({ "enabled": true, "concurrency": 8 });
        }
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

    match core {
        CoreKind::Xray => Ok(json!({
            "log": { "loglevel": "warning" },
            "inbounds": inbounds,
            "outbounds": outbounds,
            "routing": {
                "domainStrategy": "IPIfNonMatch",
                "rules": rules
            }
        })),
        CoreKind::SingBox => Ok(json!({
            "log": { "level": "warn", "timestamp": false },
            "inbounds": inbounds,
            "outbounds": outbounds,
            "route": {
                "rules": rules,
                "final": "probe-out-0"
            }
        })),
    }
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

/// The unified latency prober.
///
/// Warms the path with one request (connection/DNS/TLS setup, excluded from
/// the result), then takes [SAMPLES] timed requests on the warm connection and
/// returns the lowest TTFB. The whole call is bounded by `timeout`.
pub fn measure(route: Route, timeout: Duration) -> Result<u64> {
    let proxy = match route {
        Route::Socks(port) => Some(port),
        Route::Direct => None,
    };
    best_ttfb(&agent(proxy)?, timeout)
}

fn request(socks_port: u16, timeout: Duration) -> Result<u64> {
    measure(Route::Socks(socks_port), timeout)
}

fn agent(proxy: Option<u16>) -> Result<ureq::Agent> {
    let mut builder = ureq::AgentBuilder::new()
        .timeout_connect(Duration::from_secs(5))
        .timeout(Duration::from_secs(5));
    if let Some(port) = proxy {
        let proxy = ureq::Proxy::new(format!("socks5://127.0.0.1:{port}"))
            .map_err(|error| CoreError::Spawn(format!("invalid probe proxy: {error}")))?;
        builder = builder.proxy(proxy);
    }
    Ok(builder.build())
}

/// One warm-up request, then [SAMPLES] timed requests on the same connection.
/// The whole loop is bounded by `timeout`, so a dead profile costs one budget,
/// not one per sample.
fn best_ttfb(agent: &ureq::Agent, timeout: Duration) -> Result<u64> {
    let deadline = Instant::now() + timeout;
    // The first request pays connection, DNS and TLS setup. If it fails,
    // retrying only burns the budget, so report a failure immediately.
    // One retry: a transient failure under a loaded ping-all must not mark a
    // healthy config as dead, and the budget still bounds the whole call.
    match sample(agent, remaining(&deadline)) {
        Some(_) => {}
        None => match sample(agent, remaining(&deadline)) {
            Some(_) => {}
            None => {
                return Err(CoreError::Spawn("probe request failed".to_string()));
            }
        },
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
        *slot = sample(agent, left);
    }
    let best = strict_best(&samples)
        .ok_or_else(|| CoreError::Spawn("one or more probe samples failed".to_string()))?;
    Ok(best.max(1))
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

fn sample(agent: &ureq::Agent, timeout: Duration) -> Option<u64> {
    let started = Instant::now();
    // HEAD matches v2rayNG's real-ping request: no response body to wait for,
    // only the status line and headers.
    let request = agent.request("HEAD", TARGET).timeout(timeout);
    let response = request.call().ok()?;
    // Stop the clock at the response headers. Reading the body afterwards was
    // charging the whole page download to "TTFB" and inflated slow pages.
    let elapsed = started.elapsed().as_millis() as u64;
    let status = response.status();
    // Consume the (empty) body so ureq can return the connection to its pool
    // and the next sample reuses it.
    let _ = response.into_string();
    if status >= 400 {
        return None;
    }
    Some(elapsed)
}

#[cfg(test)]
mod probe_tests {
    use super::*;

    #[test]
    fn strict_probe_needs_all_three_samples() {
        assert_eq!(
            strict_best(&[Some(100), Some(110), Some(220)]),
            Some(100)
        );
        assert_eq!(strict_best(&[Some(100), None, Some(220)]), None);
        assert_eq!(strict_best(&[Some(100), Some(110)]), None);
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
