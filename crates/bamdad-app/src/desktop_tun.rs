//! Desktop tunnel: the privileged helper plus the tun2socks sidecar.
//!
//! Linux uses polkit (`pkexec`), macOS asks for an administrator password with
//! `osascript`, and Windows raises a UAC prompt through PowerShell. In every
//! case the helper owns the TUN device and routing, while the sidecar forwards
//! packets into the core's SOCKS listener.
//!
//! Lifecycle: the app starts the helper with `--parent-pid`, so a crashed app
//! cannot leave routes pointing at a dead device. A stop file in the run
//! directory asks a live helper to restore routing and exit; this works even
//! when the helper is root and the app is not.

#![cfg(not(target_os = "android"))]

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use bamdad_core::paths;

static ACTIVE: Mutex<Option<Child>> = Mutex::new(None);
/// Set while a normal tun2socks helper is live with our control/ack files.
static LIVE: Mutex<Option<LiveControl>> = Mutex::new(None);

struct LiveControl {
    sent: HashSet<String>,
    key: String,
    control: PathBuf,
    ack: PathBuf,
    native_openvpn: bool,
}
/// Serializes start and stop. Without it a stop that wins the race while
/// `start` is still waiting for the helper would see no child, return, and
/// leave the tunnel running after the user disconnected.
static LIFECYCLE: Mutex<()> = Mutex::new(());
/// Every start/stop request gets a monotonic token at call time. A queued
/// operation that is no longer the latest request must not tear down or
/// launch a tunnel on behalf of an older attempt.
static REQUEST_SEQUENCE: AtomicU64 = AtomicU64::new(0);
static LATEST_REQUEST: AtomicU64 = AtomicU64::new(0);

fn begin_request() -> u64 {
    let token = REQUEST_SEQUENCE.fetch_add(1, Ordering::SeqCst) + 1;
    LATEST_REQUEST.store(token, Ordering::SeqCst);
    token
}

fn request_current(token: u64) -> bool {
    LATEST_REQUEST.load(Ordering::SeqCst) == token
}

/// Fixed IPv4/IPv6 addresses the desktop helper assigns to its TUN before
/// native OpenVPN replaces them with server-pushed addresses.
pub const TUN_ADDRESS_V4: std::net::Ipv4Addr = std::net::Ipv4Addr::new(10, 255, 0, 1);
pub const TUN_ADDRESS_V6: std::net::Ipv6Addr = std::net::Ipv6Addr::new(0xfd00, 0, 0, 0, 0, 0, 0, 1);

/// How long the user has to approve the elevation prompt and the helper has to
/// configure the device. Country bypass lists can contain thousands of routes,
/// which macOS installs one prefix at a time.
const READY_TIMEOUT: Duration = Duration::from_secs(180);
/// How long the helper gets to restore routing before the app gives up.
const STOP_TIMEOUT: Duration = Duration::from_secs(8);

/// Whether this build can tunnel desktop traffic at all.
pub fn supported() -> bool {
    cfg!(any(
        target_os = "linux",
        target_os = "macos",
        target_os = "windows"
    ))
}

fn exe_name(stem: &str) -> String {
    if cfg!(target_os = "windows") {
        format!("{stem}.exe")
    } else {
        stem.to_string()
    }
}

fn binary(env_var: &str, name: &str) -> Option<PathBuf> {
    if let Ok(path) = std::env::var(env_var) {
        let path = PathBuf::from(path);
        if path.is_file() {
            return Some(path);
        }
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            let candidate = dir.join(name);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    std::env::var_os("PATH").and_then(|paths| {
        std::env::split_paths(&paths)
            .map(|dir| dir.join(name))
            .find(|candidate| candidate.is_file())
    })
}

fn helper_path() -> Result<PathBuf, String> {
    binary("BAMDAD_TUN_HELPER", &exe_name("bamdad-tun-helper"))
        .ok_or_else(|| "bamdad-tun-helper is not next to the app".to_string())
}

fn tun2socks_path() -> Result<PathBuf, String> {
    binary("BAMDAD_TUN2SOCKS", &exe_name("bamdad-tun2socks"))
        .ok_or_else(|| "bamdad-tun2socks is not next to the app".to_string())
}

fn state_path() -> PathBuf {
    paths::run_dir().join("tun.state")
}

fn stop_path() -> PathBuf {
    paths::run_dir().join("tun.stop")
}

fn log_path() -> PathBuf {
    paths::run_dir().join("tun.log")
}

/// Country bypass lists are far larger than a Windows command line allows, so
/// the helper reads them from this file instead of `--bypass` arguments.
fn bypass_path() -> PathBuf {
    paths::run_dir().join("tun.bypass")
}

fn control_path() -> PathBuf {
    paths::run_dir().join("tun.control")
}

fn control_ack_path() -> PathBuf {
    paths::run_dir().join("tun.ack")
}

fn error_path() -> PathBuf {
    paths::run_dir().join("tun.error")
}

/// Written by the helper when its payload exits unexpectedly. The controller
/// supervisor turns this into a reconnect and keeps the TUN in place when the
/// kill switch is enabled.
fn payload_failure_path() -> PathBuf {
    paths::run_dir().join("tun.payload-failure")
}

/// Reads and clears the helper's payload-exit notification.
pub fn take_payload_failure() -> Option<String> {
    let path = payload_failure_path();
    let text = fs::read_to_string(&path).ok()?;
    let _ = fs::remove_file(&path);
    let text = text.trim();
    if text.is_empty() {
        None
    } else {
        Some(text.to_string())
    }
}

fn native_restart_path() -> PathBuf {
    paths::run_dir().join("ovpn-native.restart")
}

/// Remove per-attempt native OpenVPN ready markers so a reconnect cannot be
/// fooled by a marker left by the previous sidecar (or the legacy fixed path).
fn remove_native_ready_files() {
    let run = paths::run_dir();
    let _ = fs::remove_file(run.join("ovpn-native.ready"));
    if let Ok(entries) = fs::read_dir(&run) {
        for entry in entries.flatten() {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if name.starts_with("ovpn-native-") && name.ends_with(".ready") {
                let _ = fs::remove_file(entry.path());
            }
        }
    }
}

/// True while the normal desktop tunnel helper is live with the control file.
pub fn active() -> bool {
    LIVE.lock().map(|slot| slot.is_some()).unwrap_or(false)
}

/// Clears the live marker after the supervisor observes the helper gone, so
/// callers do not keep reporting a dead helper as an active traffic block.
pub fn invalidate_live() {
    if let Ok(mut slot) = LIVE.lock() {
        *slot = None;
    }
}

fn sorted_unique(values: &[String]) -> Vec<String> {
    let mut values = values.to_vec();
    values.sort();
    values.dedup();
    values
}

fn effective_relay_dns<'a>(dns: &'a [String], relay_dns: &'a [String]) -> &'a [String] {
    if relay_dns.is_empty() {
        dns
    } else {
        relay_dns
    }
}

fn live_key(port: u16, dns: &[String], routes: &[String], relay_dns: &[String]) -> String {
    format!(
        "port={port}\ndns={}\nroutes={}\nrelay={}\n",
        sorted_unique(dns).join(","),
        sorted_unique(routes).join(","),
        sorted_unique(effective_relay_dns(dns, relay_dns)).join(",")
    )
}

/// Native OpenVPN reconnects allocate a fresh stats port and config file on
/// every attempt, so only the DNS and route split define whether the existing
/// helper TUN can carry the replacement payload.
fn native_live_key(dns: &[String], routes: &[String]) -> String {
    format!(
        "native-openvpn\ndns={}\nroutes={}\n",
        sorted_unique(dns).join(","),
        sorted_unique(routes).join(",")
    )
}

fn bypass_set(bypass: &[String]) -> HashSet<String> {
    bypass
        .iter()
        .map(|cidr| cidr.trim())
        .filter(|cidr| !cidr.is_empty())
        .map(ToOwned::to_owned)
        .collect()
}

fn bypass_within(sent: &HashSet<String>, desired: &HashSet<String>) -> bool {
    sent.iter().all(|cidr| desired.contains(cidr))
}

/// Whether an existing native OpenVPN helper can be kept across reconnect and
/// only its sidecar payload replaced. Extra helper bypasses are allowed (they
/// stay on the physical interface), but every one they already have must be
/// in the new desired set so the new connection cannot lose a physical route.
fn native_openvpn_reusable(dns: &[String], routes: &[String], bypass: &[String]) -> bool {
    let desired_bypass = bypass_set(bypass);
    let matches = LIVE
        .lock()
        .map(|slot| {
            slot.as_ref().is_some_and(|live| {
                live.native_openvpn
                    && live.key == native_live_key(dns, routes)
                    && bypass_within(&live.sent, &desired_bypass)
            })
        })
        .unwrap_or(false);
    matches && helper_running()
}

/// Whether the live helper already carries the same port, DNS and route split.
/// Bypass prefixes can be added live through the control file, so a reconnect
/// can keep the existing TUN instead of briefly restoring physical routing.
pub fn active_matches(
    socks_port: u16,
    dns: &[String],
    routes: &[String],
    bypass: &[String],
    relay_dns: &[String],
) -> bool {
    let desired_bypass = bypass_set(bypass);
    let matches = LIVE
        .lock()
        .map(|slot| {
            slot.as_ref().is_some_and(|live| {
                !live.native_openvpn
                    && live.key == live_key(socks_port, dns, routes, relay_dns)
                    && bypass_within(&live.sent, &desired_bypass)
            })
        })
        .unwrap_or(false);
    matches && helper_running()
}

/// Process supervision probe for the privileged helper (and the sidecar it
/// execs). On Unix the helper stays alive for the whole session, so an exited
/// child is an unexpected drop. On Windows the PowerShell launcher exits after
/// elevation, so the live marker plus helper state file are the signal.
pub fn helper_running() -> bool {
    if !active() {
        return false;
    }
    #[cfg(unix)]
    {
        let mut guard = match ACTIVE.lock() {
            Ok(guard) => guard,
            Err(_) => return false,
        };
        let Some(child) = guard.as_mut() else {
            return false;
        };
        match child.try_wait() {
            Ok(None) => {}
            Ok(Some(_)) | Err(_) => return false,
        }
    }
    state_helper_alive()
}

#[cfg(target_os = "windows")]
fn state_pid() -> Option<u32> {
    let text = fs::read_to_string(state_path()).ok()?;
    text.lines()
        .find_map(|line| line.strip_prefix("pid="))
        .and_then(|value| value.trim().parse::<u32>().ok())
}

/// On Windows the PowerShell launcher exits after elevation, so the state
/// file must carry a live helper PID; an untouched file after a hard helper
/// crash otherwise looked healthy forever.
fn state_helper_alive() -> bool {
    if !state_path().is_file() {
        return false;
    }
    #[cfg(target_os = "windows")]
    {
        state_pid().is_some_and(windows_process_alive)
    }
    #[cfg(not(target_os = "windows"))]
    {
        true
    }
}

#[cfg(target_os = "windows")]
fn windows_process_alive(pid: u32) -> bool {
    use windows_sys::Win32::Foundation::{CloseHandle, STILL_ACTIVE};
    use windows_sys::Win32::System::Threading::{
        GetExitCodeProcess, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
    };
    if pid == 0 {
        return false;
    }
    unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if handle.is_null() {
            return false;
        }
        let mut code = 0u32;
        let ok = GetExitCodeProcess(handle, &mut code) != 0;
        CloseHandle(handle);
        ok && code == STILL_ACTIVE as u32
    }
}

/// Whether the live desktop helper process (and its TUN state) still exists.
/// Returns false when the helper or tun2socks child exited unexpectedly, so
/// the controller can reconnect instead of leaving traffic pointed at a dead
/// interface.
pub fn process_healthy() -> bool {
    if !state_helper_alive() {
        return false;
    }
    if cfg!(target_os = "windows") {
        // The PowerShell elevation launcher exits normally after handing off
        // to the elevated helper; the PID check above is the signal.
        return true;
    }
    let Ok(mut guard) = ACTIVE.lock() else {
        return false;
    };
    match guard.as_mut() {
        Some(child) => matches!(child.try_wait(), Ok(None)),
        None => false,
    }
}

/// Adds host bypass routes to a live tun2socks helper, waiting for it to
/// acknowledge. Used before probing profiles added or edited while connected.
pub fn add_bypasses(cidrs: &[String]) -> Result<(), String> {
    let mut guard = LIVE
        .lock()
        .map_err(|_| "live tunnel control is locked".to_string())?;
    let Some(live) = guard.as_mut() else {
        return Err("live tunnel control is not active".to_string());
    };
    let mut new = Vec::new();
    for cidr in cidrs {
        let cidr = cidr.trim();
        if cidr.is_empty() {
            continue;
        }
        if live.sent.insert(cidr.to_string()) {
            new.push(cidr.to_string());
        }
    }
    if new.is_empty() {
        return Ok(());
    }
    let control = live.control.clone();
    let ack = live.ack.clone();
    let mut lines: Vec<&String> = live.sent.iter().collect();
    lines.sort();
    let mut text = String::new();
    if live.native_openvpn {
        // The OpenVPN sidecar owns the native TUN control lines (addresses,
        // MTU, routes, DNS). Preserve them and only refresh bypass lines;
        // rewriting the whole file would lose server-pushed settings.
        let existing = fs::read_to_string(&control).unwrap_or_default();
        for line in existing.lines() {
            if !line.trim_start().starts_with("bypass ") {
                text.push_str(line);
                text.push('\n');
            }
        }
    }
    for cidr in lines {
        text.push_str("bypass ");
        text.push_str(cidr);
        text.push('\n');
    }
    let _ = fs::remove_file(&ack);
    let tmp = control.with_extension("tmp");
    if let Err(error) = fs::write(&tmp, &text).and_then(|_| fs::rename(&tmp, &control)) {
        for cidr in &new {
            live.sent.remove(cidr);
        }
        return Err(format!("write {}: {error}", control.display()));
    }
    let deadline = Instant::now() + Duration::from_millis(2500);
    loop {
        if fs::read_to_string(&ack)
            .map(|text| text.trim() == "ok")
            .unwrap_or(false)
        {
            return Ok(());
        }
        if Instant::now() >= deadline {
            for cidr in &new {
                live.sent.remove(cidr);
            }
            return Err("tunnel helper did not acknowledge the bypass update".to_string());
        }
        std::thread::sleep(Duration::from_millis(25));
    }
}

/// Checks that the binaries the tunnel needs are in place, so the UI can warn
/// before a connection silently runs without a tunnel.
pub fn probe() -> Result<(), String> {
    if !supported() {
        return Err("tunnel mode is not implemented on this platform".to_string());
    }
    let _ = helper_path()?;
    let _tun2socks = tun2socks_path()?;
    #[cfg(target_os = "windows")]
    if let Some(dir) = _tun2socks.parent() {
        if !dir.join("wintun.dll").is_file() {
            return Err("wintun.dll is not next to bamdad-tun2socks".to_string());
        }
    }
    Ok(())
}

/// Host routes the helper must keep on the physical link: the profile's
/// endpoint addresses.
pub fn bypass_for(host: &str, port: u16) -> Vec<String> {
    use std::net::{IpAddr, ToSocketAddrs};
    let mut out: Vec<String> = Vec::new();
    if let Ok(addresses) = (host, port).to_socket_addrs() {
        for address in addresses {
            let cidr = match address.ip() {
                IpAddr::V4(ip) => format!("{ip}/32"),
                IpAddr::V6(ip) => format!("{ip}/128"),
            };
            if !out.contains(&cidr) {
                out.push(cidr);
            }
        }
    }
    out
}

/// tun2socks uses spf13/pflag, where a single dash means shorthand flags:
/// `-device` is parsed as `-d evice`. Always use the long form.
fn sidecar_args(socks_port: u16) -> Vec<String> {
    let device = if cfg!(target_os = "windows") {
        "tun://bamdad0"
    } else {
        "fd://3"
    };
    vec![
        "--device".into(),
        device.into(),
        "--proxy".into(),
        format!("socks5://127.0.0.1:{socks_port}"),
        "--loglevel".into(),
        "warn".into(),
    ]
}

/// Adds split-tunnel route arguments. IPv6 routes must use `--route6` so the
/// helpers assign an IPv6 address to the TUN and install the route with the
/// IPv6 routing table instead of rejecting or silently dropping it.
fn push_route_args(args: &mut Vec<String>, routes: &[String]) {
    for raw in routes {
        let cidr = raw.trim();
        if cidr.is_empty() {
            continue;
        }
        args.push(if cidr.contains(':') {
            "--route6".into()
        } else {
            "--route".into()
        });
        args.push(cidr.to_string());
    }
}

/// Starts the tunnel and returns a human readable description for the log.
pub fn start(
    socks_port: u16,
    bypass: &[String],
    dns: &[String],
    routes: &[String],
    relay_dns: &[String],
) -> Result<String, String> {
    let token = begin_request();
    let _lifecycle = LIFECYCLE.lock().unwrap();
    if !request_current(token) {
        return Err("tunnel start was superseded".to_string());
    }
    stop_locked()?;
    if !request_current(token) {
        return Err("tunnel start was superseded".to_string());
    }

    if !supported() {
        return Err("tunnel mode is not implemented on this platform".to_string());
    }
    let helper = helper_path()?;
    let tun2socks = tun2socks_path()?;
    if let Err(error) = fs::create_dir_all(paths::run_dir()) {
        return Err(format!("create {}: {error}", paths::run_dir().display()));
    }

    let state = state_path();
    let stop = stop_path();
    let bypass_file = bypass_path();
    let control = control_path();
    let ack = control_ack_path();
    let _ = fs::remove_file(&state);
    let _ = fs::remove_file(&stop);
    let _ = fs::remove_file(&bypass_file);
    let _ = fs::remove_file(&control);
    let _ = fs::remove_file(&ack);
    let _ = fs::remove_file(error_path());
    let _ = fs::remove_file(payload_failure_path());

    let mut args: Vec<String> = vec!["up".into()];
    // macOS lets the kernel pick the utun unit; Windows needs the adapter
    // name so the sidecar can create and the helper can configure it.
    #[cfg(not(target_os = "macos"))]
    {
        args.push("--name".into());
        args.push("bamdad0".into());
    }
    args.extend([
        "--address".into(),
        "10.255.0.1/24".into(),
        "--mtu".into(),
        "1400".into(),
        "--state".into(),
        state.display().to_string(),
        "--stop-file".into(),
        stop.display().to_string(),
        "--parent-pid".into(),
        std::process::id().to_string(),
    ]);
    // Keep the privileged helper for the device/routes, but run the sidecar
    // with the invoking user's credentials on Unix.
    #[cfg(unix)]
    {
        args.push("--uid".into());
        args.push(unsafe { libc::geteuid() }.to_string());
        args.push("--gid".into());
        args.push(unsafe { libc::getegid() }.to_string());
    }
    push_route_args(&mut args, routes);
    if routes.is_empty() {
        #[cfg(any(target_os = "macos", target_os = "windows"))]
        args.push("--default".into());
    }
    // Bypass prefixes are needed in split tunnels too: they are subtracted
    // from the routed prefixes so endpoints, LAN and country ranges stay on
    // the physical interface even when they overlap a selected route.
    if !bypass.is_empty() {
        let mut text = String::new();
        for cidr in bypass {
            text.push_str(cidr);
            text.push('\n');
        }
        fs::write(&bypass_file, text)
            .map_err(|error| format!("write {}: {error}", bypass_file.display()))?;
        args.push("--bypass-file".into());
        args.push(bypass_file.display().to_string());
    }
    for server in dns {
        args.push("--dns".into());
        args.push(server.clone());
    }
    args.push("--control-file".into());
    args.push(control.display().to_string());
    args.push("--control-ack".into());
    args.push(ack.display().to_string());
    // The core's DNS server points at this loopback relay in tunnel mode so
    // the core cannot loop its own upstream queries back through the TUN.
    args.push("--dns-relay-port".into());
    args.push(bamdad_core::config::DESKTOP_DNS_RELAY_PORT.to_string());
    let relay_upstreams: Vec<&String> = if relay_dns.is_empty() {
        dns.iter().collect()
    } else {
        relay_dns.iter().collect()
    };
    for server in relay_upstreams {
        args.push("--relay-dns".into());
        args.push(server.clone());
    }
    args.push("--exec".into());
    args.push(tun2socks.display().to_string());
    args.extend(sidecar_args(socks_port));
    // Windows starts the elevated helper through a launcher that exits
    // immediately, so the helper reports startup failures through this file.
    #[cfg(target_os = "windows")]
    {
        args.push("--error-file".into());
        args.push(error_path().display().to_string());
    }

    let log = fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .open(log_path())
        .map_err(|error| format!("open {}: {error}", log_path().display()))?;
    let log_err = log
        .try_clone()
        .map_err(|error| format!("clone tunnel log: {error}"))?;

    let mut child = launch(&helper, &args, log, log_err)?;
    let deadline = Instant::now() + READY_TIMEOUT;
    loop {
        if !request_current(token) {
            cancel_started(&mut child, &stop);
            return Err("tunnel start was superseded".to_string());
        }
        #[cfg(target_os = "windows")]
        if error_path().is_file() {
            let message = fs::read_to_string(error_path()).unwrap_or_default();
            cancel_started(&mut child, &stop);
            let _ = fs::remove_file(error_path());
            return Err(format!("tunnel helper failed: {}", message.trim()));
        }
        if state.is_file() {
            // The helpers write the state file only after the payload sidecar
            // has been spawned; on Windows the PowerShell launcher has already
            // exited after UAC started the independent helper. On Unix the
            // helper must still be alive: an early clean exit means its child
            // already died and routing may have been torn down.
            match child.try_wait() {
                Ok(Some(status)) => {
                    if !cfg!(target_os = "windows") || !status.success() {
                        return Err(format!(
                            "tunnel helper exited before the tunnel was active ({status}){}",
                            log_tail()
                        ));
                    }
                }
                Ok(None) => {}
                Err(error) => return Err(format!("tunnel helper: {error}")),
            }
            if !request_current(token) {
                cancel_started(&mut child, &stop);
                return Err("tunnel start was superseded".to_string());
            }
            *ACTIVE.lock().unwrap() = Some(child);
            *LIVE.lock().unwrap() = Some(LiveControl {
                sent: bypass
                    .iter()
                    .map(|cidr| cidr.trim())
                    .filter(|cidr| !cidr.is_empty())
                    .map(ToOwned::to_owned)
                    .collect(),
                key: live_key(socks_port, dns, routes, relay_dns),
                control: control.clone(),
                ack: ack.clone(),
                native_openvpn: false,
            });
            return Ok(format!(
                "desktop tunnel up: 10.255.0.1/24 via tun2socks on socks 127.0.0.1:{socks_port}"
            ));
        }

        match child.try_wait() {
            Ok(Some(status)) => {
                // On Windows a successful PowerShell exit only means the
                // elevated helper was started.
                if !cfg!(target_os = "windows") || !status.success() {
                    return Err(format!("tunnel helper exited with {status}{}", log_tail()));
                }
            }
            Ok(None) => {}
            Err(error) => return Err(format!("tunnel helper: {error}")),
        }

        if Instant::now() >= deadline {
            let _ = fs::write(&stop, b"stop");
            let _ = child.kill();
            let _ = child.wait();
            return Err(format!("tunnel helper did not become ready{}", log_tail()));
        }
        std::thread::sleep(Duration::from_millis(25));
    }
}

fn native_sidecar_args(
    sidecar: &Path,
    config: &Path,
    auth: Option<&Path>,
    stats_port: u16,
    control: &Path,
    ack: &Path,
    ready: &Path,
    dns: &[String],
) -> Vec<String> {
    let mut args = vec![
        sidecar.display().to_string(),
        "--native-tun".into(),
        "--config".into(),
        config.display().to_string(),
        "--stats-port".into(),
        stats_port.to_string(),
        "--control-file".into(),
        control.display().to_string(),
        "--control-ack".into(),
        ack.display().to_string(),
        "--ready-file".into(),
        ready.display().to_string(),
    ];
    if !dns.is_empty() {
        // Tell the sidecar whether the user overrode DNS so it knows not to
        // replace the helper's Custom DNS with server-pushed values.
        args.push("--dns".into());
        args.push(dns.join(","));
    }
    if let Some(auth) = auth {
        args.push("--auth-file".into());
        args.push(auth.display().to_string());
    }
    args
}

fn encode_restart_argv(argv: &[String]) -> Result<String, String> {
    if argv.is_empty() {
        return Err("restart command is empty".to_string());
    }
    if argv
        .iter()
        .any(|arg| arg.is_empty() || arg.contains('\n') || arg.contains('\r'))
    {
        return Err("restart command contains an empty or multiline argument".to_string());
    }
    let mut text = String::new();
    for arg in argv {
        text.push_str(arg);
        text.push('\n');
    }
    Ok(text)
}

fn write_restart_argv(path: &Path, argv: &[String]) -> Result<(), String> {
    let text = encode_restart_argv(argv)?;
    let tmp = path.with_extension("tmp");
    fs::write(&tmp, text)
        .and_then(|_| fs::rename(&tmp, path))
        .map_err(|error| {
            let _ = fs::remove_file(&tmp);
            format!("write {}: {error}", path.display())
        })
}

enum NativeRestartFailure {
    BeforeHandoff(String),
    AfterHandoff(String),
}

/// Replaces the OpenVPN sidecar inside the live helper process. The helper
/// keeps the TUN device, routes and DNS intact while the new sidecar performs
/// the new handshake, so traffic is blackholed instead of leaking to the
/// physical interface during a reconnect.
fn hot_restart_native_openvpn(
    sidecar: &Path,
    config: &Path,
    auth: Option<&Path>,
    stats_port: u16,
    bypass: &[String],
    dns: &[String],
    token: u64,
) -> Result<String, NativeRestartFailure> {
    let run = paths::run_dir();
    let control = run.join("ovpn-native.control");
    let ack = run.join("ovpn-native.ack");
    let ready = run.join(format!(
        "ovpn-native-{}.ready",
        bamdad_core::config::new_id()
    ));
    let restart = native_restart_path();
    if let Err(error) = add_bypasses(bypass) {
        return Err(NativeRestartFailure::BeforeHandoff(format!(
            "refresh tunnel bypasses failed: {error}"
        )));
    }
    let _ = fs::remove_file(&control);
    let _ = fs::remove_file(&ack);
    remove_native_ready_files();
    let _ = fs::remove_file(&restart);
    let args = native_sidecar_args(
        sidecar, config, auth, stats_port, &control, &ack, &ready, dns,
    );
    if let Err(error) = write_restart_argv(&restart, &args) {
        return Err(NativeRestartFailure::BeforeHandoff(error));
    }
    let deadline = Instant::now() + READY_TIMEOUT;
    loop {
        if !request_current(token) {
            return Err(NativeRestartFailure::AfterHandoff(
                "native tunnel restart was superseded".to_string(),
            ));
        }
        if !helper_running() {
            return Err(NativeRestartFailure::AfterHandoff(format!(
                "native tunnel helper exited during reconnect{}",
                log_tail()
            )));
        }
        if ready.is_file() {
            if !helper_running() {
                return Err(NativeRestartFailure::AfterHandoff(format!(
                    "native tunnel helper exited during reconnect{}",
                    log_tail()
                )));
            }
            return Ok(format!(
                "native OpenVPN tunnel kept across reconnect via helper TUN (stats 127.0.0.1:{stats_port})"
            ));
        }
        if Instant::now() >= deadline {
            return Err(NativeRestartFailure::AfterHandoff(format!(
                "native OpenVPN did not become ready{}",
                log_tail()
            )));
        }
        std::thread::sleep(Duration::from_millis(25));
    }
}

/// Starts the OpenVPN sidecar with the helper-owned TUN instead of
/// tun2socks. The sidecar writes a ready file after CONNECTED; this waits for
/// both the helper state and that file.
#[allow(clippy::too_many_arguments)]
pub fn start_native_openvpn(
    sidecar: &Path,
    config: &Path,
    auth: Option<&Path>,
    stats_port: u16,
    bypass: &[String],
    dns: &[String],
    routes: &[String],
) -> Result<String, String> {
    let token = begin_request();
    let _lifecycle = LIFECYCLE.lock().unwrap();
    if !request_current(token) {
        return Err("native tunnel start was superseded".to_string());
    }
    if !supported() {
        return Err("tunnel mode is not implemented on this platform".to_string());
    }
    if cfg!(target_os = "windows") {
        return Err("native TUN is not implemented on Windows yet".to_string());
    }
    if native_openvpn_reusable(dns, routes, bypass) {
        match hot_restart_native_openvpn(sidecar, config, auth, stats_port, bypass, dns, token) {
            Ok(message) => return Ok(message),
            Err(NativeRestartFailure::BeforeHandoff(error)) => {
                eprintln!("bamdad: native OpenVPN hot reconnect unavailable: {error}");
            }
            Err(NativeRestartFailure::AfterHandoff(error)) => {
                invalidate_live();
                let _ = fs::remove_file(native_restart_path());
                let _ = stop_locked();
                return Err(error);
            }
        }
    }
    stop_locked()?;
    if !request_current(token) {
        return Err("native tunnel start was superseded".to_string());
    }
    let helper = helper_path()?;
    if let Err(error) = fs::create_dir_all(paths::run_dir()) {
        return Err(format!("create {}: {error}", paths::run_dir().display()));
    }

    let state = state_path();
    let stop = stop_path();
    let bypass_file = bypass_path();
    let control = paths::run_dir().join("ovpn-native.control");
    let ack = paths::run_dir().join("ovpn-native.ack");
    let ready = paths::run_dir().join(format!(
        "ovpn-native-{}.ready",
        bamdad_core::config::new_id()
    ));
    let restart = native_restart_path();
    for path in [
        &state,
        &stop,
        &bypass_file,
        &control,
        &ack,
        &ready,
        &restart,
    ] {
        let _ = fs::remove_file(path);
    }
    let _ = fs::remove_file(payload_failure_path());
    remove_native_ready_files();

    let mut args: Vec<String> = vec!["up".into()];
    #[cfg(not(target_os = "macos"))]
    {
        args.push("--name".into());
        args.push("bamdad0".into());
    }
    args.extend([
        "--address".into(),
        "10.255.0.1/24".into(),
        "--mtu".into(),
        "1400".into(),
        "--state".into(),
        state.display().to_string(),
        "--stop-file".into(),
        stop.display().to_string(),
        "--parent-pid".into(),
        std::process::id().to_string(),
        "--control-file".into(),
        control.display().to_string(),
        "--control-ack".into(),
        ack.display().to_string(),
        "--restart-file".into(),
        restart.display().to_string(),
    ]);
    #[cfg(unix)]
    {
        args.push("--uid".into());
        args.push(unsafe { libc::geteuid() }.to_string());
        args.push("--gid".into());
        args.push(unsafe { libc::getegid() }.to_string());
    }
    push_route_args(&mut args, routes);
    if routes.is_empty() {
        #[cfg(target_os = "macos")]
        args.push("--default".into());
    }
    if !bypass.is_empty() {
        let mut text = String::new();
        for cidr in bypass {
            text.push_str(cidr);
            text.push('\n');
        }
        fs::write(&bypass_file, text)
            .map_err(|error| format!("write {}: {error}", bypass_file.display()))?;
        args.push("--bypass-file".into());
        args.push(bypass_file.display().to_string());
    }
    for server in dns {
        args.push("--dns".into());
        args.push(server.clone());
    }
    // OpenVPN3 expects raw utun frames (it handles the Darwin 4-byte address
    // family prefix itself). Passing the utun fd directly avoids double framing.
    #[cfg(target_os = "macos")]
    args.push("--raw-tun".into());
    args.push("--payload-failure-file".into());
    args.push(payload_failure_path().display().to_string());
    args.push("--exec".into());
    args.extend(native_sidecar_args(
        sidecar, config, auth, stats_port, &control, &ack, &ready, dns,
    ));

    let log = fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .open(log_path())
        .map_err(|error| format!("open {}: {error}", log_path().display()))?;
    let log_err = log
        .try_clone()
        .map_err(|error| format!("clone tunnel log: {error}"))?;

    let mut child = launch(&helper, &args, log, log_err)?;
    let deadline = Instant::now() + READY_TIMEOUT;
    let mut state_ready = false;
    loop {
        if !request_current(token) {
            cancel_started(&mut child, &stop);
            return Err("native tunnel start was superseded".to_string());
        }
        if !state_ready && state.is_file() {
            state_ready = true;
        }
        match child.try_wait() {
            Ok(Some(status)) => {
                // The helper stays alive for the whole session (native TUN is
                // not implemented through the Windows launcher). A clean exit
                // before ready still means the sidecar/tunnel is already gone;
                // treating status 0 as "still starting" hung Connecting for the
                // entire 180-second readiness timeout.
                return Err(format!(
                    "native tunnel helper exited before ready ({status}){}",
                    log_tail()
                ));
            }
            Ok(None) => {}
            Err(error) => return Err(format!("tunnel helper: {error}")),
        }
        if state_ready && ready.is_file() {
            if !request_current(token) {
                cancel_started(&mut child, &stop);
                return Err("native tunnel start was superseded".to_string());
            }
            *ACTIVE.lock().unwrap() = Some(child);
            *LIVE.lock().unwrap() = Some(LiveControl {
                sent: bypass
                    .iter()
                    .map(|cidr| cidr.trim())
                    .filter(|cidr| !cidr.is_empty())
                    .map(ToOwned::to_owned)
                    .collect(),
                key: native_live_key(dns, routes),
                control: control.clone(),
                ack: ack.clone(),
                native_openvpn: true,
            });
            return Ok(format!(
                "native OpenVPN tunnel up via helper TUN (stats 127.0.0.1:{stats_port})"
            ));
        }
        if Instant::now() >= deadline {
            let _ = fs::write(&stop, b"stop");
            let _ = child.kill();
            let _ = child.wait();
            return Err(format!("native OpenVPN did not become ready{}", log_tail()));
        }
        std::thread::sleep(Duration::from_millis(25));
    }
}

/// Stops the helper (which restores routing) and the sidecar.
pub fn stop() {
    let token = begin_request();
    stop_token(token);
}

/// Captures a stop request token at call time. Used by the controller's
/// background stop thread so a newer start request can invalidate it before
/// the thread acquires the lifecycle lock.
pub fn request_stop() -> u64 {
    begin_request()
}

pub fn stop_token(token: u64) {
    let _lifecycle = LIFECYCLE.lock().unwrap();
    if !request_current(token) {
        return;
    }
    if let Err(error) = stop_locked() {
        eprintln!("bamdad: {error}");
    }
}

fn cancel_started(child: &mut Child, stop: &Path) {
    let _ = fs::write(stop, b"stop");
    let _ = child.kill();
    let _ = child.wait();
}

fn recover_stale_state(state: &Path) -> Result<(), String> {
    let helper = helper_path()?;
    let log = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(log_path())
        .map_err(|error| format!("open {}: {error}", log_path().display()))?;
    let log_err = log
        .try_clone()
        .map_err(|error| format!("clone tunnel log: {error}"))?;
    let args = vec![
        "down".to_string(),
        "--state".to_string(),
        state.display().to_string(),
    ];
    let mut child = launch(&helper, &args, log, log_err)?;
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        if !state.is_file() {
            break;
        }
        if let Some(result) = match child.try_wait() {
            Ok(Some(status)) => Some(Ok(status)),
            Ok(None) => None,
            Err(error) => Some(Err(error)),
        } {
            // On Windows the launch command only starts the elevated helper
            // and exits successfully; keep waiting for the state file to be
            // removed by the helper instead of treating the launcher exit as
            // recovery completion.
            let launcher_handoff =
                cfg!(target_os = "windows") && result.as_ref().is_ok_and(|status| status.success());
            if !launcher_handoff {
                break;
            }
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            return Err(format!(
                "stale tunnel state {} could not be recovered{}",
                state.display(),
                log_tail()
            ));
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    if state.is_file() {
        let _ = child.kill();
        let _ = child.wait();
        return Err(format!(
            "stale tunnel state {} could not be recovered{}",
            state.display(),
            log_tail()
        ));
    }
    // Let the recovery helper finish exiting without ever killing it in the
    // middle of a route/DNS restore.
    let exit_deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < exit_deadline {
        match child.try_wait() {
            Ok(Some(_)) | Err(_) => break,
            Ok(None) => std::thread::sleep(Duration::from_millis(25)),
        }
    }
    Ok(())
}

fn stop_locked() -> Result<(), String> {
    *LIVE.lock().unwrap() = None;
    let stop = stop_path();
    let state = state_path();
    fs::create_dir_all(paths::run_dir())
        .map_err(|error| format!("create {}: {error}", paths::run_dir().display()))?;
    // The stop file works across the privilege boundary and for a helper
    // started by an earlier app process. Never remove it before the helper has
    // observed it and restored routing/DNS.
    let _ = fs::write(&stop, b"stop");

    let mut timed_out = false;
    let child = ACTIVE.lock().unwrap().take();
    if let Some(mut child) = child {
        let deadline = Instant::now() + STOP_TIMEOUT;
        loop {
            match child.try_wait() {
                Ok(Some(_)) | Err(_) => break,
                Ok(None) if Instant::now() >= deadline => {
                    timed_out = true;
                    let _ = child.kill();
                    let _ = child.wait();
                    break;
                }
                Ok(None) => std::thread::sleep(Duration::from_millis(25)),
            }
        }
    }

    // The state file is removed only after routes and DNS are restored.
    let deadline = Instant::now() + Duration::from_secs(5);
    while state.is_file() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(25));
    }
    if state.is_file() {
        // The app process may have crashed earlier, or the helper died before
        // restoring. Recover through the helper's down path and only remove
        // the state file once that succeeds.
        recover_stale_state(&state).map_err(|error| {
            format!(
                "desktop tunnel helper did not finish restoring routing/DNS: {error}; recovery state retained"
            )
        })?;
    } else if timed_out {
        return Err("desktop tunnel helper timed out while restoring routing/DNS".to_string());
    }
    if state.is_file() {
        return Err(
            "desktop tunnel helper did not finish restoring routing/DNS; recovery state retained"
                .to_string(),
        );
    }
    // The helper restored cleanly and removed its state file. Remove the
    // remaining control/stop markers now; while it is alive they must stay.
    let _ = fs::remove_file(&stop);
    let _ = fs::remove_file(bypass_path());
    let _ = fs::remove_file(control_path());
    let _ = fs::remove_file(control_ack_path());
    let _ = fs::remove_file(error_path());
    let _ = fs::remove_file(payload_failure_path());
    let run = paths::run_dir();
    let _ = fs::remove_file(run.join("ovpn-native.control"));
    let _ = fs::remove_file(run.join("ovpn-native.ack"));
    let _ = fs::remove_file(native_restart_path());
    remove_native_ready_files();
    Ok(())
}

fn log_tail() -> String {
    let text = fs::read_to_string(log_path()).unwrap_or_default();
    let text = text.trim();
    if text.is_empty() {
        return String::new();
    }
    let tail: String = text.chars().rev().take(300).collect::<String>();
    let tail: String = tail.chars().rev().collect();
    format!(" (last output: {})", tail.replace('\n', " · "))
}

#[cfg(target_os = "linux")]
fn launch(
    helper: &Path,
    args: &[String],
    stdout: fs::File,
    stderr: fs::File,
) -> Result<Child, String> {
    let direct = std::env::var("BAMDAD_TUN_NO_POLKIT").is_ok() || unsafe { libc::geteuid() } == 0;
    let mut command = if direct {
        Command::new(helper)
    } else {
        let mut command = Command::new("pkexec");
        command.arg(helper);
        command
    };
    command
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::from(stdout))
        .stderr(Stdio::from(stderr))
        .spawn()
        .map_err(|error| format!("start {}: {error}", helper.display()))
}

#[cfg(target_os = "macos")]
fn launch(
    helper: &Path,
    args: &[String],
    stdout: fs::File,
    stderr: fs::File,
) -> Result<Child, String> {
    let command_line = shell_join(helper, args);
    // The helper stays alive for the whole session, so the default AppleScript
    // timeout (two minutes) must not tear it down mid-connection.
    let script = format!(
        "with timeout of 86400 seconds\n\
         do shell script {} with administrator privileges\n\
         end timeout",
        applescript_literal(&command_line)
    );
    Command::new("osascript")
        .args(["-e", &script])
        .stdin(Stdio::null())
        .stdout(Stdio::from(stdout))
        .stderr(Stdio::from(stderr))
        .spawn()
        .map_err(|error| format!("start osascript: {error}"))
}

#[cfg(target_os = "windows")]
fn launch(
    helper: &Path,
    args: &[String],
    stdout: fs::File,
    stderr: fs::File,
) -> Result<Child, String> {
    let arguments = args
        .iter()
        .map(|arg| quote_windows_arg(arg))
        .collect::<Vec<_>>()
        .join(" ");
    let script = format!(
        "$ErrorActionPreference='Stop'; Start-Process -FilePath {} -ArgumentList {} -Verb RunAs -WindowStyle Hidden",
        powershell_literal(&helper.display().to_string()),
        powershell_literal(&arguments)
    );
    let mut command = Command::new("powershell");
    bamdad_core::process::hide_console(&mut command);
    command
        .args(["-NoProfile", "-NonInteractive", "-Command", &script])
        .stdin(Stdio::null())
        .stdout(Stdio::from(stdout))
        .stderr(Stdio::from(stderr))
        .spawn()
        .map_err(|error| format!("start powershell: {error}"))
}

/// Single-quotes an argument for `/bin/sh`.
#[cfg(target_os = "macos")]
fn shell_join(program: &Path, args: &[String]) -> String {
    fn quote(value: &str) -> String {
        format!("'{}'", value.replace('\'', "'\\''"))
    }
    let mut out = quote(&program.display().to_string());
    for arg in args {
        out.push(' ');
        out.push_str(&quote(arg));
    }
    out
}

/// Escapes a shell command line for an AppleScript string literal.
#[cfg(target_os = "macos")]
fn applescript_literal(value: &str) -> String {
    let mut out = String::with_capacity(value.len() + 2);
    out.push('"');
    for ch in value.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            other => out.push(other),
        }
    }
    out.push('"');
    out
}

#[cfg(target_os = "windows")]
fn powershell_literal(value: &str) -> String {
    format!("'{}'", value.replace('\'', "''"))
}

/// Quotes one argument using the CommandLineToArgvW rules so paths with
/// spaces survive `Start-Process -ArgumentList`.
#[cfg(target_os = "windows")]
fn quote_windows_arg(arg: &str) -> String {
    if !arg.is_empty() && !arg.chars().any(|ch| ch == ' ' || ch == '\t' || ch == '"') {
        return arg.to_string();
    }
    let mut out = String::from("\"");
    let mut backslashes = 0;
    for ch in arg.chars() {
        match ch {
            '\\' => backslashes += 1,
            '"' => {
                out.extend(std::iter::repeat_n('\\', backslashes * 2 + 1));
                out.push('"');
                backslashes = 0;
            }
            other => {
                out.extend(std::iter::repeat_n('\\', backslashes));
                out.push(other);
                backslashes = 0;
            }
        }
    }
    out.extend(std::iter::repeat_n('\\', backslashes * 2));
    out.push('"');
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sidecar_uses_long_pflag_names() {
        let args = sidecar_args(1080);
        assert!(args.iter().any(|arg| arg == "--device"));
        assert!(args.iter().any(|arg| arg == "--proxy"));
        assert!(!args.iter().any(|arg| arg == "-device" || arg == "-proxy"));
    }

    #[test]
    fn route_args_separate_ipv4_and_ipv6_split_routes() {
        let mut args = Vec::new();
        push_route_args(
            &mut args,
            &["198.51.100.0/24".to_string(), "2001:db8::/32".to_string()],
        );
        assert_eq!(
            args,
            vec!["--route", "198.51.100.0/24", "--route6", "2001:db8::/32"]
        );
    }

    #[test]
    fn proxy_reuse_key_includes_relay_dns() {
        let dns = vec!["1.1.1.1".to_string(), "8.8.8.8".to_string()];
        assert_eq!(
            live_key(1080, &dns, &[], &["9.9.9.9".into()]),
            live_key(1080, &dns, &[], &["9.9.9.9".into(), "9.9.9.9".into()])
        );
        assert_ne!(
            live_key(1080, &dns, &[], &["9.9.9.9".into()]),
            live_key(1080, &dns, &[], &["1.1.1.1".into()])
        );
        assert_eq!(
            live_key(1080, &dns, &[], &[]),
            live_key(1080, &dns, &[], &dns)
        );
    }

    #[test]
    fn native_reuse_key_ignores_order_duplicates_and_stats_port() {
        assert_eq!(
            native_live_key(
                &["8.8.8.8".into(), "1.1.1.1".into(), "8.8.8.8".into()],
                &["2001:db8::/32".into(), "198.51.100.0/24".into()]
            ),
            native_live_key(
                &["1.1.1.1".into(), "8.8.8.8".into()],
                &["198.51.100.0/24".into(), "2001:db8::/32".into()]
            )
        );
        assert_ne!(
            native_live_key(&["1.1.1.1".into()], &[]),
            native_live_key(&["1.1.1.1".into()], &["10.0.0.0/8".into()])
        );
    }

    #[test]
    fn native_bypass_reuse_requires_sent_subset_of_desired() {
        let sent = bypass_set(&["203.0.113.9/32".into(), "198.51.100.7/32".into()]);
        assert!(bypass_within(
            &sent,
            &bypass_set(&[
                "203.0.113.9/32".into(),
                "198.51.100.7/32".into(),
                "192.0.2.0/24".into()
            ])
        ));
        assert!(!bypass_within(
            &sent,
            &bypass_set(&["203.0.113.9/32".into()])
        ));
    }

    #[test]
    fn restart_argv_round_trips_one_argument_per_line() {
        let argv = vec![
            "/usr/bin/bamdad-ovpn".to_string(),
            "--config".to_string(),
            "/tmp/a b.ovpn".to_string(),
        ];
        let encoded = encode_restart_argv(&argv).unwrap();
        assert_eq!(
            encoded.lines().collect::<Vec<_>>(),
            vec!["/usr/bin/bamdad-ovpn", "--config", "/tmp/a b.ovpn"]
        );
        assert!(encode_restart_argv(&[String::new()]).is_err());
        assert!(encode_restart_argv(&["bad\narg".to_string()]).is_err());
    }

    #[test]
    fn bypass_lists_endpoint_addresses() {
        let ipv4 = bypass_for("203.0.113.9", 51820);
        assert_eq!(ipv4, vec!["203.0.113.9/32".to_string()]);

        let ipv6 = bypass_for("2001:db8::7", 51820);
        assert_eq!(ipv6, vec!["2001:db8::7/128".to_string()]);
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn windows_argument_quoting() {
        assert_eq!(quote_windows_arg("plain"), "plain");
        assert_eq!(quote_windows_arg("two words"), "\"two words\"");
        assert_eq!(quote_windows_arg("a\"b"), "\"a\\\"b\"");
        assert_eq!(
            quote_windows_arg(r"C:\path with space\"),
            "\"C:\\path with space\\\\\""
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn apple_script_literal_escapes_quotes() {
        assert_eq!(applescript_literal("a\"b"), "\"a\\\"b\"");
        assert_eq!(applescript_literal("a\\b"), "\"a\\\\b\"");
    }
}
