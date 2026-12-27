//! macOS half of the privileged desktop helper: utun device plus routing.
//!
//! utun devices do not require root to create, but assigning addresses and
//! changing routes do, so this runs as the privileged helper like the Linux
//! one. Unlike Linux, the kernel picks the interface name (`utunN`), which is
//! reported on the `ready` line and stored in the state file.
//!
//! Routing supports two modes:
//!   --route CIDR   send just that prefix into the tunnel (safe for tests and
//!                  split tunnelling)
//!   --default      send all IPv4 traffic into the tunnel using the /1 split
//!                  and keep the profile endpoint on the physical link
//!
//! DNS is not rewritten yet; that needs `scutil`/`networksetup` handling per
//! service and is left for when the sidecar itself is validated on macOS.

use std::fs;
use std::io::Write;
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

static STOP: AtomicBool = AtomicBool::new(false);

pub fn main() {
    let code = match run() {
        Ok(()) => 0,
        Err(error) => {
            eprintln!("bamdad-tun-helper: {error}");
            1
        }
    };
    std::process::exit(code);
}

fn run() -> Result<(), String> {
    let mut args = std::env::args().skip(1);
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
    "usage: bamdad-tun-helper up [--name utunN] --address ADDR [--mtu N] \\
        [--address6 ADDR/PREFIX] [--no-ipv6] \\
        (--route CIDR | --default --bypass IP)... [--route6 CIDR]... \
        [--dns ADDR]... [--dns-method auto|networksetup|none] \\
        [--state FILE] [--stop-file FILE] [--restart-file FILE] \\
        [--parent-pid PID] [--uid UID] [--gid GID] [--exec PROGRAM [ARGS...]]
   bamdad-tun-helper down --state FILE"
        .to_string()
}

#[derive(Debug, Default)]
struct Options {
    name: Option<String>,
    address: String,
    address6: Option<String>,
    mtu: u16,
    routes: Vec<String>,
    routes6: Vec<String>,
    default: bool,
    bypass: Vec<String>,
    dns: Vec<String>,
    dns_method: String,
    state: Option<PathBuf>,
    stop_file: Option<PathBuf>,
    restart_file: Option<PathBuf>,
    parent_pid: Option<i32>,
    uid: Option<u32>,
    gid: Option<u32>,
    control_file: Option<PathBuf>,
    control_ack: Option<PathBuf>,
    dns_relay_port: Option<u16>,
    relay_dns: Vec<String>,
    payload_failure_file: Option<PathBuf>,
    raw_tun: bool,
    exec: Vec<String>,
}

impl Options {
    fn parse(args: Vec<String>) -> Result<Self, String> {
        let mut options = Options {
            mtu: 1400,
            address6: Some("fd00::1/64".to_string()),
            dns_method: "auto".to_string(),
            ..Default::default()
        };
        let mut rest = args.into_iter();
        while let Some(arg) = rest.next() {
            let mut value = || {
                rest.next()
                    .ok_or_else(|| format!("missing value for {arg}"))
            };
            match arg.as_str() {
                "--name" => options.name = Some(value()?),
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
                "--dns-method" => options.dns_method = value()?,
                "--state" => options.state = Some(PathBuf::from(value()?)),
                "--stop-file" => options.stop_file = Some(PathBuf::from(value()?)),
                "--restart-file" => options.restart_file = Some(PathBuf::from(value()?)),
                "--parent-pid" => {
                    options.parent_pid = Some(value()?.parse().map_err(|_| "bad --parent-pid")?)
                }
                "--uid" => options.uid = Some(value()?.parse().map_err(|_| "bad --uid")?),
                "--gid" => options.gid = Some(value()?.parse().map_err(|_| "bad --gid")?),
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
                "--raw-tun" => options.raw_tun = true,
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

fn up(options: Options) -> Result<(), String> {
    if options.address.is_empty() {
        return Err("--address is required".to_string());
    }
    if !options.default && options.routes.is_empty() && options.routes6.is_empty() {
        return Err("give at least one --route or --default".to_string());
    }
    if unsafe { libc::geteuid() } != 0 {
        return Err("must run as root".to_string());
    }

    let (fd, device) = open_utun(options.name.as_deref())?;
    let mut added: Vec<String> = Vec::new();
    let mut split_sources: Vec<String> = Vec::new();
    let mut extra_bypass: Vec<String> = Vec::new();
    let mut dns_services: Vec<(String, Vec<String>)> = Vec::new();
    let mut child: Option<std::process::Child> = None;
    let mut payload_fd: Option<i32> = None;
    let mut fatal_error: Option<String> = None;
    let mut relay: Option<crate::dns_relay::DnsRelay> = None;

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

    let setup = (|| -> Result<(), String> {
        let address = options
            .address
            .split('/')
            .next()
            .unwrap_or(&options.address);
        exec_command(
            "ifconfig",
            &[
                &device,
                "inet",
                address,
                address,
                "netmask",
                "255.255.255.0",
                "up",
            ],
        )?;
        exec_command("ifconfig", &[&device, "mtu", &options.mtu.to_string()])?;

        if options.default {
            for route in &options.routes {
                add_route(route, &device)?;
                added.push(route.clone());
            }
            for route in &options.routes6 {
                add_route(route, &device)?;
                added.push(route.clone());
            }
        } else {
            split_sources.extend(options.routes.iter().cloned());
            split_sources.extend(options.routes6.iter().cloned());
            for cidr in crate::cidr::subtract_routes(&options.routes, &options.bypass)? {
                add_route(&cidr, &device)?;
                added.push(cidr);
            }
            for cidr in crate::cidr::subtract_routes(&options.routes6, &options.bypass)? {
                add_route(&cidr, &device)?;
                added.push(cidr);
            }
        }

        if options.default {
            // Split default: two /1 routes cover IPv4 without touching the real
            // default, which makes restoring trivial.
            for half in ["0.0.0.0/1", "128.0.0.0/1"] {
                add_route(half, &device)?;
                added.push(half.to_string());
            }
            let bypass4: Vec<&String> = options.bypass.iter().filter(|b| !is_ipv6(b)).collect();
            if !bypass4.is_empty() {
                let gateway = gateway4
                    .as_deref()
                    .ok_or_else(|| "no physical IPv4 gateway for bypass routes".to_string())?;
                for bypass in bypass4 {
                    if add_bypass_route(bypass, gateway)? {
                        added.push(bypass.clone());
                    }
                }
            }
        }

        // Full tunnels capture IPv6 with ::/1 + 8000::/1, leaving the real v6
        // default untouched. Split tunnels only take the explicit --route6 list.
        if (options.default || !options.routes6.is_empty()) && options.address6.is_some() {
            let address6 = options.address6.as_deref().unwrap_or("fd00::1/64");
            let address = address6.split('/').next().unwrap_or(address6);
            if exec_command(
                "ifconfig",
                &[&device, "inet6", address, "prefixlen", "64", "up"],
            )
            .is_ok()
            {
                if options.default {
                    for half in ["::/1", "8000::/1"] {
                        add_route(half, &device)?;
                        added.push(half.to_string());
                    }
                    let bypass6: Vec<&String> =
                        options.bypass.iter().filter(|b| is_ipv6(b)).collect();
                    if !bypass6.is_empty() {
                        let gateway = gateway6.as_deref().ok_or_else(|| {
                            "no physical IPv6 gateway for bypass routes".to_string()
                        })?;
                        for bypass in bypass6 {
                            if add_bypass_route(bypass, gateway)? {
                                added.push(bypass.clone());
                            }
                        }
                    }
                } else {
                    for cidr in crate::cidr::subtract_routes(&options.routes6, &options.bypass)? {
                        add_route(&cidr, &device)?;
                        added.push(cidr);
                    }
                }
            } else if !options.routes6.is_empty() || (options.default && gateway6.is_some()) {
                return Err(format!(
                    "could not configure IPv6 address {address6} for the requested IPv6 routes"
                ));
            } else {
                eprintln!("bamdad-tun-helper: ignoring IPv6 address {address6}; host has no IPv6 default route");
            }
        }

        // Split tunnelling leaves DNS alone, matching the Linux helper.
        if options.default {
            dns_services = apply_dns(&options.dns, &options.dns_method)?;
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

        install_signal_handlers();

        // utun frames carry a 4-byte address-family header that OpenVPN3 and
        // tun2socks handle differently. Native OpenVPN3 (--raw-tun) requests
        // the real utun descriptor and applies the Darwin framing itself.
        // tun2socks consumes plain IP packets, so it goes through the adapter.
        if !options.exec.is_empty() {
            let payload_tun_fd = if options.raw_tun {
                fd
            } else {
                let adapter = start_header_adapter(fd)?;
                payload_fd = Some(adapter);
                adapter
            };
            child = Some(spawn_payload(
                &options.exec,
                payload_tun_fd,
                &device,
                options.uid,
                options.gid,
            )?);
        }

        if let Some(path) = &options.state {
            // The pid lets a privileged `kill` stop us after a crash; the app
            // cannot signal a root process on its own.
            let mut text = format!("device={device}\npid={}\n", unsafe { libc::getpid() });
            for entry in &added {
                text.push_str(&format!("route={entry}\n"));
            }
            for (service, previous) in &dns_services {
                text.push_str(&format!("dns={service}\t{}\n", previous.join(",")));
            }
            fs::write(path, text).map_err(|error| format!("state file: {error}"))?;
        }
        Ok(())
    })();

    if let Err(error) = setup {
        drop(relay.take());
        if let Some(mut child) = child.take() {
            stop_payload(&mut child);
        }
        for (service, previous) in &dns_services {
            set_dns(service, previous);
        }
        flush_dns();
        for entry in &added {
            let _ = remove_route(entry);
        }
        if let Some(path) = &options.state {
            let _ = fs::remove_file(path);
        }
        if let Some(adapter) = payload_fd {
            if adapter != fd {
                unsafe { libc::close(adapter) };
            }
        }
        unsafe { libc::close(fd) };
        return Err(error);
    }

    println!("ready {device}");
    let _ = std::io::stdout().flush();

    let mut applied_control = String::new();
    let payload_target_fd = if options.raw_tun {
        fd
    } else {
        payload_fd.unwrap_or(fd)
    };

    while !STOP.load(Ordering::SeqCst) {
        if let Err(error) = apply_control(
            &options,
            &device,
            gateway4.as_deref(),
            gateway6.as_deref(),
            &split_sources,
            &mut added,
            &mut extra_bypass,
            &mut dns_services,
            &mut applied_control,
        ) {
            eprintln!("bamdad-tun-helper: control: {error}");
        }
        if options.stop_file.as_ref().is_some_and(|path| path.exists()) {
            eprintln!("bamdad-tun-helper: stop file appeared, stopping");
            break;
        }
        if let Some(path) = &options.restart_file {
            if path.exists() {
                match read_restart_argv(path) {
                    Ok(argv) => {
                        if let Some(mut old) = child.take() {
                            stop_payload(&mut old);
                        }
                        if let Some(control) = &options.control_file {
                            let _ = fs::remove_file(control);
                        }
                        if let Some(ack) = &options.control_ack {
                            let _ = fs::remove_file(ack);
                        }
                        let target_fd = if options.raw_tun {
                            fd
                        } else if let Some(adapter) = payload_fd {
                            adapter
                        } else {
                            match start_header_adapter(fd) {
                                Ok(adapter) => {
                                    payload_fd = Some(adapter);
                                    adapter
                                }
                                Err(error) => {
                                    fatal_error = Some(format!("restart adapter: {error}"));
                                    break;
                                }
                            }
                        };
                        match spawn_payload(&argv, target_fd, &device, options.uid, options.gid) {
                            Ok(spawned) => {
                                eprintln!("bamdad-tun-helper: payload restarted");
                                child = Some(spawned);
                            }
                            Err(error) => {
                                fatal_error = Some(format!("restart payload: {error}"));
                                break;
                            }
                        }
                    }
                    Err(error) => {
                        fatal_error = Some(format!("restart file: {error}"));
                        break;
                    }
                }
            }
        }
        let mut payload_exited = None;
        if let Some(running) = child.as_mut() {
            if let Ok(Some(status)) = running.try_wait() {
                payload_exited = Some((running.id(), status));
            }
        }
        if let Some((pid, status)) = payload_exited {
            // A crashed sidecar may have left its protocol core running in
            // the same process group; kill the group before respawning.
            #[cfg(unix)]
            unsafe {
                libc::kill(-(pid as libc::pid_t), libc::SIGKILL);
            }
            child = None;
            eprintln!(
                "bamdad-tun-helper: payload exited while holding tunnel ({status}); restarting"
            );
            if let Some(path) = &options.payload_failure_file {
                let _ = fs::write(path, format!("payload exited ({status})\n"));
            }
        }
        if child.is_none() && !options.exec.is_empty() {
            match spawn_payload(
                &options.exec,
                payload_target_fd,
                &device,
                options.uid,
                options.gid,
            ) {
                Ok(spawned) => {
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
            if unsafe { libc::kill(pid, 0) } != 0
                && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
            {
                eprintln!("bamdad-tun-helper: parent {pid} is gone, stopping");
                break;
            }
        }
        std::thread::sleep(Duration::from_millis(100));
    }

    drop(relay.take());
    if let Some(mut child) = child {
        stop_payload(&mut child);
    }

    for (service, previous) in &dns_services {
        set_dns(service, previous);
    }
    flush_dns();
    for entry in &added {
        let _ = remove_route(entry);
    }
    if let Some(path) = &options.stop_file {
        let _ = fs::remove_file(path);
    }
    if let Some(path) = &options.state {
        let _ = fs::remove_file(path);
    }
    if let Some(adapter) = payload_fd {
        if adapter != fd {
            unsafe { libc::close(adapter) };
        }
    }
    unsafe { libc::close(fd) };
    println!("stopped");
    if let Some(error) = fatal_error {
        return Err(error);
    }
    Ok(())
}

fn down(options: Options) -> Result<(), String> {
    if unsafe { libc::geteuid() } != 0 {
        return Err("must run as root".to_string());
    }
    let path = options
        .state
        .ok_or_else(|| "down needs --state FILE".to_string())?;
    let text = fs::read_to_string(&path).map_err(|error| format!("{error}"))?;
    for line in text.lines() {
        if let Some(route) = line.strip_prefix("route=") {
            let _ = remove_route(route);
        } else if let Some(entry) = line.strip_prefix("dns=") {
            let (service, previous) = entry.split_once('\t').unwrap_or((entry, ""));
            let previous: Vec<String> = previous
                .split(',')
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(ToOwned::to_owned)
                .collect();
            set_dns(service, &previous);
        }
    }
    flush_dns();
    let _ = fs::remove_file(&path);
    println!("stopped");
    Ok(())
}

/// Points every network service at the tunnel's DNS servers. Returns the
/// services that were changed together with their previous servers so the
/// originals can be restored on the way down.
fn apply_dns(servers: &[String], method: &str) -> Result<Vec<(String, Vec<String>)>, String> {
    if servers.is_empty() || method == "none" {
        return Ok(Vec::new());
    }
    let output = exec_command("networksetup", &["-listallnetworkservices"])?;
    let mut services = Vec::new();
    for line in output.lines().skip(1) {
        let service = line.trim();
        if service.is_empty() || service.starts_with('*') {
            continue;
        }
        services.push(service.to_string());
    }
    if services.is_empty() {
        return Err("networksetup reported no enabled network services".to_string());
    }
    let mut changed: Vec<(String, Vec<String>)> = Vec::new();
    for service in services {
        let previous = current_dns(&service);
        if set_dns(&service, servers) {
            changed.push((service, previous));
        } else {
            for (changed_service, previous) in &changed {
                set_dns(changed_service, previous);
            }
            flush_dns();
            return Err(format!(
                "networksetup rejected DNS servers for service {service}"
            ));
        }
    }
    flush_dns();
    Ok(changed)
}

fn current_dns(service: &str) -> Vec<String> {
    exec_command("networksetup", &["-getdnsservers", service])
        .map(|text| {
            text.lines()
                .map(str::trim)
                .filter(|line| {
                    !line.is_empty() && !line.starts_with("There aren't any DNS Servers set on")
                })
                .map(ToOwned::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

fn set_dns(service: &str, servers: &[String]) -> bool {
    let mut args = vec!["-setdnsservers", service];
    if servers.is_empty() {
        args.push("Empty");
    } else {
        args.extend(servers.iter().map(String::as_str));
    }
    exec_command("networksetup", &args).is_ok()
}

fn flush_dns() {
    let _ = Command::new("dscacheutil").arg("-flushcache").status();
    let _ = Command::new("killall")
        .args(["-HUP", "mDNSResponder"])
        .status();
}

fn is_ipv6(value: &str) -> bool {
    value.contains(':')
}

fn add_route(cidr: &str, device: &str) -> Result<(), String> {
    let mut args = vec!["-n", "add"];
    if is_ipv6(cidr) {
        args.push("-inet6");
    }
    args.extend(["-net", cidr, "-interface", device]);
    exec_command("route", &args).map(|_| ())
}

/// Add a physical bypass route unless the prefix already has an exact host
/// route. Keeping an existing connected/static route avoids failing startup
/// and ensures teardown never deletes it.
fn add_bypass_route(cidr: &str, gateway: &str) -> Result<bool, String> {
    let mut args = vec!["-n", "add"];
    if is_ipv6(cidr) {
        args.push("-inet6");
    }
    args.extend(["-net", cidr, gateway]);
    match exec_command("route", &args) {
        Ok(_) => Ok(true),
        Err(error) if error.to_ascii_lowercase().contains("file exists") => Ok(false),
        Err(error) => Err(error),
    }
}

fn remove_route(entry: &str) -> Result<(), String> {
    if let Some(host) = entry.strip_prefix("host:") {
        let mut args = vec!["-n", "delete"];
        if is_ipv6(host) {
            args.push("-inet6");
        }
        args.extend(["-host", host]);
        return exec_command("route", &args).map(|_| ());
    }
    let mut args = vec!["-n", "delete"];
    if is_ipv6(entry) {
        args.push("-inet6");
    }
    args.extend(["-net", entry]);
    exec_command("route", &args).map(|_| ())
}

fn default_gateway() -> Option<String> {
    gateway_for(&["-n", "get", "default"])
}

fn default_gateway6() -> Option<String> {
    gateway_for(&["-n", "get", "-inet6", "default"])
}

fn default_interface_index(ipv6: bool) -> Option<u32> {
    let args: &[&str] = if ipv6 {
        &["-n", "get", "-inet6", "default"]
    } else {
        &["-n", "get", "default"]
    };
    let output = Command::new("route").args(args).output().ok()?;
    let text = String::from_utf8_lossy(&output.stdout);
    let name = text
        .lines()
        .find_map(|line| line.trim().strip_prefix("interface:"))?
        .trim();
    let name = std::ffi::CString::new(name).ok()?;
    let index = unsafe { libc::if_nametoindex(name.as_ptr()) };
    (index != 0).then_some(index)
}

fn gateway_for(args: &[&str]) -> Option<String> {
    let output = Command::new("route").args(args).output().ok()?;
    let text = String::from_utf8_lossy(&output.stdout);
    text.lines()
        .find_map(|line| line.trim().strip_prefix("gateway:"))
        .map(|value| value.trim().to_string())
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

fn apply_control(
    options: &Options,
    device: &str,
    gateway4: Option<&str>,
    gateway6: Option<&str>,
    split_sources: &[String],
    added: &mut Vec<String>,
    extra_bypass: &mut Vec<String>,
    dns_services: &mut Vec<(String, Vec<String>)>,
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
    let mut control_dns: Vec<String> = Vec::new();
    // Keep dynamically added bypasses across sidecar control rewrites so a
    // reconnect endpoint does not become captured by an existing split route.
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if let Some((command, argument)) = line.split_once(char::is_whitespace) {
            if command == "bypass" {
                let cidr = argument.split_whitespace().next().unwrap_or("");
                if !cidr.is_empty() && !extra_bypass.iter().any(|entry| entry == cidr) {
                    extra_bypass.push(cidr.to_string());
                }
            }
        }
    }
    if !options.default {
        let mut bypass = options.bypass.clone();
        for cidr in extra_bypass.iter() {
            if !bypass.iter().any(|entry| entry == cidr) {
                bypass.push(cidr.clone());
            }
        }
        let desired = crate::cidr::subtract_routes(split_sources, &bypass)?;
        for old in added.clone() {
            if !desired.contains(&old) {
                let _ = remove_route(&old);
            }
        }
        for cidr in &desired {
            if !added.contains(cidr) {
                add_route(cidr, device)?;
                added.push(cidr.clone());
            }
        }
        added.retain(|route| desired.contains(route));
        if let Some(state) = &options.state {
            crate::state::replace_lines(state, "route", &desired);
        }
    }
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((command, argument)) = line.split_once(char::is_whitespace) else {
            return Err(format!("bad control line: {line}"));
        };
        let mut parts = argument.split_whitespace();
        let first = parts.next().unwrap_or("");
        match command {
            "replace-addr" => {
                let Some((address, prefix)) = first.split_once('/') else {
                    return Err(format!("bad address: {first}"));
                };
                let prefix: u8 = prefix.parse().map_err(|_| "bad prefix")?;
                if address.contains(':') {
                    if prefix > 128 {
                        return Err(format!("bad IPv6 prefix: {prefix}"));
                    }
                    exec_command(
                        "ifconfig",
                        &[
                            device,
                            "inet6",
                            address,
                            "prefixlen",
                            &prefix.to_string(),
                            "up",
                        ],
                    )?;
                } else {
                    if prefix > 32 {
                        return Err(format!("bad IPv4 prefix: {prefix}"));
                    }
                    let peer = parts.next().unwrap_or(address);
                    let mask = prefix_to_mask(prefix);
                    exec_command(
                        "ifconfig",
                        &[device, "inet", address, peer, "netmask", &mask, "up"],
                    )?;
                }
            }
            "mtu" => {
                exec_command("ifconfig", &[device, "mtu", first])?;
            }
            "route" => {
                // Configured split routes or the full-tunnel /1 routes plus
                // physical bypass routes already define capture. Server-pushed
                // routes must not widen a split tunnel or replace a bypass.
            }
            "bypass" => {
                if !options.default {
                    continue;
                }
                let cidr = first;
                if cidr.is_empty() || added.iter().any(|entry| entry == cidr) {
                    continue;
                }
                let gateway = if is_ipv6(cidr) {
                    gateway6.ok_or_else(|| format!("no IPv6 physical gateway for bypass {cidr}"))?
                } else {
                    gateway4.ok_or_else(|| format!("no IPv4 physical gateway for bypass {cidr}"))?
                };
                if !add_bypass_route(cidr, gateway)? {
                    continue;
                }
                added.push(cidr.to_string());
                if let Some(state) = &options.state {
                    append_state_line(state, &format!("route={cidr}"));
                }
            }
            "dns" => {
                // Split tunnels leave system DNS untouched.
                if !options.default {
                    continue;
                }
                if !first.is_empty() {
                    control_dns.push(first.to_string());
                }
            }
            other => return Err(format!("unknown control command: {other}")),
        }
    }
    if !control_dns.is_empty() {
        // Native OpenVPN can push DNS after CONNECT. Restore the previous
        // resolver list before applying the pushed servers, and retain the
        // original servers in the recovery state file.
        for (service, previous) in dns_services.iter() {
            set_dns(service, previous);
        }
        flush_dns();
        let updated = apply_dns(&control_dns, &options.dns_method)?;
        if let Some(state) = &options.state {
            for (service, previous) in &updated {
                append_state_line(state, &format!("dns={service}\t{}", previous.join(",")));
            }
        }
        *dns_services = updated;
    }
    *last = text;
    if let Some(ack) = &options.control_ack {
        fs::write(ack, b"ok\n").map_err(|error| format!("write ack: {error}"))?;
    }
    Ok(())
}

fn prefix_to_mask(prefix: u8) -> String {
    let mask = if prefix == 0 {
        0
    } else {
        u32::MAX << (32 - u32::from(prefix.min(32)))
    };
    std::net::Ipv4Addr::from(mask).to_string()
}

fn read_restart_argv(path: &std::path::Path) -> Result<Vec<String>, String> {
    let text =
        fs::read_to_string(path).map_err(|error| format!("read {}: {error}", path.display()))?;
    fs::remove_file(path).map_err(|error| format!("remove {}: {error}", path.display()))?;
    let argv: Vec<String> = text.lines().map(ToOwned::to_owned).collect();
    if argv.is_empty() || argv[0].trim().is_empty() {
        return Err("restart file has no program".to_string());
    }
    if argv.iter().any(|arg| arg.is_empty()) {
        return Err("restart file contains an empty argument".to_string());
    }
    Ok(argv)
}

/// Ask the payload to exit cleanly first so the OpenVPN sidecar can terminate
/// its core child before the helper replaces it with the new connection.
fn stop_payload(child: &mut std::process::Child) {
    let pid = child.id() as libc::pid_t;
    #[cfg(unix)]
    unsafe {
        libc::kill(pid, libc::SIGTERM);
    }
    let deadline = Instant::now() + Duration::from_secs(3);
    let mut exited = false;
    loop {
        match child.try_wait() {
            Ok(Some(_)) | Err(_) => {
                exited = true;
                break;
            }
            Ok(None) if Instant::now() >= deadline => break,
            Ok(None) => std::thread::sleep(Duration::from_millis(25)),
        }
    }
    if !exited {
        let _ = child.kill();
        let _ = child.wait();
    }
    // The payload may have spawned a protocol core in our process group
    // (desktop OpenVPN); make sure a crashed or killed sidecar cannot leave
    // that child holding the TUN descriptor or packet bridge.
    #[cfg(unix)]
    unsafe {
        libc::kill(-pid, libc::SIGKILL);
    }
}

fn spawn_payload(
    argv: &[String],
    tun_fd: i32,
    tun_name: &str,
    uid: Option<u32>,
    gid: Option<u32>,
) -> Result<std::process::Child, String> {
    let mut command = Command::new(&argv[0]);
    unsafe {
        command
            .args(&argv[1..])
            .stdin(Stdio::null())
            .stdout(Stdio::inherit())
            .stderr(Stdio::inherit())
            .env("BAMDAD_TUN_FD", "3")
            .env("BAMDAD_TUN_NAME", tun_name)
            .pre_exec(move || {
                if libc::setpgid(0, 0) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                if libc::dup2(tun_fd, 3) < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                // dup2 is a no-op when tun_fd is already 3 and does not clear
                // FD_CLOEXEC. The device is opened with O_CLOEXEC, so without
                // this the descriptor would vanish on exec and the payload
                // would inherit a runtime socket at fd 3 instead.
                if libc::fcntl(3, libc::F_SETFD, 0) < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                if let Some(gid) = gid {
                    if libc::setgroups(0, std::ptr::null()) != 0 {
                        return Err(std::io::Error::last_os_error());
                    }
                    if libc::setgid(gid) != 0 {
                        return Err(std::io::Error::last_os_error());
                    }
                }
                if let Some(uid) = uid {
                    if libc::setuid(uid) != 0 {
                        return Err(std::io::Error::last_os_error());
                    }
                }
                Ok(())
            });
    }
    let child = command
        .spawn()
        .map_err(|error| format!("spawn {}: {error}", argv[0]))?;
    spawn_crash_guardian(std::process::id(), child.id());
    Ok(child)
}

/// macOS has no PR_SET_PDEATHSIG. A tiny detached shell watchdog kills the
/// sidecar if the privileged helper dies abruptly (SIGKILL/OOM), so the
/// sidecar cannot keep the utun descriptor alive after its parent is gone.
fn spawn_crash_guardian(parent: u32, child: u32) {
    let script = format!(
        "while kill -0 {parent} 2>/dev/null; do \
             kill -0 {child} 2>/dev/null || exit 0; sleep 0.25; \
         done; \
         kill -TERM {child} 2>/dev/null || exit 0; \
         for _ in 1 2 3 4; do \
             kill -0 {child} 2>/dev/null || exit 0; sleep 0.25; \
         done; \
         kill -KILL {child} 2>/dev/null"
    );
    let _ = Command::new("/bin/sh")
        .arg("-c")
        .arg(script)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();
}

fn install_signal_handlers() {
    extern "C" fn handler(_: libc::c_int) {
        STOP.store(true, Ordering::SeqCst);
    }
    let handler = handler as extern "C" fn(libc::c_int) as libc::sighandler_t;
    unsafe {
        libc::signal(libc::SIGINT, handler);
        libc::signal(libc::SIGTERM, handler);
        libc::signal(libc::SIGHUP, handler);
    }
}

fn exec_command(program: &str, args: &[&str]) -> Result<String, String> {
    let output = Command::new(program)
        .args(args)
        .output()
        .map_err(|error| format!("{program} {}: {error}", args.join(" ")))?;
    if !output.status.success() {
        return Err(format!(
            "{program} {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    Ok(String::from_utf8_lossy(&output.stdout).to_string())
}

// ------------------------------------------------------------------- utun

const PF_SYSTEM: libc::c_int = 32;
const SYSPROTO_CONTROL: libc::c_int = 2;
const AF_SYS_CONTROL: u16 = 2;
const UTUN_CONTROL_NAME: &[u8] = b"com.apple.net.utun_control";
const UTUN_OPT_IFNAME: libc::c_int = 2;
const CTLIOCGINFO: libc::c_ulong = 0xc064_4e03;

#[repr(C)]
struct CtlInfo {
    ctl_id: u32,
    ctl_name: [u8; 96],
}

#[repr(C)]
struct SockaddrCtl {
    sc_len: u8,
    sc_family: u8,
    ss_sysaddr: u16,
    sc_id: u32,
    sc_unit: u32,
    sc_reserved: [u32; 5],
}

/// Pumps packets between the utun device and a socketpair, translating the
/// 4-byte Darwin address-family header into plain IP packets and back.
fn start_header_adapter(utun: i32) -> Result<i32, String> {
    let mut pair = [0i32; 2];
    if unsafe { libc::socketpair(libc::AF_UNIX, libc::SOCK_DGRAM, 0, pair.as_mut_ptr()) } != 0 {
        return Err(format!("socketpair: {}", std::io::Error::last_os_error()));
    }
    let ours = pair[0];
    let payload = pair[1];
    for fd in pair {
        if unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) } < 0 {
            let error = std::io::Error::last_os_error();
            unsafe {
                libc::close(ours);
                libc::close(payload);
            }
            return Err(format!("socketpair CLOEXEC: {error}"));
        }
    }
    set_nonblocking(utun)?;
    set_nonblocking(ours)?;

    std::thread::spawn(move || {
        let mut buffer = [0u8; 65536];
        while !STOP.load(Ordering::SeqCst) {
            if !readable(utun) {
                continue;
            }
            let read = unsafe { libc::read(utun, buffer.as_mut_ptr().cast(), buffer.len()) };
            if read <= 0 {
                continue;
            }
            let frame = &buffer[..read as usize];
            let Some(payload) = strip_af(frame) else {
                continue;
            };
            unsafe { libc::write(ours, payload.as_ptr().cast(), payload.len()) };
        }
    });

    std::thread::spawn(move || {
        let mut buffer = [0u8; 65536];
        while !STOP.load(Ordering::SeqCst) {
            if !readable(payload) {
                continue;
            }
            let read =
                unsafe { libc::read(payload, buffer[4..].as_mut_ptr().cast(), buffer.len() - 4) };
            if read <= 0 {
                continue;
            }
            let Some(family) = packet_family(&buffer[4..4 + read as usize]) else {
                continue;
            };
            buffer[..4].copy_from_slice(&family.to_be_bytes());
            let total = 4 + read as usize;
            unsafe { libc::write(utun, buffer.as_ptr().cast(), total) };
        }
    });

    Ok(payload)
}

fn set_nonblocking(fd: i32) -> Result<(), String> {
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags < 0 || unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0 {
        return Err(format!(
            "fcntl(O_NONBLOCK): {}",
            std::io::Error::last_os_error()
        ));
    }
    Ok(())
}

fn readable(fd: i32) -> bool {
    let mut poll = libc::pollfd {
        fd,
        events: libc::POLLIN,
        revents: 0,
    };
    unsafe { libc::poll(&mut poll, 1, 200) > 0 && (poll.revents & libc::POLLIN) != 0 }
}

/// Darwin address families carried in utun frame headers.
const AF_INET_DARWIN: u32 = 2;
const AF_INET6_DARWIN: u32 = 30;

fn packet_family(packet: &[u8]) -> Option<u32> {
    match packet.first().map(|byte| byte >> 4) {
        Some(4) => Some(AF_INET_DARWIN),
        Some(6) => Some(AF_INET6_DARWIN),
        _ => None,
    }
}

/// Removes the utun header, validating that it names a family we understand.
fn strip_af(frame: &[u8]) -> Option<&[u8]> {
    if frame.len() <= 4 {
        return None;
    }
    let family = u32::from_be_bytes([frame[0], frame[1], frame[2], frame[3]]);
    if family != AF_INET_DARWIN && family != AF_INET6_DARWIN {
        return None;
    }
    Some(&frame[4..])
}

/// Opens a utun device. `hint` may name a specific unit (`utun4`); otherwise
/// the kernel picks the next free one.
fn open_utun(hint: Option<&str>) -> Result<(i32, String), String> {
    let fd = unsafe { libc::socket(PF_SYSTEM, libc::SOCK_DGRAM, SYSPROTO_CONTROL) };
    if fd < 0 {
        return Err(format!(
            "socket(PF_SYSTEM): {}",
            std::io::Error::last_os_error()
        ));
    }
    // Never leak the utun descriptor into helpers such as the crash guardian
    // or payload children; spawn_payload explicitly dups it to fd 3 for the
    // payload only.
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
    if flags < 0 || unsafe { libc::fcntl(fd, libc::F_SETFD, flags | libc::FD_CLOEXEC) } < 0 {
        let error = std::io::Error::last_os_error();
        unsafe { libc::close(fd) };
        return Err(format!("fcntl(FD_CLOEXEC): {error}"));
    }

    let mut info = CtlInfo {
        ctl_id: 0,
        ctl_name: [0; 96],
    };
    info.ctl_name[..UTUN_CONTROL_NAME.len()].copy_from_slice(UTUN_CONTROL_NAME);
    if unsafe { libc::ioctl(fd, CTLIOCGINFO, &mut info) } < 0 {
        let error = std::io::Error::last_os_error();
        unsafe { libc::close(fd) };
        return Err(format!("CTLIOCGINFO: {error}"));
    }

    let unit = hint
        .and_then(|name| name.strip_prefix("utun"))
        .and_then(|value| value.parse::<u32>().ok())
        .unwrap_or(0);
    let address = SockaddrCtl {
        sc_len: std::mem::size_of::<SockaddrCtl>() as u8,
        sc_family: libc::AF_SYSTEM as u8,
        ss_sysaddr: AF_SYS_CONTROL,
        sc_id: info.ctl_id,
        sc_unit: unit,
        sc_reserved: [0; 5],
    };
    if unsafe {
        libc::connect(
            fd,
            &address as *const SockaddrCtl as *const libc::sockaddr,
            std::mem::size_of::<SockaddrCtl>() as libc::socklen_t,
        )
    } < 0
    {
        let error = std::io::Error::last_os_error();
        unsafe { libc::close(fd) };
        return Err(format!("connect(utun): {error}"));
    }

    let mut name = [0u8; 64];
    let mut length = name.len() as libc::socklen_t;
    if unsafe {
        libc::getsockopt(
            fd,
            SYSPROTO_CONTROL,
            UTUN_OPT_IFNAME,
            name.as_mut_ptr() as *mut libc::c_void,
            &mut length,
        )
    } < 0
    {
        let error = std::io::Error::last_os_error();
        unsafe { libc::close(fd) };
        return Err(format!("getsockopt(UTUN_OPT_IFNAME): {error}"));
    }
    let end = name
        .iter()
        .position(|byte| *byte == 0)
        .unwrap_or(name.len());
    let device = String::from_utf8_lossy(&name[..end]).to_string();
    Ok((fd, device))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips_the_utun_header() {
        let mut frame = 2u32.to_be_bytes().to_vec();
        frame.extend_from_slice(&[0x45, 0, 0, 20, 0, 0]);
        assert_eq!(strip_af(&frame).unwrap(), &[0x45, 0, 0, 20, 0, 0]);

        let mut v6 = 30u32.to_be_bytes().to_vec();
        v6.extend_from_slice(&[0x60, 0, 0, 0]);
        assert_eq!(strip_af(&v6).unwrap(), &[0x60, 0, 0, 0]);

        assert!(strip_af(&[0, 0, 0]).is_none());
        assert!(strip_af(&[0, 0, 0, 7, 0x45]).is_none());
    }

    #[test]
    fn derives_the_family_from_the_packet() {
        assert_eq!(packet_family(&[0x45, 0, 0, 0]), Some(AF_INET_DARWIN));
        assert_eq!(packet_family(&[0x60, 0, 0, 0]), Some(AF_INET6_DARWIN));
        assert_eq!(packet_family(&[]), None);
        assert_eq!(packet_family(&[0x10]), None);
    }
}
