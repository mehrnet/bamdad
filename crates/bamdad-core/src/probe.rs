use std::collections::HashMap;
use std::io::Write;
use std::mem::MaybeUninit;
use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use serde_json::Value;
use socket2::{Domain, Protocol as SocketProtocol, Socket, Type};
use tokio::net::TcpStream as TokioTcpStream;

use crate::config::{self, AppSettings};
use crate::error::{CoreError, Result};
use crate::{binary, paths, CoreKind};

/// Optional hook that binds a freshly created socket to the device's physical
/// network. On Android the app's sockets otherwise follow the active VPN, which
/// would make a latency probe measure the tunnel instead of the raw path.
static SOCKET_PROTECTOR: OnceLock<fn(i32) -> bool> = OnceLock::new();

pub fn set_socket_protector(protector: fn(i32) -> bool) {
    let _ = SOCKET_PROTECTOR.set(protector);
}

fn protect_socket(socket: &Socket) {
    #[cfg(unix)]
    if let Some(protector) = SOCKET_PROTECTOR.get() {
        use std::os::fd::AsRawFd;
        let _ = protector(socket.as_raw_fd());
    }
    #[cfg(not(unix))]
    let _ = socket;
}

/// Transport-level latency shared by the TCP-based protocols.
///
/// Proxy protocols (VLESS, VMess, Trojan, Shadowsocks, and their
/// TLS/REALITY/WS/gRPC variants) and TCP OpenVPN listen on TCP, so a timed TCP
/// handshake is a meaningful "ping". It intentionally does not send
/// credentials, so it is safe to run for every saved profile. UDP transports
/// are measured by [`best_native_latency`] instead.
pub async fn tcp_latency(host: &str, port: u16, timeout: Duration) -> Result<u64> {
    if host.trim().is_empty() || port == 0 {
        return Err(CoreError::InvalidLink(
            "profile has no reachable endpoint".to_string(),
        ));
    }

    let start = Instant::now();
    let connect = TokioTcpStream::connect((host, port));
    match tokio::time::timeout(timeout, connect).await {
        Ok(Ok(stream)) => {
            drop(stream);
            Ok(start.elapsed().as_millis() as u64)
        }
        Ok(Err(error)) => Err(CoreError::Io(error)),
        Err(_) => Err(CoreError::Spawn(format!(
            "timed out after {} ms",
            timeout.as_millis()
        ))),
    }
}

/// Best-of-three warm TCP handshakes, all attempted concurrently.
///
/// This is the latency users compare against other clients: it does not start
/// or wait for a core, so numbers stay in the same range as a raw ping while
/// the minimum of three attempts removes one-off scheduling jitter.
pub async fn best_tcp_latency(host: &str, port: u16, timeout: Duration) -> Result<u64> {
    if host.trim().is_empty() || port == 0 {
        return Err(CoreError::InvalidLink(
            "profile has no reachable endpoint".to_string(),
        ));
    }

    // Resolve once, outside the measured section. Resolving on every attempt
    // made a 100 ms endpoint look like 400 ms, and concurrent DNS queries made
    // it worse.
    // DNS is resolved outside the measured span and gets a more generous
    // budget than the handshake; some mobile resolvers take over two seconds.
    let addrs = Arc::new(resolve_cached(host, port, Duration::from_secs(4)).await?);
    if addrs.is_empty() {
        return Err(CoreError::Spawn(format!("{host} did not resolve")));
    }

    let (first, second, third) = tokio::join!(
        connect_addrs(addrs.clone(), timeout),
        connect_addrs(addrs.clone(), timeout),
        connect_addrs(addrs.clone(), timeout),
    );
    [first, second, third]
        .into_iter()
        .filter_map(Result::ok)
        .min()
        .ok_or_else(|| {
            CoreError::Spawn(format!(
                "all TCP probes failed within {} ms",
                timeout.as_millis()
            ))
        })
}

async fn connect_addrs(addrs: Arc<Vec<SocketAddr>>, timeout: Duration) -> Result<u64> {
    tcp_attempt(addrs, timeout).await
}

async fn tcp_attempt(addrs: Arc<Vec<SocketAddr>>, timeout: Duration) -> Result<u64> {
    let join = tokio::task::spawn_blocking(move || tcp_connect_blocking(addrs.as_slice(), timeout));
    match tokio::time::timeout(timeout + Duration::from_millis(500), join).await {
        Ok(Ok(result)) => result,
        Ok(Err(error)) => Err(CoreError::Spawn(format!("probe task failed: {error}"))),
        Err(_) => Err(CoreError::Spawn(format!(
            "timed out after {} ms",
            timeout.as_millis()
        ))),
    }
}

fn tcp_connect_blocking(addrs: &[SocketAddr], timeout: Duration) -> Result<u64> {
    if addrs.is_empty() {
        return Err(CoreError::Spawn("no resolved address".to_string()));
    }
    let deadline = Instant::now() + timeout;
    let mut ordered: Vec<&SocketAddr> = addrs.iter().collect();
    ordered.sort_by_key(|addr| if addr.is_ipv4() { 0 } else { 1 });
    let mut last_error: Option<std::io::Error> = None;
    let total = ordered.len();
    for (index, addr) in ordered.into_iter().enumerate() {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            break;
        }
        // Share the remaining deadline across untried addresses so a filtered
        // first address cannot starve a working second address.
        let untried = (total - index) as u32;
        let budget = (remaining / untried)
            .max(Duration::from_millis(50))
            .min(remaining);
        let domain = if addr.is_ipv4() {
            Domain::IPV4
        } else {
            Domain::IPV6
        };
        let socket =
            Socket::new(domain, Type::STREAM, Some(SocketProtocol::TCP)).map_err(CoreError::Io)?;
        protect_socket(&socket);
        let start = Instant::now();
        match socket.connect_timeout(&(*addr).into(), budget) {
            Ok(()) => return Ok(start.elapsed().as_millis() as u64),
            Err(error) => last_error = Some(error),
        }
    }
    Err(match last_error {
        Some(error) => CoreError::Io(error),
        None => CoreError::Spawn(format!(
            "TCP probe timed out after {} ms",
            timeout.as_millis()
        )),
    })
}

/// How an endpoint latency was measured.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LatencyMethod {
    /// ICMP echo to the endpoint address: exact round trip, no port involved.
    Icmp,
    /// TCP handshake to the endpoint's own port (TCP OpenVPN, IPSec gateways).
    Tcp,
    /// TCP handshake to a web port on the same host. The real transport is UDP
    /// and did not answer ICMP, so this measures the path, not the port.
    TcpApproximate,
}

/// Endpoint latency plus how it was obtained.
#[derive(Debug, Clone, Copy)]
pub struct Latency {
    pub ms: u64,
    pub method: LatencyMethod,
}

impl Latency {
    /// True when the number describes the host path rather than the transport.
    pub fn approximate(&self) -> bool {
        self.method == LatencyMethod::TcpApproximate
    }
}

/// Endpoint latency for native transports, measured with the protocol in mind.
///
/// WireGuard, AmneziaWG, and UDP OpenVPN cannot be pinged over TCP: their port
/// does not answer a handshake. ICMP is the honest measurement there. When the
/// host filters ICMP, the transport port is tried as TCP (covers TCP OpenVPN)
/// and finally the host's web ports, which measure the path RTT and are
/// reported as approximate.
pub async fn best_native_latency(host: &str, port: u16, timeout: Duration) -> Result<Latency> {
    if host.trim().is_empty() {
        return Err(CoreError::InvalidLink(
            "profile has no reachable endpoint".to_string(),
        ));
    }

    if let Ok(ms) = best_icmp_latency(host, port, Duration::from_millis(1_200)).await {
        return Ok(Latency {
            ms,
            method: LatencyMethod::Icmp,
        });
    }

    // Run the fallbacks together so a filtered endpoint costs one timeout.
    let (own, https, http) = tokio::join!(
        best_tcp_latency(host, port, timeout),
        best_tcp_latency(host, 443, timeout),
        best_tcp_latency(host, 80, timeout),
    );

    if let Ok(ms) = own {
        return Ok(Latency {
            ms,
            method: LatencyMethod::Tcp,
        });
    }
    if let Ok(ms) = https.or(http) {
        return Ok(Latency {
            ms,
            method: LatencyMethod::TcpApproximate,
        });
    }

    Err(CoreError::Spawn(format!(
        "{host} answered neither ICMP nor TCP within {} ms",
        timeout.as_millis()
    )))
}

/// Latency probe for transports that do not expose a TCP listener
/// (WireGuard, AmneziaWG, and UDP OpenVPN). Uses an unprivileged ICMP echo
/// socket, which Android and desktop Unix allow without root.
pub async fn best_icmp_latency(host: &str, port: u16, timeout: Duration) -> Result<u64> {
    if host.trim().is_empty() {
        return Err(CoreError::InvalidLink(
            "profile has no reachable endpoint".to_string(),
        ));
    }

    let addrs = resolve_cached(host, port.max(1), Duration::from_secs(4)).await?;
    let ip = addrs
        .iter()
        .map(SocketAddr::ip)
        .find(IpAddr::is_ipv4)
        .or_else(|| addrs.first().map(SocketAddr::ip))
        .ok_or_else(|| CoreError::Spawn(format!("{host} did not resolve")))?;

    let probe = |timeout: Duration| tokio::task::spawn_blocking(move || icmp_once(ip, timeout));
    let (first, second, third) = tokio::join!(probe(timeout), probe(timeout), probe(timeout));
    [first, second, third]
        .into_iter()
        .filter_map(|joined| joined.ok())
        .filter_map(|result| result.ok())
        .min()
        .ok_or_else(|| {
            CoreError::Spawn(format!(
                "all ICMP probes failed within {} ms",
                timeout.as_millis()
            ))
        })
}

fn icmp_once(addr: IpAddr, timeout: Duration) -> Result<u64> {
    let (domain, protocol) = if addr.is_ipv4() {
        (Domain::IPV4, SocketProtocol::ICMPV4)
    } else {
        (Domain::IPV6, SocketProtocol::ICMPV6)
    };
    let socket = Socket::new(domain, Type::DGRAM, Some(protocol)).map_err(CoreError::Io)?;
    protect_socket(&socket);
    socket
        .set_read_timeout(Some(timeout))
        .map_err(CoreError::Io)?;
    socket
        .set_write_timeout(Some(timeout))
        .map_err(CoreError::Io)?;

    let mut packet = [0u8; 16];
    packet[0] = if addr.is_ipv4() { 8 } else { 128 };
    let seq = (std::process::id() as u16) ^ (timeout.subsec_nanos() as u16);
    packet[6..8].copy_from_slice(&seq.to_be_bytes());
    if addr.is_ipv4() {
        let sum = icmp_checksum(&packet);
        packet[2..4].copy_from_slice(&sum.to_be_bytes());
    }

    let start = Instant::now();
    socket
        .send_to(&packet, &SocketAddr::new(addr, 0).into())
        .map_err(CoreError::Io)?;

    let mut buf = [MaybeUninit::<u8>::uninit(); 512];
    loop {
        let (read, from) = socket.recv_from(&mut buf).map_err(CoreError::Io)?;
        if read < 8 || from.as_socket().map(|addr| addr.ip()) != Some(addr) {
            continue;
        }
        // SAFETY: recv_from reported `read` initialized bytes.
        let data = unsafe { std::slice::from_raw_parts(buf.as_ptr().cast::<u8>(), read) };
        let expected = if addr.is_ipv4() { 0 } else { 129 };
        if data[0] == expected && data[6..8] == seq.to_be_bytes() {
            return Ok(start.elapsed().as_millis() as u64);
        }
    }
}

fn icmp_checksum(data: &[u8]) -> u16 {
    let mut sum = 0u32;
    for chunk in data.chunks(2) {
        let word = if chunk.len() == 2 {
            u16::from_be_bytes([chunk[0], chunk[1]])
        } else {
            u16::from_be_bytes([chunk[0], 0])
        };
        sum += u32::from(word);
    }
    while sum >> 16 != 0 {
        sum = (sum & 0xffff) + (sum >> 16);
    }
    !(sum as u16)
}

fn dns_cache() -> &'static Mutex<HashMap<(String, u16), (Instant, Vec<SocketAddr>)>> {
    static CACHE: OnceLock<Mutex<HashMap<(String, u16), (Instant, Vec<SocketAddr>)>>> =
        OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

pub async fn prefetch_dns(host: &str, port: u16) {
    let _ = resolve_cached(host, port, Duration::from_secs(4)).await;
}

async fn resolve_cached(host: &str, port: u16, timeout: Duration) -> Result<Vec<SocketAddr>> {
    let key = (host.to_string(), port);
    if let Ok(cache) = dns_cache().lock() {
        if let Some((at, addrs)) = cache.get(&key) {
            if at.elapsed() < Duration::from_secs(300) {
                return Ok(addrs.clone());
            }
        }
    }

    let resolved = tokio::time::timeout(timeout, tokio::net::lookup_host((host, port)))
        .await
        .map_err(|_| CoreError::Spawn(format!("DNS lookup for {host} timed out")))?
        .map_err(CoreError::Io)?;
    let addrs: Vec<SocketAddr> = resolved.collect();
    if !addrs.is_empty() {
        if let Ok(mut cache) = dns_cache().lock() {
            cache.insert(key, (Instant::now(), addrs.clone()));
        }
    }
    Ok(addrs)
}

const PROBE_TARGETS: &[&str] = &[
    "https://www.google.com/generate_204",
    "https://www.gstatic.com/generate_204",
    "https://cp.cloudflare.com/generate_204",
];

struct CoreProcess {
    child: Child,
    config_file: Option<PathBuf>,
}

impl Drop for CoreProcess {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        if let Some(path) = self.config_file.take() {
            let _ = std::fs::remove_file(path);
        }
    }
}

fn launch_core(
    core: CoreKind,
    binary: &Path,
    config: &Value,
    assets: &Path,
    work_dir: &Path,
) -> Result<CoreProcess> {
    let _ = std::fs::create_dir_all(work_dir);
    let _ = std::fs::create_dir_all(assets);

    let mut command = Command::new(binary);
    crate::process::hide_console(&mut command);
    command
        .env("XRAY_LOCATION_ASSET", assets)
        .current_dir(work_dir)
        .stdout(Stdio::null())
        .stderr(Stdio::null());

    // Make sure a probe core cannot outlive the app if the process is killed
    // while a ping is still running.
    #[cfg(any(target_os = "linux", target_os = "android"))]
    {
        use std::os::unix::process::CommandExt;
        unsafe {
            command.pre_exec(|| {
                libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL);
                Ok(())
            });
        }
    }

    let (child, config_file) = match core {
        CoreKind::Xray => {
            command.stdin(Stdio::piped());
            let mut child = command.spawn().map_err(CoreError::Io)?;
            if let Some(mut stdin) = child.stdin.take() {
                stdin
                    .write_all(config.to_string().as_bytes())
                    .map_err(CoreError::Io)?;
                let _ = stdin.flush();
            }
            (child, None)
        }
        CoreKind::SingBox => {
            let path = work_dir.join(format!(
                "probe-singbox-{}-{}.json",
                std::process::id(),
                config::new_id()
            ));
            std::fs::write(&path, config.to_string())
                .map_err(|error| CoreError::Spawn(format!("probe config: {error}")))?;
            command.arg("run").arg("-c").arg(&path).stdin(Stdio::null());
            let child = command.spawn().map_err(CoreError::Io)?;
            (child, Some(path))
        }
    };

    Ok(CoreProcess { child, config_file })
}

fn wait_for_port(port: u16, deadline: Instant) -> bool {
    let address = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
    loop {
        if TcpStream::connect_timeout(&address, Duration::from_millis(120)).is_ok() {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(40));
    }
}

/// Probe a profile's real end-to-end latency through a temporary core instance.
///
/// A raw TCP handshake only proves that the proxy server's port is reachable; it
/// does not prove that the protocol, credentials, or transport actually work.
/// This launches the profile's own core on disposable local ports, warms up a
/// pooled HTTPS connection through its HTTP inbound, then takes the best of
/// three requests, mirroring the radar-node xray probe. The temporary core is
/// killed before returning.
pub fn tunnel_latency(
    core: CoreKind,
    config: &Value,
    settings: &AppSettings,
    timeout: Duration,
) -> Result<u64> {
    let Some(binary) = binary::resolve_kind(core) else {
        return Err(CoreError::Spawn(format!(
            "{} is not installed",
            core.label()
        )));
    };

    let socks_port = config::free_port()?;
    let http_port = config::free_port()?;
    let api_port = config::free_port()?;
    let mut probe_settings = settings.clone();
    probe_settings.socks_port = socks_port;
    probe_settings.http_port = http_port;
    probe_settings.system_proxy = false;
    // The disposable probe core is not behind the desktop tunnel helper's
    // loopback DNS relay.
    probe_settings.tunnel_mode = false;

    let prepared = config::prepare_config(core, config, &probe_settings, api_port)?;
    let _process = launch_core(
        core,
        &binary,
        &prepared,
        &binary::asset_dir(),
        &paths::run_dir(),
    )?;

    let started = Instant::now();
    let startup_deadline = started + timeout.min(Duration::from_millis(4_000));
    if !wait_for_port(http_port, startup_deadline) {
        return Err(CoreError::Spawn(format!(
            "{} did not open its HTTP inbound",
            core.label()
        )));
    }

    let proxy = ureq::Proxy::new(&format!("http://127.0.0.1:{http_port}"))
        .map_err(|error| CoreError::Spawn(format!("probe proxy: {error}")))?;
    let agent = crate::http::agent_builder()
        .proxy(Some(proxy))
        .timeout_global(Some(Duration::from_millis(2_000)))
        .build()
        .new_agent();

    // Pre-warm: find a target that answers and prime the pooled TLS
    // connection. The warm-up request itself is not part of the result.
    let mut target: Option<&'static str> = None;
    for candidate in PROBE_TARGETS {
        if fetch_204(&agent, candidate) {
            target = Some(candidate);
            break;
        }
    }
    let Some(mut target) = target else {
        return Err(CoreError::Spawn("probe request failed".to_string()));
    };

    // Best of 3 on the warmed connection. Taking the minimum removes the
    // occasional slow packet without hiding a consistently slow tunnel.
    // Fire the three samples concurrently over the warmed connection pool and
    // keep the best one. This gives the same best-of-three result without
    // paying three sequential round trips.
    let mut best = measure_best_of_three(&agent, target);
    if best.is_none() {
        for candidate in PROBE_TARGETS {
            if *candidate == target {
                continue;
            }
            let started = Instant::now();
            if fetch_204(&agent, candidate) {
                target = candidate;
                let _ = started;
                best = measure_best_of_three(&agent, target);
                if best.is_some() {
                    break;
                }
            }
        }
    }

    best.map(Ok)
        .unwrap_or_else(|| Err(CoreError::Spawn("probe request failed".to_string())))
}

fn measure_best_of_three(agent: &ureq::Agent, target: &'static str) -> Option<u64> {
    std::thread::scope(|scope| {
        let mut handles = Vec::with_capacity(3);
        for _ in 0..3 {
            let agent = agent.clone();
            handles.push(scope.spawn(move || {
                let started = Instant::now();
                if fetch_204(&agent, target) {
                    Some(started.elapsed().as_millis() as u64)
                } else {
                    None
                }
            }));
        }
        handles
            .into_iter()
            .filter_map(|handle| handle.join().ok().flatten())
            .min()
    })
}

fn fetch_204(agent: &ureq::Agent, url: &str) -> bool {
    match agent.get(url).call() {
        Ok(response) => (200..400).contains(&response.status().as_u16()),
        Err(_) => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn probes_a_local_listener() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            let _ = listener.accept().await;
        });

        let latency = tcp_latency("127.0.0.1", port, Duration::from_secs(1))
            .await
            .unwrap();
        assert!(latency < 1_000);
    }

    #[tokio::test]
    async fn icmp_probes_loopback() {
        // Some CI runners and locked-down hosts disable unprivileged ICMP
        // sockets; the runtime falls back to a TCP RTT there.
        if let Ok(latency) = best_icmp_latency("127.0.0.1", 1, Duration::from_millis(750)).await {
            assert!(latency < 750);
        }
    }

    #[tokio::test]
    async fn native_falls_back_to_a_listener() {
        // ICMP may be unavailable; the TCP fallback must still measure.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            for _ in 0..3 {
                let _ = listener.accept().await;
            }
        });
        let latency = best_native_latency("127.0.0.1", port, Duration::from_secs(1))
            .await
            .unwrap();
        assert!(latency.ms < 1_000);
        assert!(!latency.approximate());
    }

    #[test]
    fn approximate_only_for_web_port_fallbacks() {
        for method in [LatencyMethod::Icmp, LatencyMethod::Tcp] {
            assert!(!Latency { ms: 10, method }.approximate());
        }
        assert!(Latency {
            ms: 10,
            method: LatencyMethod::TcpApproximate
        }
        .approximate());
    }

    #[tokio::test]
    async fn tcp_probe_falls_through_dead_resolved_address() {
        let dead = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let dead_port = dead.local_addr().unwrap().port();
        drop(dead);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let live_port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            let _ = listener.accept().await;
        });
        let addrs = vec![
            SocketAddr::from(([127, 0, 0, 1], dead_port)),
            SocketAddr::from(([127, 0, 0, 1], live_port)),
        ];
        let latency = tcp_connect_blocking(&addrs, Duration::from_secs(1)).unwrap();
        assert!(latency < 1_000);
    }

    #[tokio::test]
    async fn rejects_empty_endpoints() {
        assert!(tcp_latency("", 0, Duration::from_millis(50)).await.is_err());
        assert!(best_native_latency("", 0, Duration::from_millis(50))
            .await
            .is_err());
    }
}
