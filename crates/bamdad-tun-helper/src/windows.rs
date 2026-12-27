//! Windows half of the privileged desktop helper.
//!
//! On Windows the sidecar creates the device itself: xjasonlyu/tun2socks uses
//! Wintun (`golang.zx2c4.com/wireguard/tun`) and, given `--device tun://<name>`,
//! creates an adapter with that name. This helper therefore starts the payload,
//! waits for the adapter to appear, then configures the address, MTU, routes
//! and DNS with `netsh`, and undoes all of that on the way down. Windows keeps
//! DNS per interface, so removing the adapter removes its resolver config.
//!
//! Everything here runs elevated (Windows requires administrator rights to
//! create a Wintun adapter and change routes).

use std::collections::HashSet;
use std::fs;
use std::io::Write;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

static STOP: AtomicBool = AtomicBool::new(false);
static CHILD_JOB: std::sync::Mutex<Option<usize>> = std::sync::Mutex::new(None);

pub fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let error_file = args
        .windows(2)
        .find(|pair| pair[0] == "--error-file")
        .map(|pair| PathBuf::from(&pair[1]));
    let code = match run(args) {
        Ok(()) => 0,
        Err(error) => {
            if let Some(path) = error_file {
                let _ = fs::write(path, &error);
            }
            eprintln!("bamdad-tun-helper: {error}");
            1
        }
    };
    std::process::exit(code);
}

fn run(args: Vec<String>) -> Result<(), String> {
    let mut args = args.into_iter();
    let command = args.next().ok_or_else(usage)?;
    let options = Options::parse(args.collect())?;
    match command.as_str() {
        "up" => up(options),
        "down" => down(options),
        "help" | "--help" | "-h" => {
            println!("{}", usage());
            Ok(())
        }
        other => Err(format!("unknown command '{other}'\n{}", usage())),
    }
}

fn usage() -> String {
    "usage: bamdad-tun-helper up --name IFACE --address ADDR/PREFIX [--mtu N] \\
        [--address6 ADDR/PREFIX] [--no-ipv6] \\
        (--route CIDR | --default --bypass IP)... [--route6 CIDR]... [--dns ADDR]... \\
        [--state FILE] [--stop-file FILE] [--parent-pid PID] \\
        [--exec PROGRAM [ARGS...]]
   bamdad-tun-helper down --state FILE"
        .to_string()
}

#[derive(Debug, Default)]
struct Options {
    name: String,
    address: String,
    address6: Option<String>,
    mtu: u16,
    routes: Vec<String>,
    routes6: Vec<String>,
    default: bool,
    bypass: Vec<String>,
    dns: Vec<String>,
    state: Option<PathBuf>,
    stop_file: Option<PathBuf>,
    parent_pid: Option<u32>,
    control_file: Option<PathBuf>,
    control_ack: Option<PathBuf>,
    dns_relay_port: Option<u16>,
    relay_dns: Vec<String>,
    payload_failure_file: Option<PathBuf>,
    exec: Vec<String>,
}

impl Options {
    fn parse(args: Vec<String>) -> Result<Self, String> {
        let mut options = Options {
            mtu: 1400,
            address6: Some("fd00::1/64".to_string()),
            ..Default::default()
        };
        let mut rest = args.into_iter();
        while let Some(arg) = rest.next() {
            let mut value = || {
                rest.next()
                    .ok_or_else(|| format!("missing value for {arg}"))
            };
            match arg.as_str() {
                "--name" => options.name = value()?,
                "--address" => options.address = value()?,
                "--address6" => options.address6 = Some(value()?),
                "--no-ipv6" => options.address6 = None,
                "--mtu" => options.mtu = value()?.parse().map_err(|_| "bad --mtu")?,
                "--route" => {
                    let route = value()?;
                    if route.contains(':') {
                        options.routes6.push(route);
                    } else {
                        options.routes.push(route);
                    }
                }
                "--route6" => options.routes6.push(value()?),
                "--default" => options.default = true,
                "--bypass" => options.bypass.push(value()?),
                "--bypass-file" => read_bypass_file(&value()?, &mut options.bypass)?,
                "--dns" => options.dns.push(value()?),
                "--state" => options.state = Some(PathBuf::from(value()?)),
                "--stop-file" => options.stop_file = Some(PathBuf::from(value()?)),
                "--parent-pid" => {
                    options.parent_pid = Some(value()?.parse().map_err(|_| "bad --parent-pid")?)
                }
                "--control-file" => options.control_file = Some(PathBuf::from(value()?)),
                "--control-ack" => options.control_ack = Some(PathBuf::from(value()?)),
                "--dns-relay-port" => {
                    options.dns_relay_port =
                        Some(value()?.parse().map_err(|_| "bad --dns-relay-port")?)
                }
                "--relay-dns" => options.relay_dns.push(value()?),
                "--payload-failure-file" => {
                    options.payload_failure_file = Some(PathBuf::from(value()?))
                }
                "--error-file" => {
                    let _ = value()?;
                }
                "--exec" => {
                    options.exec = rest.collect();
                    break;
                }
                other => return Err(format!("unknown option '{other}'")),
            }
        }
        Ok(options)
    }
}

fn read_bypass_file(path: &str, bypass: &mut Vec<String>) -> Result<(), String> {
    let text = std::fs::read_to_string(path)
        .map_err(|error| format!("read bypass file {path}: {error}"))?;
    bypass.extend(
        text.lines()
            .map(str::trim)
            .filter(|line| !line.is_empty() && !line.starts_with('#'))
            .map(ToOwned::to_owned),
    );
    Ok(())
}

fn append_state_line(path: &std::path::Path, line: &str) {
    let text = fs::read_to_string(path).unwrap_or_default();
    if text.lines().any(|existing| existing == line) {
        return;
    }
    if let Ok(mut file) = fs::OpenOptions::new().append(true).open(path) {
        let _ = writeln!(file, "{line}");
    }
}

fn bind_child_to_job(child: &Child) -> Result<(), String> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
    use windows_sys::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JobObjectExtendedLimitInformation,
        SetInformationJobObject, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
        JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    };
    unsafe {
        let job = CreateJobObjectW(std::ptr::null(), std::ptr::null());
        if job.is_null() {
            return Err(format!(
                "CreateJobObjectW: {}",
                std::io::Error::last_os_error()
            ));
        }
        let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
        info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        if SetInformationJobObject(
            job,
            JobObjectExtendedLimitInformation,
            &info as *const _ as *const _,
            std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
        ) == 0
        {
            let error = std::io::Error::last_os_error();
            CloseHandle(job);
            return Err(format!("SetInformationJobObject: {error}"));
        }
        let handle = child.as_raw_handle() as HANDLE;
        if AssignProcessToJobObject(job, handle) == 0 {
            let error = std::io::Error::last_os_error();
            CloseHandle(job);
            return Err(format!("AssignProcessToJobObject: {error}"));
        }
        if let Ok(mut slot) = CHILD_JOB.lock() {
            *slot = Some(job as usize);
        }
        Ok(())
    }
}

fn up(options: Options) -> Result<(), String> {
    if options.name.is_empty() || options.address.is_empty() {
        return Err("--name and --address are required".to_string());
    }
    if !options.default && options.routes.is_empty() && options.routes6.is_empty() {
        return Err("give at least one --route, --route6 or --default".to_string());
    }
    if !elevated() {
        return Err("must run as administrator".to_string());
    }

    let mut child = if options.exec.is_empty() {
        None
    } else {
        let child = spawn_payload(&options.exec)?;
        // If this helper crashes, Windows closes the job handle and kills the
        // sidecar too instead of leaving an orphaned Wintun adapter alive.
        if let Err(error) = bind_child_to_job(&child) {
            eprintln!("bamdad-tun-helper: crash containment unavailable: {error}");
        }
        Some(child)
    };
    let mut added: Vec<String> = Vec::new();
    let mut split_sources: Vec<String> = Vec::new();
    let mut relay: Option<crate::dns_relay::DnsRelay> = None;

    let setup = (|| -> Result<(), String> {
        // The sidecar creates the adapter; wait for it before configuring. A fresh
        // runner may spend close to a minute installing the Wintun driver before
        // the adapter shows up in the network stack.
        if !wait_for_adapter(&options.name, Duration::from_secs(120)) {
            // Dump while the sidecar is still alive: killing it removes the
            // Wintun adapter and hides the actual name/visibility problem.
            dump_adapter_state();
            if let Some(child) = child.as_mut() {
                let status = child.try_wait().ok().flatten();
                return Err(format!(
                    "adapter {} never appeared (sidecar status: {status:?})",
                    options.name
                ));
            }
            return Err(format!("adapter {} never appeared", options.name));
        }

        let (address, prefix) = options
            .address
            .split_once('/')
            .ok_or_else(|| "--address needs a prefix, e.g. 10.255.0.1/24".to_string())?;
        netsh(&[
            "interface",
            "ipv4",
            "set",
            "address",
            &format!("name={}", options.name),
            "static",
            address,
            &netmask(prefix.parse().map_err(|_| "bad prefix")?),
        ])?;
        netsh(&[
            "interface",
            "ipv4",
            "set",
            "subinterface",
            &options.name,
            &format!("mtu={}", options.mtu),
            "store=active",
        ])?;

        if options.default {
            for route in &options.routes {
                add_route(route, &options.name)?;
                added.push(route.clone());
            }
            for route in &options.routes6 {
                add_route(route, &options.name)?;
                added.push(route.clone());
            }
        } else {
            split_sources.extend(options.routes.iter().cloned());
            split_sources.extend(options.routes6.iter().cloned());
            for cidr in crate::cidr::subtract_routes(&options.routes, &options.bypass)? {
                add_route(&cidr, &options.name)?;
                added.push(cidr);
            }
            // IPv6 split routes are installed after the adapter gets its IPv6
            // address in the block below; adding them here too duplicated them.
        }
        let gateway4 = if options.default {
            default_gateway()
        } else {
            None
        };
        let gateway6 = if options.default {
            default_gateway6()
        } else {
            None
        };
        if options.default {
            for half in ["0.0.0.0/1", "128.0.0.0/1"] {
                add_route(half, &options.name)?;
                added.push(half.to_string());
            }
            let bypass4: Vec<&String> = options.bypass.iter().filter(|b| !is_ipv6(b)).collect();
            if !bypass4.is_empty() {
                let (alias, gateway) = gateway4.as_ref().ok_or_else(|| {
                    "could not determine the physical IPv4 gateway for bypass routes".to_string()
                })?;
                add_bypass_routes(&bypass4, "ipv4", alias, gateway, &mut added)?;
            }
        }

        // Full tunnels capture IPv6 with ::/1 + 8000::/1, leaving the real v6
        // default untouched. Split tunnels only take --route and --route6.
        if (!options.routes6.is_empty() || options.default) && options.address6.is_some() {
            let address6 = options.address6.as_deref().unwrap_or("fd00::1/64");
            let address = address6.split('/').next().unwrap_or(address6);
            let prefix = address6.split('/').nth(1).unwrap_or("64");
            let script = format!(
                "New-NetIPAddress -InterfaceAlias '{}' -IPAddress '{}' \
                 -PrefixLength {} -AddressFamily IPv6 -ErrorAction Stop | Out-Null",
                options.name, address, prefix
            );
            let assigned = powershell(&script);
            if let Err(error) = &assigned {
                eprintln!("bamdad-tun-helper: could not assign IPv6 address {address6}: {error}");
                if !options.routes6.is_empty() || gateway6.is_some() {
                    return Err(format!(
                        "could not configure IPv6 address {address6} for the requested IPv6 routes"
                    ));
                }
            } else {
                if options.default {
                    for half in ["::/1", "8000::/1"] {
                        add_route(half, &options.name)?;
                        added.push(half.to_string());
                    }
                    let bypass6: Vec<&String> =
                        options.bypass.iter().filter(|b| is_ipv6(b)).collect();
                    if !bypass6.is_empty() {
                        let (alias, gateway) = gateway6.as_ref().ok_or_else(|| {
                            "could not determine the physical IPv6 gateway for bypass routes"
                                .to_string()
                        })?;
                        add_bypass_routes(&bypass6, "ipv6", alias, gateway, &mut added)?;
                    }
                } else {
                    for cidr in crate::cidr::subtract_routes(&options.routes6, &options.bypass)? {
                        add_route(&cidr, &options.name)?;
                        added.push(cidr);
                    }
                }
            }
        } else if !options.routes6.is_empty() {
            return Err("IPv6 split routes requested while IPv6 is disabled".to_string());
        }

        // Split tunnelling leaves DNS alone, matching the Linux/macOS helpers.
        if options.default && !options.dns.is_empty() {
            let mut v4_index = 0u32;
            let mut v6_index = 0u32;
            for server in &options.dns {
                let ipv6 = is_ipv6(server);
                let index = if ipv6 {
                    v6_index += 1;
                    v6_index
                } else {
                    v4_index += 1;
                    v4_index
                };
                let family = if ipv6 { "ipv6" } else { "ipv4" };
                if index == 1 {
                    netsh(&[
                        "interface",
                        family,
                        "set",
                        "dnsservers",
                        &format!("name={}", options.name),
                        "static",
                        server,
                        "primary",
                    ])?;
                } else {
                    netsh(&[
                        "interface",
                        family,
                        "add",
                        "dnsservers",
                        &format!("name={}", options.name),
                        server,
                        &format!("index={index}"),
                    ])?;
                }
            }
        }

        if let Some(port) = options.dns_relay_port {
            let binding = crate::dns_relay::RelayBinding {
                index4: default_interface_index(false),
                index6: default_interface_index(true),
                ..Default::default()
            };
            let upstreams = if options.relay_dns.is_empty() {
                options.dns.as_slice()
            } else {
                options.relay_dns.as_slice()
            };
            relay = Some(crate::dns_relay::start(port, upstreams, binding)?);
        }

        if let Some(path) = &options.state {
            let mut text = format!("device={}\npid={}\n", options.name, std::process::id());
            if let Some(stop) = &options.stop_file {
                text.push_str(&format!("stop={}\n", stop.display()));
            }
            if let Some(child) = &child {
                text.push_str(&format!("child={}\n", child.id()));
            }
            for entry in &added {
                text.push_str(&format!("route={entry}\n"));
            }
            fs::write(path, text).map_err(|error| format!("state file: {error}"))?;
        }
        Ok(())
    })();

    if let Err(error) = setup {
        drop(relay.take());
        remove_routes(&added, &options.name);
        if let Some(mut child) = child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
        if let Some(path) = &options.state {
            let _ = fs::remove_file(path);
        }
        return Err(error);
    }

    println!("ready {}", options.name);
    let _ = std::io::stdout().flush();

    install_ctrl_handler();
    let mut applied_control = String::new();
    let gateway4 = if options.default {
        default_gateway()
    } else {
        None
    };
    let gateway6 = if options.default {
        default_gateway6()
    } else {
        None
    };

    while !STOP.load(Ordering::SeqCst) {
        if let Err(error) = apply_control(
            &options,
            gateway4.as_ref(),
            gateway6.as_ref(),
            &split_sources,
            &mut added,
            &mut applied_control,
        ) {
            eprintln!("bamdad-tun-helper: control: {error}");
        }
        if options.stop_file.as_ref().is_some_and(|path| path.exists()) {
            eprintln!("bamdad-tun-helper: stop file appeared, stopping");
            break;
        }
        let mut payload_exited = None;
        if let Some(running) = child.as_mut() {
            if let Ok(Some(status)) = running.try_wait() {
                payload_exited = Some(status);
            }
        }
        if let Some(status) = payload_exited {
            child = None;
            eprintln!(
                "bamdad-tun-helper: payload exited while holding tunnel ({status}); restarting"
            );
            if let Some(path) = &options.payload_failure_file {
                let _ = fs::write(path, format!("payload exited ({status})\n"));
            }
        }
        if child.is_none() && !options.exec.is_empty() {
            match spawn_payload(&options.exec) {
                Ok(spawned) => {
                    if let Err(error) = bind_child_to_job(&spawned) {
                        eprintln!("bamdad-tun-helper: crash containment unavailable: {error}");
                    }
                    eprintln!("bamdad-tun-helper: payload restarted");
                    child = Some(spawned);
                }
                Err(error) => {
                    eprintln!("bamdad-tun-helper: payload restart failed: {error}");
                    if let Some(path) = &options.payload_failure_file {
                        let _ = fs::write(path, format!("payload restart failed: {error}\n"));
                    }
                    std::thread::sleep(Duration::from_millis(500));
                }
            }
        }
        if let Some(pid) = options.parent_pid {
            if !process_alive(pid) {
                eprintln!("bamdad-tun-helper: parent {pid} is gone, stopping");
                break;
            }
        }
        std::thread::sleep(Duration::from_millis(100));
    }

    drop(relay.take());
    if let Some(mut child) = child {
        let _ = child.kill();
        let _ = child.wait();
    }

    remove_routes(&added, &options.name);
    if let Some(path) = &options.stop_file {
        let _ = fs::remove_file(path);
    }
    if let Some(path) = &options.state {
        let _ = fs::remove_file(path);
    }
    println!("stopped");
    Ok(())
}

fn apply_control(
    options: &Options,
    gateway4: Option<&(String, String)>,
    gateway6: Option<&(String, String)>,
    split_sources: &[String],
    added: &mut Vec<String>,
    last: &mut String,
) -> Result<(), String> {
    let Some(path) = &options.control_file else {
        return Ok(());
    };
    let text = match fs::read_to_string(path) {
        Ok(text) => text,
        Err(_) => return Ok(()),
    };
    if text.trim().is_empty() {
        return Ok(());
    }
    if text == *last {
        if let Some(ack) = &options.control_ack {
            fs::write(ack, b"ok\n").map_err(|error| format!("write ack: {error}"))?;
        }
        return Ok(());
    }
    if !options.default {
        let mut bypass = options.bypass.clone();
        for line in text.lines() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            if let Some((command, argument)) = line.split_once(char::is_whitespace) {
                if command == "bypass" {
                    let cidr = argument.split_whitespace().next().unwrap_or("");
                    if !cidr.is_empty() && !bypass.iter().any(|entry| entry == cidr) {
                        bypass.push(cidr.to_string());
                    }
                }
            }
        }
        let desired = crate::cidr::subtract_routes(split_sources, &bypass)?;
        for old in added.clone() {
            if !desired.contains(&old) {
                let _ = remove_route(&old, &options.name);
            }
        }
        for cidr in &desired {
            if !added.contains(cidr) {
                add_route(cidr, &options.name)?;
                added.push(cidr.clone());
            }
        }
        added.retain(|route| desired.contains(route));
        if let Some(state) = &options.state {
            crate::state::replace_lines(state, "route", &desired);
        }
    }
    let mut existing4: Option<HashSet<String>> = None;
    let mut existing6: Option<HashSet<String>> = None;
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((command, argument)) = line.split_once(char::is_whitespace) else {
            return Err(format!("bad control line: {line}"));
        };
        let first = argument.split_whitespace().next().unwrap_or("");
        match command {
            "replace-addr" => {
                let Some((address, prefix)) = first.split_once('/') else {
                    return Err(format!("bad address: {first}"));
                };
                netsh(&[
                    "interface",
                    "ipv4",
                    "set",
                    "address",
                    &format!("name={}", options.name),
                    "static",
                    address,
                    &netmask(prefix.parse().map_err(|_| "bad prefix")?),
                ])?;
            }
            "mtu" => {
                let _ = netsh(&[
                    "interface",
                    "ipv4",
                    "set",
                    "subinterface",
                    &options.name,
                    &format!("mtu={first}"),
                    "store=active",
                ]);
            }
            "route" => {
                // Configured split routes or the full-tunnel default plus
                // physical bypass routes already define capture. Server-pushed
                // routes must not widen a split tunnel or replace a bypass.
            }
            "bypass" => {
                if !options.default {
                    continue;
                }
                let cidr = first;
                if cidr.is_empty()
                    || added
                        .iter()
                        .any(|entry| entry == cidr || entry.starts_with(&format!("bypass:{cidr}|")))
                {
                    continue;
                }
                let ipv6 = is_ipv6(cidr);
                let key = crate::cidr::prefix_key(cidr);
                let cache = if ipv6 { &mut existing6 } else { &mut existing4 };
                if let Some(key) = &key {
                    let existing = cache.get_or_insert_with(|| existing_route_prefixes(ipv6));
                    if existing.contains(key) {
                        continue;
                    }
                }
                let Some((alias, gateway)) = (if ipv6 { gateway6 } else { gateway4 }) else {
                    return Err(format!("no physical gateway for bypass {cidr}"));
                };
                let family = if ipv6 { "ipv6" } else { "ipv4" };
                netsh(&[
                    "interface",
                    family,
                    "add",
                    "route",
                    cidr,
                    alias,
                    gateway,
                    "store=active",
                ])?;
                if let (Some(cache), Some(key)) = (cache.as_mut(), key) {
                    cache.insert(key);
                }
                let entry = format!("bypass:{cidr}|{alias}|{gateway}");
                added.push(entry.clone());
                if let Some(state) = &options.state {
                    append_state_line(state, &format!("route={entry}"));
                }
            }
            "dns" => {}
            other => return Err(format!("unknown control command: {other}")),
        }
    }
    *last = text;
    if let Some(ack) = &options.control_ack {
        fs::write(ack, b"ok\n").map_err(|error| format!("write ack: {error}"))?;
    }
    Ok(())
}

fn down(options: Options) -> Result<(), String> {
    let path = options
        .state
        .ok_or_else(|| "down needs --state FILE".to_string())?;
    let text = fs::read_to_string(&path).map_err(|error| format!("{error}"))?;
    let mut device = String::new();
    let mut helper_pid = None;
    let mut child_pid = None;
    let mut stop = None;
    let mut routes = Vec::new();
    for line in text.lines() {
        if let Some(value) = line.strip_prefix("device=") {
            device = value.to_string();
        } else if let Some(value) = line.strip_prefix("pid=") {
            helper_pid = value.parse::<u32>().ok();
        } else if let Some(value) = line.strip_prefix("child=") {
            child_pid = value.parse::<u32>().ok();
        } else if let Some(value) = line.strip_prefix("stop=") {
            stop = Some(PathBuf::from(value));
        } else if let Some(value) = line.strip_prefix("route=") {
            routes.push(value.to_string());
        }
    }

    // Ask a live helper to tear the child down itself; force-killing it first
    // would orphan the sidecar and leave the Wintun adapter behind.
    if let Some(stop) = &stop {
        let _ = fs::write(stop, b"stop");
    }
    if let Some(pid) = helper_pid {
        let deadline = Instant::now() + Duration::from_secs(6);
        while process_alive(pid) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(100));
        }
        if process_alive(pid) && pid != std::process::id() {
            taskkill(pid);
        }
    }
    if let Some(pid) = child_pid {
        if process_alive(pid) {
            taskkill(pid);
        }
    }
    remove_routes(&routes, &device);
    let _ = fs::remove_file(&path);
    println!("stopped");
    Ok(())
}

fn taskkill(pid: u32) {
    let _ = Command::new("taskkill")
        .args(["/F", "/PID", &pid.to_string()])
        .output();
}

fn is_ipv6(value: &str) -> bool {
    value.contains(':')
}

fn add_route(cidr: &str, device: &str) -> Result<(), String> {
    let family = if is_ipv6(cidr) { "ipv6" } else { "ipv4" };
    netsh(&[
        "interface",
        family,
        "add",
        "route",
        cidr,
        device,
        "store=active",
    ])
    .map(|_| ())
}

fn remove_route(entry: &str, device: &str) -> Result<(), String> {
    if let Some(rest) = entry.strip_prefix("bypass:") {
        let (target, alias, gateway) = if let Some((target, rest)) = rest.split_once('|') {
            let (alias, gateway) = rest.split_once('|').unwrap_or((rest, ""));
            (target, alias, gateway)
        } else {
            let mut parts = rest.splitn(3, ':');
            (
                parts.next().unwrap_or_default(),
                parts.next().unwrap_or_default(),
                parts.next().unwrap_or_default(),
            )
        };
        let family = if is_ipv6(target) { "ipv6" } else { "ipv4" };
        return netsh(&[
            "interface",
            family,
            "delete",
            "route",
            target,
            alias,
            gateway,
            "store=active",
        ])
        .map(|_| ());
    }
    let family = if is_ipv6(entry) { "ipv6" } else { "ipv4" };
    netsh(&[
        "interface",
        family,
        "delete",
        "route",
        entry,
        device,
        "store=active",
    ])
    .map(|_| ())
}

fn default_gateway() -> Option<(String, String)> {
    let output = Command::new("powershell")
        .args([
            "-NoProfile",
            "-Command",
            "(Get-NetRoute -DestinationPrefix '0.0.0.0/0' -ErrorAction SilentlyContinue | Sort-Object { $_.RouteMetric + $_.InterfaceMetric } | Select-Object -First 1 | ForEach-Object { \"$($_.InterfaceAlias)|$($_.NextHop)\" })",
        ])
        .output()
        .ok()?;
    let text = String::from_utf8_lossy(&output.stdout);
    let line = text.trim();
    let (alias, gateway) = line.split_once('|')?;
    Some((alias.trim().to_string(), gateway.trim().to_string()))
}

fn default_gateway6() -> Option<(String, String)> {
    let output = Command::new("powershell")
        .args([
            "-NoProfile",
            "-Command",
            "(Get-NetRoute -DestinationPrefix '::/0' -ErrorAction SilentlyContinue | Sort-Object { $_.RouteMetric + $_.InterfaceMetric } | Select-Object -First 1 | ForEach-Object { \"$($_.InterfaceAlias)|$($_.NextHop)\" })",
        ])
        .output()
        .ok()?;
    let text = String::from_utf8_lossy(&output.stdout);
    let line = text.trim();
    let (alias, gateway) = line.split_once('|')?;
    Some((alias.trim().to_string(), gateway.trim().to_string()))
}

fn default_interface_index(ipv6: bool) -> Option<u32> {
    let prefix = if ipv6 { "::/0" } else { "0.0.0.0/0" };
    let script = format!(
        "(Get-NetRoute -DestinationPrefix '{prefix}' -ErrorAction SilentlyContinue | Sort-Object {{ $_.RouteMetric + $_.InterfaceMetric }} | Select-Object -First 1).InterfaceIndex"
    );
    let output = Command::new("powershell")
        .args(["-NoProfile", "-NonInteractive", "-Command", &script])
        .output()
        .ok()?;
    String::from_utf8_lossy(&output.stdout).trim().parse().ok()
}

fn netmask(prefix: u8) -> String {
    let mask: u32 = if prefix == 0 {
        0
    } else {
        u32::MAX << (32 - prefix.min(32))
    };
    format!(
        "{}.{}.{}.{}",
        (mask >> 24) & 0xff,
        (mask >> 16) & 0xff,
        (mask >> 8) & 0xff,
        mask & 0xff
    )
}

fn spawn_payload(argv: &[String]) -> Result<Child, String> {
    Command::new(&argv[0])
        .args(&argv[1..])
        .stdin(Stdio::null())
        // Keep the sidecar's output visible: its adapter errors are the most
        // useful diagnostic when the tunnel fails to come up.
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit())
        .spawn()
        .map_err(|error| format!("spawn {}: {error}", argv[0]))
}

fn dump_adapter_state() {
    let script = "\
        Get-NetAdapter -IncludeHidden -ErrorAction SilentlyContinue | \
            Format-Table Name,InterfaceDescription,ifIndex,Status -AutoSize; \
        Get-NetIPInterface -IncludeAllCompartments -ErrorAction SilentlyContinue | \
            Format-Table ifIndex,InterfaceAlias,CompartmentId,AddressFamily -AutoSize; \
        netsh interface show interface";
    let _ = Command::new("powershell")
        .args(["-NoProfile", "-NonInteractive", "-Command", script])
        .status();
}

fn wait_for_adapter(name: &str, timeout: Duration) -> bool {
    // Wintun creates a hidden adapter. `Get-NetAdapter` omits hidden adapters
    // unless `-IncludeHidden` is set. Poll inside one PowerShell process so the
    // wait is not dominated by repeated process startup.
    let seconds = timeout.as_secs().max(1);
    let script = format!(
        "$deadline=(Get-Date).AddSeconds({seconds}); \
         while((Get-Date) -lt $deadline) {{ \
             if (Get-NetAdapter -IncludeHidden -Name '{name}' -ErrorAction SilentlyContinue) {{ exit 0 }}; \
             Start-Sleep -Milliseconds 500 \
         }}; exit 1"
    );
    Command::new("powershell")
        .args(["-NoProfile", "-NonInteractive", "-Command", &script])
        .status()
        .map(|status| status.success())
        .unwrap_or(false)
}

fn powershell(script: &str) -> Result<String, String> {
    let output = Command::new("powershell")
        .args(["-NoProfile", "-NonInteractive", "-Command", script])
        .output()
        .map_err(|error| format!("powershell: {error}"))?;
    let stderr = String::from_utf8_lossy(&output.stderr);
    let stdout = String::from_utf8_lossy(&output.stdout);
    if !output.status.success() {
        return Err(format!("{}{}", stderr.trim(), stdout.trim()));
    }
    Ok(stdout.to_string())
}

fn existing_route_prefixes(ipv6: bool) -> HashSet<String> {
    let family = if ipv6 { "IPv6" } else { "IPv4" };
    let script = format!(
        "Get-NetRoute -AddressFamily {family} -ErrorAction SilentlyContinue | ForEach-Object {{ $_.DestinationPrefix }}"
    );
    let Ok(output) = powershell(&script) else {
        return HashSet::new();
    };
    output
        .lines()
        .filter_map(|line| crate::cidr::prefix_key(line.trim()))
        .collect()
}

/// Installs one address family's bypass routes with a single `netsh -f`
/// script. Country lists carry thousands of prefixes; one process per prefix
/// would exceed the app's connect timeout. A failed script falls back to
/// individual calls so the first real error is still visible. Prefixes that
/// already have an exact route are left untouched and never recorded as
/// helper-added, so teardown cannot delete an existing LAN/static route.
fn add_bypass_routes(
    bypass: &[&String],
    family: &str,
    alias: &str,
    gateway: &str,
    added: &mut Vec<String>,
) -> Result<(), String> {
    let ipv6 = family == "ipv6";
    let existing = existing_route_prefixes(ipv6);
    let mut keys = HashSet::new();
    let matching: Vec<&String> = bypass
        .iter()
        .copied()
        .filter(|cidr| is_ipv6(cidr) == ipv6)
        .filter(|cidr| {
            let key = crate::cidr::prefix_key(cidr).unwrap_or_else(|| (*cidr).clone());
            !existing.contains(&key) && keys.insert(key)
        })
        .collect();
    if matching.is_empty() {
        return Ok(());
    }
    let script: Vec<String> = matching
        .iter()
        .map(|cidr| {
            format!("interface {family} add route {cidr} \"{alias}\" {gateway} store=active")
        })
        .collect();
    if run_netsh_script(&script) {
        for cidr in matching {
            added.push(format!("bypass:{cidr}|{alias}|{gateway}"));
        }
        return Ok(());
    }
    for cidr in matching {
        netsh(&[
            "interface",
            family,
            "add",
            "route",
            cidr,
            alias,
            gateway,
            "store=active",
        ])?;
        added.push(format!("bypass:{cidr}|{alias}|{gateway}"));
    }
    Ok(())
}

fn remove_routes(entries: &[String], device: &str) {
    if entries.is_empty() {
        return;
    }
    let mut script = Vec::with_capacity(entries.len());
    for entry in entries {
        if let Some(rest) = entry.strip_prefix("bypass:") {
            let (target, alias, gateway) = if let Some((target, rest)) = rest.split_once('|') {
                let (alias, gateway) = rest.split_once('|').unwrap_or((rest, ""));
                (target, alias, gateway)
            } else {
                let mut parts = rest.splitn(3, ':');
                (
                    parts.next().unwrap_or_default(),
                    parts.next().unwrap_or_default(),
                    parts.next().unwrap_or_default(),
                )
            };
            let family = if is_ipv6(target) { "ipv6" } else { "ipv4" };
            script.push(format!(
                "interface {family} delete route {target} \"{alias}\" {gateway} store=active"
            ));
        } else {
            let family = if is_ipv6(entry) { "ipv6" } else { "ipv4" };
            script.push(format!(
                "interface {family} delete route {entry} {device} store=active"
            ));
        }
    }
    if run_netsh_script(&script) {
        return;
    }
    for entry in entries {
        let _ = remove_route(entry, device);
    }
}

fn run_netsh_script(lines: &[String]) -> bool {
    if lines.is_empty() {
        return true;
    }
    let path = std::env::temp_dir().join(format!("bamdad-routes-{}.txt", std::process::id()));
    let text = format!("{}\r\n", lines.join("\r\n"));
    if fs::write(&path, text).is_err() {
        return false;
    }
    let path_text = path.display().to_string();
    let ok = Command::new("netsh")
        .args(["-f", path_text.as_str()])
        .status()
        .map(|status| status.success())
        .unwrap_or(false);
    let _ = fs::remove_file(&path);
    ok
}

fn netsh(args: &[&str]) -> Result<String, String> {
    let output = Command::new("netsh")
        .args(args)
        .output()
        .map_err(|error| format!("netsh {}: {error}", args.join(" ")))?;
    let stderr = String::from_utf8_lossy(&output.stderr);
    let stdout = String::from_utf8_lossy(&output.stdout);
    let detail = [stderr.trim(), stdout.trim()]
        .into_iter()
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    if !output.status.success() {
        return Err(format!("netsh {} failed: {detail}", args.join(" ")));
    }
    if stdout.contains("The filename, directory name, or volume label syntax is incorrect") {
        return Err(format!("netsh {} failed: {detail}", args.join(" ")));
    }
    Ok(stdout.to_string())
}

fn elevated() -> bool {
    // Creating a Wintun adapter fails without administrator rights; probing the
    // token through `net session` is the classic cheap check.
    Command::new("net")
        .arg("session")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|status| status.success())
        .unwrap_or(false)
}

fn process_alive(pid: u32) -> bool {
    let output = Command::new("tasklist")
        .args(["/FI", &format!("PID eq {pid}"), "/NH"])
        .output();
    match output {
        Ok(output) => {
            let text = String::from_utf8_lossy(&output.stdout);
            text.contains(&pid.to_string())
        }
        Err(_) => false,
    }
}

fn install_ctrl_handler() {
    #[cfg(windows)]
    {
        use windows_sys::Win32::Foundation::{BOOL, TRUE};
        use windows_sys::Win32::System::Console::SetConsoleCtrlHandler;

        unsafe extern "system" fn handler(_: u32) -> BOOL {
            STOP.store(true, Ordering::SeqCst);
            TRUE
        }
        unsafe {
            SetConsoleCtrlHandler(Some(handler), TRUE);
        }
    }
}
