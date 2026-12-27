//! Privileged half of Bamdad's desktop tunnel.
//!
//! Creating a TUN device and rewriting the default route needs root; the app
//! runs as the user. This helper does exactly that and nothing else: it opens
//! the device, installs the routes the tunnel needs, keeps the descriptor open
//! (closing it destroys the interface), and restores the original routing when
//! it is asked to stop.
//!
//! The app starts it through `pkexec` (or sudo) and, when a payload is given,
//! the helper hands the tun descriptor to that child as fd 3.
//!
//! Example:
//!   bamdad-tun-helper up --name bamdad0 --address 10.255.0.1/24 --mtu 1400 \
//!       --bypass 203.0.113.7/32 --state /run/bamdad-tun.bamdad0 \
//!       --exec /usr/bin/bamdad-tun2socks
use std::collections::HashSet;
use std::fs;
use std::io::Write;
use std::net::Ipv4Addr;
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

static STOP: AtomicBool = AtomicBool::new(false);

const DEV_NET_TUN: &str = "/dev/net/tun";
const TUNSETIFF: libc::c_ulong = 0x4004_54ca;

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
    "usage: bamdad-tun-helper up --name IFACE --address ADDR/PREFIX [--mtu N] \\
        [--address6 ADDR/PREFIX] [--no-ipv6] [--route CIDR]... [--bypass CIDR]... \
        [--dns ADDR]... \
        [--dns-method auto|resolved|file] \
        [--resolv-conf FILE] \
        [--state FILE] [--stop-file FILE] [--restart-file FILE] [--parent-pid PID] \
        [--uid UID] [--gid GID] [--no-default] \
        [--dns-relay-port PORT] [--relay-dns ADDR]... \
        [--payload-failure-file FILE] \
        [--exec PROGRAM [ARGS...]]
   bamdad-tun-helper down --state FILE

'up' configures a TUN device, routes the default through it, keeps the
descriptor open until SIGINT/SIGTERM or a stop file appears, then restores the
original routing."
        .to_string()
}

#[derive(Debug, Default)]
struct Options {
    name: String,
    address: String,
    address6: Option<String>,
    mtu: u16,
    bypass: Vec<String>,
    routes: Vec<String>,
    routes6: Vec<String>,
    dns: Vec<String>,
    dns_method: String,
    resolv: PathBuf,
    state: Option<PathBuf>,
    stop_file: Option<PathBuf>,
    restart_file: Option<PathBuf>,
    parent_pid: Option<i32>,
    uid: Option<u32>,
    gid: Option<u32>,
    no_default: bool,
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
            dns_method: "auto".to_string(),
            resolv: PathBuf::from("/etc/resolv.conf"),
            ..Default::default()
        };
        let mut rest = args.into_iter();
        while let Some(arg) = rest.next() {
            let value = |rest: &mut std::vec::IntoIter<String>| {
                rest.next()
                    .ok_or_else(|| format!("missing value for {arg}"))
            };
            match arg.as_str() {
                "--name" => options.name = value(&mut rest)?,
                "--address" => options.address = value(&mut rest)?,
                "--address6" => options.address6 = Some(value(&mut rest)?),
                "--no-ipv6" => options.address6 = None,
                "--mtu" => options.mtu = value(&mut rest)?.parse().map_err(|_| "bad --mtu")?,
                // Linux always routes the default through the tunnel; accept
                // the flag so every platform takes the same arguments.
                "--default" => {}
                "--bypass" => options.bypass.push(value(&mut rest)?),
                "--bypass-file" => read_bypass_file(&value(&mut rest)?, &mut options.bypass)?,
                "--route" => {
                    let route = value(&mut rest)?;
                    if route.contains(':') {
                        options.routes6.push(route);
                    } else {
                        options.routes.push(route);
                    }
                }
                "--route6" => options.routes6.push(value(&mut rest)?),
                "--dns" => options.dns.push(value(&mut rest)?),
                "--dns-method" => options.dns_method = value(&mut rest)?,
                "--resolv-conf" => options.resolv = PathBuf::from(value(&mut rest)?),
                "--state" => options.state = Some(PathBuf::from(value(&mut rest)?)),
                "--stop-file" => options.stop_file = Some(PathBuf::from(value(&mut rest)?)),
                "--restart-file" => options.restart_file = Some(PathBuf::from(value(&mut rest)?)),
                "--parent-pid" => {
                    options.parent_pid =
                        Some(value(&mut rest)?.parse().map_err(|_| "bad --parent-pid")?)
                }
                "--uid" => options.uid = Some(value(&mut rest)?.parse().map_err(|_| "bad --uid")?),
                "--gid" => options.gid = Some(value(&mut rest)?.parse().map_err(|_| "bad --gid")?),
                "--no-default" => options.no_default = true,
                "--control-file" => options.control_file = Some(PathBuf::from(value(&mut rest)?)),
                "--control-ack" => options.control_ack = Some(PathBuf::from(value(&mut rest)?)),
                "--dns-relay-port" => {
                    options.dns_relay_port = Some(
                        value(&mut rest)?
                            .parse()
                            .map_err(|_| "bad --dns-relay-port")?,
                    )
                }
                "--relay-dns" => options.relay_dns.push(value(&mut rest)?),
                "--payload-failure-file" => {
                    options.payload_failure_file = Some(PathBuf::from(value(&mut rest)?))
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

#[derive(Debug, Clone)]
struct DefaultRoute {
    via: Option<String>,
    dev: String,
}

fn route_args(
    ipv6: bool,
    operation: &str,
    cidr: &str,
    route: Option<&DefaultRoute>,
    device: &str,
) -> Vec<String> {
    let mut args = Vec::new();
    if ipv6 {
        args.push("-6".to_string());
    }
    args.push("route".to_string());
    args.push(operation.to_string());
    args.push(cidr.to_string());
    if let Some(route) = route {
        if let Some(via) = &route.via {
            args.push("via".to_string());
            args.push(via.clone());
        }
    }
    args.push("dev".to_string());
    args.push(
        route
            .map(|route| route.dev.clone())
            .unwrap_or_else(|| device.to_string()),
    );
    args
}

fn run_ip_owned(args: &[String]) -> Result<(), String> {
    let borrowed: Vec<&str> = args.iter().map(String::as_str).collect();
    run_ip(&borrowed)
}

fn up(options: Options) -> Result<(), String> {
    if options.name.is_empty() || options.address.is_empty() {
        return Err("--name and --address are required".to_string());
    }
    if !options.address.contains('/') {
        return Err("--address needs a prefix, e.g. 10.255.0.1/24".to_string());
    }
    if unsafe { libc::geteuid() } != 0 {
        return Err("must run as root".to_string());
    }

    let default = ip_output(&["route", "show", "default"]).ok();
    let default6 = ip_output(&["-6", "route", "show", "default"]).ok();
    let snapshot_default = default
        .as_deref()
        .and_then(|text| text.lines().next())
        .map(|line| line.trim().to_string());
    let snapshot_default6 = default6
        .as_deref()
        .and_then(|text| text.lines().next())
        .map(|line| line.trim().to_string());
    let split = !options.routes.is_empty() || !options.routes6.is_empty();

    let fd = open_tun(&options.name)?;
    let mut added: Vec<String> = Vec::new();
    let mut routed: Vec<String> = Vec::new();
    let mut extra_bypass: Vec<String> = Vec::new();
    let mut dns = DnsMethod::None;
    let mut child: Option<std::process::Child> = None;
    let mut fatal_error: Option<String> = None;
    let mut relay: Option<crate::dns_relay::DnsRelay> = None;
    let mut relay_routes: Vec<(bool, DefaultRoute)> = Vec::new();

    let setup = (|| -> Result<(), String> {
        run_ip(&["addr", "add", &options.address, "dev", &options.name])?;
        run_ip(&[
            "link",
            "set",
            "dev",
            &options.name,
            "mtu",
            &options.mtu.to_string(),
            "up",
        ])?;

        // Full tunnels capture IPv6 with a default route so hosts with IPv6
        // connectivity cannot bypass the tunnel. Split tunnels leave the
        // default alone and only add the requested IPv6 prefixes.
        if !split {
            if !options.no_default {
                if let Some(address6) = &options.address6 {
                    if run_ip(&["-6", "addr", "add", address6, "dev", &options.name]).is_ok() {
                        run_ip(&["-6", "route", "replace", "default", "dev", &options.name])?;
                    } else if snapshot_default6.is_some() {
                        return Err(format!(
                            "could not capture IPv6 with address {address6} while the host has an IPv6 default route"
                        ));
                    } else {
                        eprintln!("bamdad-tun-helper: ignoring IPv6 address {address6}; host has no IPv6 default route");
                    }
                }
            }
        } else if !options.routes6.is_empty() {
            let Some(address6) = &options.address6 else {
                return Err("IPv6 split routes requested while IPv6 is disabled".to_string());
            };
            run_ip(&["-6", "addr", "add", address6, "dev", &options.name]).map_err(|error| {
                format!("could not assign IPv6 address {address6} for split routes: {error}")
            })?;
        }

        let gateway = snapshot_default.as_deref().and_then(parse_default);
        let gateway6 = snapshot_default6.as_deref().and_then(parse_default);
        if !split {
            let mut bypass4 = Vec::new();
            let mut bypass6 = Vec::new();
            for cidr in &options.bypass {
                if cidr.contains(':') {
                    bypass6.push(cidr.clone());
                } else {
                    bypass4.push(cidr.clone());
                }
            }
            if !bypass4.is_empty() {
                let route = gateway.as_ref().ok_or_else(|| {
                    "could not determine the physical IPv4 gateway for bypass routes".to_string()
                })?;
                add_bypass_routes(&bypass4, route, false, &mut added)?;
            }
            if !bypass6.is_empty() {
                let route = gateway6.as_ref().ok_or_else(|| {
                    "could not determine the physical IPv6 gateway for bypass routes".to_string()
                })?;
                add_bypass_routes(&bypass6, route, true, &mut added)?;
            }
            if !options.no_default {
                run_ip(&["route", "replace", "default", "dev", &options.name])?;
            }
        } else {
            for cidr in crate::cidr::subtract_routes(&options.routes, &options.bypass)? {
                run_ip(&["route", "replace", &cidr, "dev", &options.name])?;
                routed.push(cidr);
            }
            for cidr in crate::cidr::subtract_routes(&options.routes6, &options.bypass)? {
                run_ip(&["-6", "route", "replace", &cidr, "dev", &options.name])?;
                routed.push(cidr);
            }
        }

        if !split {
            dns = apply_dns(
                &options.name,
                &options.dns,
                &options.dns_method,
                &options.resolv,
            )?;
        }

        // The loopback DNS relay must leave through the physical link. In a
        // full tunnel the original default route was replaced, so install a
        // high-metric physical default that only sockets bound to that device
        // (SO_BINDTODEVICE) select. Ordinary traffic still takes the metric-0
        // TUN default, and the route is removed on stop/recovery.
        if let Some(port) = options.dns_relay_port {
            if !split {
                if let Some(route) = snapshot_default.as_deref().and_then(parse_default) {
                    add_relay_default(false, &route)?;
                    relay_routes.push((false, route));
                }
                if let Some(route) = snapshot_default6.as_deref().and_then(parse_default) {
                    add_relay_default(true, &route)?;
                    relay_routes.push((true, route));
                }
            }
            let dev4 = snapshot_default
                .as_deref()
                .and_then(parse_default)
                .map(|route| route.dev);
            let dev6 = snapshot_default6
                .as_deref()
                .and_then(parse_default)
                .map(|route| route.dev);
            let binding = crate::dns_relay::RelayBinding {
                dev4,
                dev6,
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

        // Spawn the payload before publishing the ready state file so the app
        // never needs a fixed settle sleep after seeing the helper as ready.
        if !options.exec.is_empty() {
            child = Some(spawn_payload(
                &options.exec,
                fd,
                &options.name,
                options.uid,
                options.gid,
            )?);
        }

        if let Some(path) = &options.state {
            write_state(
                path,
                snapshot_default.as_deref(),
                snapshot_default6.as_deref(),
                &added,
                &routed,
                &dns,
                &options.resolv,
                &options.name,
                &relay_routes,
            )?;
        }
        Ok(())
    })();

    let cleanup = |child: &mut Option<std::process::Child>, dns: &DnsMethod, added: &[String]| {
        if let Some(mut child) = child.take() {
            stop_payload(&mut child);
        }
        restore_dns(&options.name, dns, &options.resolv);
        restore(
            snapshot_default.as_deref(),
            snapshot_default6.as_deref(),
            added,
        );
    };
    if let Err(error) = setup {
        drop(relay.take());
        cleanup(&mut child, &dns, &added);
        delete_relay_routes(&relay_routes);
        if let Some(path) = &options.state {
            let _ = fs::remove_file(path);
        }
        unsafe { libc::close(fd) };
        return Err(error);
    }
    match &dns {
        DnsMethod::Resolved => println!("dns: systemd-resolved"),
        DnsMethod::File { .. } => println!("dns: {} (backup kept)", options.resolv.display()),
        DnsMethod::None => println!("dns: not configured"),
    }

    println!("ready {}", options.name);
    let _ = std::io::stdout().flush();
    let mut applied_control = String::new();
    let gateway = snapshot_default.as_deref().and_then(parse_default);
    let gateway6 = snapshot_default6.as_deref().and_then(parse_default);

    while !STOP.load(Ordering::SeqCst) {
        if let Err(error) = apply_control(
            &options,
            gateway.as_ref(),
            gateway6.as_ref(),
            &mut added,
            &mut routed,
            &mut extra_bypass,
            &mut dns,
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
                        // Drop old sidecar control markers before the new
                        // payload starts writing its own server-pushed state.
                        if let Some(control) = &options.control_file {
                            let _ = fs::remove_file(control);
                        }
                        if let Some(ack) = &options.control_ack {
                            let _ = fs::remove_file(ack);
                        }
                        match spawn_payload(&argv, fd, &options.name, options.uid, options.gid) {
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
            match spawn_payload(&options.exec, fd, &options.name, options.uid, options.gid) {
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
        // If the app that started us disappeared, tear the tunnel down instead
        // of leaving the machine with routes into a dead device.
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

    restore_dns(&options.name, &dns, &options.resolv);
    restore(
        snapshot_default.as_deref(),
        snapshot_default6.as_deref(),
        &added,
    );
    delete_relay_routes(&relay_routes);
    if let Some(path) = &options.stop_file {
        let _ = fs::remove_file(path);
    }
    if let Some(path) = &options.state {
        let _ = fs::remove_file(path);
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
    let mut default = None;
    let mut default6 = None;
    let mut added = Vec::new();
    let mut routed: Vec<String> = Vec::new();
    let mut dns_value = String::new();
    let mut resolv = PathBuf::from("/etc/resolv.conf");
    let mut iface = String::new();
    let mut relay_routes: Vec<(bool, DefaultRoute)> = Vec::new();
    for line in text.lines() {
        if let Some(value) = line.strip_prefix("default=") {
            default = Some(value.to_string()).filter(|value| !value.is_empty());
        } else if let Some(value) = line.strip_prefix("default6=") {
            default6 = Some(value.to_string()).filter(|value| !value.is_empty());
        } else if let Some(value) = line.strip_prefix("relay4=") {
            if let Some((via, dev)) = value.split_once('|') {
                relay_routes.push((
                    false,
                    DefaultRoute {
                        via: (!via.is_empty()).then(|| via.to_string()),
                        dev: dev.to_string(),
                    },
                ));
            }
        } else if let Some(value) = line.strip_prefix("relay6=") {
            if let Some((via, dev)) = value.split_once('|') {
                relay_routes.push((
                    true,
                    DefaultRoute {
                        via: (!via.is_empty()).then(|| via.to_string()),
                        dev: dev.to_string(),
                    },
                ));
            }
        } else if let Some(value) = line.strip_prefix("bypass=") {
            added.push(value.to_string());
        } else if let Some(value) = line.strip_prefix("route=") {
            routed.push(value.to_string());
        } else if let Some(value) = line.strip_prefix("dns=") {
            dns_value = value.to_string();
        } else if let Some(value) = line.strip_prefix("resolv=") {
            resolv = PathBuf::from(value);
        } else if let Some(value) = line.strip_prefix("iface=") {
            iface = value.to_string();
        }
    }
    let dns = match dns_value.as_str() {
        "resolved" => DnsMethod::Resolved,
        "file" => {
            let target = resolv_target(&resolv);
            let backup = PathBuf::from(format!("{}.bamdad-backup", target.display()));
            let had_original = backup.exists();
            DnsMethod::File {
                backup,
                target,
                had_original,
            }
        }
        _ => DnsMethod::None,
    };
    if !iface.is_empty() {
        restore_dns(&iface, &dns, &resolv);
    }
    for cidr in &routed {
        if cidr.contains(':') {
            let _ = run_ip(&["-6", "route", "del", cidr]);
        } else {
            let _ = run_ip(&["route", "del", cidr]);
        }
    }
    restore(default.as_deref(), default6.as_deref(), &added);
    delete_relay_routes(&relay_routes);
    let _ = fs::remove_file(&path);
    println!("stopped");
    Ok(())
}

fn restore(default: Option<&str>, default6: Option<&str>, added: &[String]) {
    if let Some(line) = default {
        match parse_default(line) {
            Some(route) => {
                if let Err(error) =
                    run_ip_owned(&route_args(false, "replace", "default", Some(&route), ""))
                {
                    eprintln!("bamdad-tun-helper: could not restore IPv4 default route: {error}");
                }
            }
            None => {
                eprintln!("bamdad-tun-helper: could not parse saved IPv4 default route: {line}")
            }
        }
    } else {
        // No default route existed before: remove the one we added.
        let _ = run_ip(&["route", "del", "default"]);
    }
    match default6 {
        Some(line) => match parse_default(line) {
            Some(route) => {
                if let Err(error) =
                    run_ip_owned(&route_args(true, "replace", "default", Some(&route), ""))
                {
                    eprintln!("bamdad-tun-helper: could not restore IPv6 default route: {error}");
                }
            }
            None => {
                eprintln!("bamdad-tun-helper: could not parse saved IPv6 default route: {line}")
            }
        },
        None => {
            let _ = run_ip(&["-6", "route", "del", "default"]);
        }
    }
    delete_routes(added);
}

fn delete_routes(routes: &[String]) {
    let mut routes4 = Vec::new();
    let mut routes6 = Vec::new();
    for cidr in routes {
        if cidr.contains(':') {
            routes6.push(cidr.clone());
        } else {
            routes4.push(cidr.clone());
        }
    }
    delete_routes_family(&routes4, false);
    delete_routes_family(&routes6, true);
}

fn delete_routes_family(routes: &[String], ipv6: bool) {
    if routes.is_empty() {
        return;
    }
    let mut script = String::new();
    for cidr in routes {
        script.push_str(&format!("route del {cidr}\n"));
    }
    let mut command = Command::new(ip_binary());
    if ipv6 {
        command.args(["-6", "-batch", "-"]);
    } else {
        command.args(["-batch", "-"]);
    }
    let mut child = match command
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    {
        Ok(child) => child,
        Err(_) => return,
    };
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(script.as_bytes());
    }
    let ok = child.wait().map(|status| status.success()).unwrap_or(false);
    if !ok {
        for cidr in routes {
            if ipv6 {
                let _ = run_ip(&["-6", "route", "del", cidr]);
            } else {
                let _ = run_ip(&["route", "del", cidr]);
            }
        }
    }
}

/// How DNS was pointed at the tunnel.
enum DnsMethod {
    /// systemd-resolved: per-link servers plus a routing domain.
    Resolved,
    /// Plain `/etc/resolv.conf` rewrite with the original kept next to it.
    File {
        backup: PathBuf,
        target: PathBuf,
        had_original: bool,
    },
    /// No DNS configured (empty server list).
    None,
}

fn resolv_target(resolv: &std::path::Path) -> PathBuf {
    // /etc/resolv.conf is commonly a symlink into /run or NetworkManager.
    // Rewrite the link target and keep the link intact so restore puts the
    // original file back instead of replacing the symlink itself.
    fs::canonicalize(resolv).unwrap_or_else(|_| resolv.to_path_buf())
}

fn resolvectl_binary() -> Option<&'static str> {
    ["/usr/bin/resolvectl", "/bin/resolvectl"]
        .into_iter()
        .find(|candidate| std::path::Path::new(candidate).exists())
}

fn apply_dns(
    iface: &str,
    servers: &[String],
    method: &str,
    resolv: &std::path::Path,
) -> Result<DnsMethod, String> {
    if servers.is_empty() {
        return Ok(DnsMethod::None);
    }

    if method != "file" {
        if let Some(method) = apply_dns_resolved(iface, servers) {
            return Ok(method);
        }
        if method == "resolved" {
            return Err("systemd-resolved is not usable here".to_string());
        }
    }

    apply_dns_file(servers, resolv)
}

fn apply_dns_resolved(iface: &str, servers: &[String]) -> Option<DnsMethod> {
    let Some(resolvectl) = resolvectl_binary() else {
        return None;
    };
    let ok = Command::new(resolvectl)
        .arg("dns")
        .arg(iface)
        .args(servers)
        .output()
        .map(|output| output.status.success())
        .unwrap_or(false);
    if !ok {
        return None;
    }
    let routed = Command::new(resolvectl)
        .args(["domain", iface, "~."])
        .output()
        .map(|output| output.status.success())
        .unwrap_or(false);
    if routed {
        Some(DnsMethod::Resolved)
    } else {
        let _ = Command::new(resolvectl).args(["revert", iface]).output();
        None
    }
}

fn apply_dns_file(servers: &[String], resolv: &std::path::Path) -> Result<DnsMethod, String> {
    let target = resolv_target(resolv);
    let backup = PathBuf::from(format!("{}.bamdad-backup", target.display()));
    let had_original = match fs::read(&target) {
        Ok(existing) => {
            fs::write(&backup, existing)
                .map_err(|error| format!("could not back up {}: {error}", target.display()))?;
            true
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            let _ = fs::remove_file(&backup);
            false
        }
        Err(error) => {
            return Err(format!("could not read {}: {error}", target.display()));
        }
    };
    let body = format!(
        "# generated by bamdad-tun-helper\n{}\n",
        servers
            .iter()
            .map(|server| format!("nameserver {server}"))
            .collect::<Vec<_>>()
            .join("\n")
    );
    if let Err(error) = fs::write(&target, body) {
        if had_original {
            let _ = fs::rename(&backup, &target);
        } else {
            let _ = fs::remove_file(&target);
            let _ = fs::remove_file(&backup);
        }
        return Err(format!("could not update {}: {error}", target.display()));
    }
    Ok(DnsMethod::File {
        backup,
        target,
        had_original,
    })
}

fn restore_dns(iface: &str, method: &DnsMethod, _resolv: &std::path::Path) {
    match method {
        DnsMethod::Resolved => {
            if let Some(resolvectl) = resolvectl_binary() {
                let _ = Command::new(resolvectl).args(["revert", iface]).output();
            }
        }
        DnsMethod::File {
            backup,
            target,
            had_original,
        } => {
            if *had_original {
                if let Err(error) = fs::rename(backup, target) {
                    eprintln!(
                        "bamdad-tun-helper: could not restore {}: {error}",
                        target.display()
                    );
                }
            } else {
                let _ = fs::remove_file(target);
                let _ = fs::remove_file(backup);
            }
        }
        DnsMethod::None => {}
    }
}

fn parse_default(line: &str) -> Option<DefaultRoute> {
    let mut via = None;
    let mut dev = None;
    let mut parts = line.split_whitespace();
    while let Some(part) = parts.next() {
        match part {
            "via" => via = Some(parts.next()?.to_string()),
            "dev" => dev = Some(parts.next()?.to_string()),
            _ => {}
        }
    }
    Some(DefaultRoute { via, dev: dev? })
}

const RELAY_ROUTE_METRIC: u32 = 60_000;

fn relay_route_args(ipv6: bool, operation: &str, route: &DefaultRoute) -> Vec<String> {
    let mut args = Vec::new();
    if ipv6 {
        args.push("-6".to_string());
    }
    args.push("route".to_string());
    args.push(operation.to_string());
    args.push("default".to_string());
    if let Some(via) = &route.via {
        args.push("via".to_string());
        args.push(via.clone());
    }
    args.extend([
        "dev".to_string(),
        route.dev.clone(),
        "metric".to_string(),
        RELAY_ROUTE_METRIC.to_string(),
    ]);
    args
}

fn add_relay_default(ipv6: bool, route: &DefaultRoute) -> Result<(), String> {
    run_ip_owned(&relay_route_args(ipv6, "add", route))
        .map_err(|error| format!("physical DNS relay route: {error}"))
}

fn delete_relay_routes(routes: &[(bool, DefaultRoute)]) {
    for (ipv6, route) in routes.iter().rev() {
        let _ = run_ip_owned(&relay_route_args(*ipv6, "del", route));
    }
}

fn write_state(
    path: &PathBuf,
    default: Option<&str>,
    default6: Option<&str>,
    added: &[String],
    routed: &[String],
    dns: &DnsMethod,
    resolv: &std::path::Path,
    iface: &str,
    relay_routes: &[(bool, DefaultRoute)],
) -> Result<(), String> {
    let mut text = String::new();
    text.push_str(&format!("default={}\n", default.unwrap_or("")));
    text.push_str(&format!("default6={}\n", default6.unwrap_or("")));
    for (ipv6, route) in relay_routes {
        let key = if *ipv6 { "relay6" } else { "relay4" };
        text.push_str(&format!(
            "{key}={}|{}\n",
            route.via.as_deref().unwrap_or(""),
            route.dev
        ));
    }
    for cidr in added {
        text.push_str(&format!("bypass={cidr}\n"));
    }
    for cidr in routed {
        text.push_str(&format!("route={cidr}\n"));
    }
    text.push_str(&format!("iface={iface}\n"));
    text.push_str(&format!("resolv={}\n", resolv.display()));
    text.push_str(&format!(
        "dns={}\n",
        match dns {
            DnsMethod::Resolved => "resolved",
            DnsMethod::File { .. } => "file",
            DnsMethod::None => "none",
        }
    ));
    fs::write(path, text).map_err(|error| format!("state file: {error}"))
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

fn update_state_dns(path: &std::path::Path, dns: &DnsMethod) {
    let value = match dns {
        DnsMethod::Resolved => "resolved",
        DnsMethod::File { .. } => "file",
        DnsMethod::None => "none",
    };
    let Ok(text) = fs::read_to_string(path) else {
        return;
    };
    let mut lines: Vec<String> = text
        .lines()
        .filter(|line| !line.starts_with("dns="))
        .map(ToOwned::to_owned)
        .collect();
    lines.push(format!("dns={value}"));
    let _ = fs::write(path, format!("{}\n", lines.join("\n")));
}

fn open_tun(name: &str) -> Result<i32, String> {
    let cpath = std::ffi::CString::new(DEV_NET_TUN).map_err(|error| error.to_string())?;
    let fd = unsafe { libc::open(cpath.as_ptr(), libc::O_RDWR | libc::O_CLOEXEC) };
    if fd < 0 {
        return Err(format!(
            "open {DEV_NET_TUN}: {} (is /dev/net/tun available?)",
            std::io::Error::last_os_error()
        ));
    }

    let mut request: libc::ifreq = unsafe { std::mem::zeroed() };
    let bytes = name.as_bytes();
    if bytes.len() >= libc::IFNAMSIZ {
        unsafe { libc::close(fd) };
        return Err(format!("interface name too long: {name}"));
    }
    for (slot, byte) in request.ifr_name.iter_mut().zip(bytes) {
        *slot = *byte as libc::c_char;
    }
    request.ifr_ifru.ifru_flags = (libc::IFF_TUN | libc::IFF_NO_PI) as libc::c_short;
    if unsafe { libc::ioctl(fd, TUNSETIFF, &mut request) } < 0 {
        let error = std::io::Error::last_os_error();
        unsafe { libc::close(fd) };
        return Err(format!("TUNSETIFF {name}: {error}"));
    }
    Ok(fd)
}

fn cidr_matches(left: &str, right: &str) -> bool {
    fn parsed(value: &str) -> Option<(std::net::IpAddr, u8)> {
        let (address, prefix) = value.split_once('/')?;
        Some((address.parse().ok()?, prefix.parse().ok()?))
    }
    matches!((parsed(left), parsed(right)), (Some(a), Some(b)) if a == b)
}

fn interface_global_addresses(name: &str, ipv6: bool) -> Result<Vec<String>, String> {
    let family = if ipv6 { "-6" } else { "-4" };
    let keyword = if ipv6 { "inet6" } else { "inet" };
    let output = ip_output(&[family, "-o", "addr", "show", "dev", name])?;
    let mut addresses = Vec::new();
    for line in output.lines() {
        let fields: Vec<&str> = line.split_whitespace().collect();
        let global = fields
            .windows(2)
            .any(|pair| pair[0] == "scope" && pair[1] == "global");
        if !global {
            continue;
        }
        if let Some(index) = fields.iter().position(|field| *field == keyword) {
            if let Some(cidr) = fields.get(index + 1) {
                addresses.push((*cidr).to_string());
            }
        }
    }
    Ok(addresses)
}

/// Swap a tunnel address without ever dropping the interface's last address.
/// Linux flushes all routes on the device when its last address is removed, so
/// native reconnects must add the pushed address before deleting the old one.
fn replace_interface_address(name: &str, address: &str, ipv6: bool) -> Result<(), String> {
    let family = if ipv6 { "-6" } else { "-4" };
    let old = interface_global_addresses(name, ipv6)?;
    run_ip(&[family, "addr", "replace", address, "dev", name])?;
    for cidr in old {
        if !cidr_matches(&cidr, address) {
            let _ = run_ip(&[family, "addr", "del", &cidr, "dev", name]);
        }
    }
    Ok(())
}

fn apply_control(
    options: &Options,
    gateway: Option<&DefaultRoute>,
    gateway6: Option<&DefaultRoute>,
    added: &mut Vec<String>,
    routed: &mut Vec<String>,
    extra_bypass: &mut Vec<String>,
    dns: &mut DnsMethod,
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
        // A reconnect that re-emits identical TUN settings still needs a fresh
        // acknowledgement; the sidecar removes the ack file before waiting.
        if let Some(ack) = &options.control_ack {
            fs::write(ack, b"ok\n").map_err(|error| format!("write ack: {error}"))?;
        }
        return Ok(());
    }
    let mut control_dns: Vec<String> = Vec::new();
    let mut existing4: Option<HashSet<String>> = None;
    let mut existing6: Option<HashSet<String>> = None;
    // Remember bypasses added through earlier control updates. The OpenVPN
    // sidecar rewrites the control file on each connect without those lines,
    // so losing them would re-capture the new server endpoint in split mode.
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
    let split = !options.routes.is_empty() || !options.routes6.is_empty();
    let desired_split = if split {
        let mut bypass = options.bypass.clone();
        for cidr in extra_bypass.iter() {
            if !bypass.iter().any(|entry| entry == cidr) {
                bypass.push(cidr.clone());
            }
        }
        let desired4 = crate::cidr::subtract_routes(&options.routes, &bypass)?;
        let desired6 = crate::cidr::subtract_routes(&options.routes6, &bypass)?;
        Some(
            desired4
                .into_iter()
                .chain(desired6)
                .collect::<Vec<String>>(),
        )
    } else {
        None
    };
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((command, argument)) = line.split_once(char::is_whitespace) else {
            return Err(format!("bad control line: {line}"));
        };
        let argument = argument.trim();
        match command {
            // The server pushes the tunnel address after the TUN already
            // exists. Replace the placeholder in that address family only so
            // dual-stack pushes keep both addresses and routes alive.
            "replace-addr" => {
                let address = argument.split_whitespace().next().unwrap_or(argument);
                if !address.contains('/') {
                    return Err(format!("bad address: {address}"));
                }
                if address.contains(':') {
                    replace_interface_address(&options.name, address, true)?;
                    run_ip(&["link", "set", "dev", &options.name, "up"])?;
                    if !split && !options.no_default {
                        // Keep the tunnel default present across the address
                        // swap so a reconnect never opens a leak gap.
                        run_ip(&["-6", "route", "replace", "default", "dev", &options.name])?;
                    }
                } else {
                    replace_interface_address(&options.name, address, false)?;
                    run_ip(&["link", "set", "dev", &options.name, "up"])?;
                    if !split && !options.no_default {
                        run_ip(&["route", "replace", "default", "dev", &options.name])?;
                    }
                }
            }
            "mtu" => {
                run_ip(&["link", "set", "dev", &options.name, "mtu", argument])?;
            }
            "route" => {
                // The helper already installed the configured split routes or
                // the full-tunnel default route along with physical bypass
                // routes. Server-pushed routes must not widen a split tunnel
                // or replace a bypass route. Only the standalone
                // --no-default mode needs them, and still subtracts bypasses.
                if split || !options.no_default {
                    continue;
                }
                let mut bypass = options.bypass.clone();
                for cidr in extra_bypass.iter() {
                    if !bypass.iter().any(|entry| entry == cidr) {
                        bypass.push(cidr.clone());
                    }
                }
                for effective in crate::cidr::subtract_routes(&[argument.to_string()], &bypass)? {
                    let ipv6 = effective.contains(':');
                    let operation_args = if ipv6 {
                        vec![
                            "-6",
                            "route",
                            "replace",
                            effective.as_str(),
                            "dev",
                            &options.name,
                        ]
                    } else {
                        vec!["route", "replace", effective.as_str(), "dev", &options.name]
                    };
                    run_ip(&operation_args)?;
                    if let Some(state) = &options.state {
                        append_state_line(state, &format!("route={effective}"));
                    }
                }
            }
            "bypass" => {
                // A profile added while connected may need its server endpoint
                // kept on the physical route so an isolated probe can reach it.
                // Split tunnels reconcile after this loop and subtract the new
                // bypass from their routed prefixes.
                if split {
                    continue;
                }
                let cidr = argument.split_whitespace().next().unwrap_or(argument);
                if cidr.is_empty() || added.iter().any(|entry| entry == cidr) {
                    continue;
                }
                let ipv6 = cidr.contains(':');
                let key = crate::cidr::prefix_key(cidr);
                let cache = if ipv6 { &mut existing6 } else { &mut existing4 };
                if let Some(key) = &key {
                    let existing = cache.get_or_insert_with(|| existing_route_prefixes(ipv6));
                    if existing.contains(key) {
                        continue;
                    }
                }
                let Some(route) = (if ipv6 { gateway6 } else { gateway }) else {
                    return Err(format!("no physical gateway for bypass {cidr}"));
                };
                run_ip_owned(&route_args(ipv6, "replace", cidr, Some(route), ""))?;
                if let (Some(cache), Some(key)) = (cache.as_mut(), key) {
                    cache.insert(key);
                }
                added.push(cidr.to_string());
                if let Some(state) = &options.state {
                    append_state_line(state, &format!("bypass={cidr}"));
                }
            }
            "dns" => {
                // Split tunnels leave system DNS untouched.
                if split {
                    continue;
                }
                let server = argument.split_whitespace().next().unwrap_or("");
                if !server.is_empty() {
                    control_dns.push(server.to_string());
                }
            }
            other => return Err(format!("unknown control command: {other}")),
        }
    }
    if let Some(desired) = desired_split {
        for old in routed.iter() {
            if !desired.contains(old) {
                let _ = if old.contains(':') {
                    run_ip(&["-6", "route", "del", old])
                } else {
                    run_ip(&["route", "del", old])
                };
            }
        }
        for cidr in &desired {
            if !routed.contains(cidr) {
                if cidr.contains(':') {
                    run_ip(&["-6", "route", "replace", cidr, "dev", &options.name])?;
                } else {
                    run_ip(&["route", "replace", cidr, "dev", &options.name])?;
                }
            }
        }
        *routed = desired;
        if let Some(state) = &options.state {
            crate::state::replace_lines(state, "route", routed);
        }
    }
    if !control_dns.is_empty() {
        // Native OpenVPN can push its own DNS servers after connect. Restore
        // the original resolver state first, then apply the pushed list so
        // teardown still returns to the pre-tunnel DNS configuration.
        restore_dns(&options.name, dns, &options.resolv);
        match apply_dns(
            &options.name,
            &control_dns,
            &options.dns_method,
            &options.resolv,
        ) {
            Ok(updated) => {
                *dns = updated;
                if let Some(state) = &options.state {
                    update_state_dns(state, dns);
                }
            }
            Err(error) => return Err(format!("control DNS failed: {error}")),
        }
    }
    *last = text;
    if let Some(ack) = &options.control_ack {
        fs::write(ack, b"ok\n").map_err(|error| format!("write ack: {error}"))?;
    }
    Ok(())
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
/// its core child. SIGKILL alone would orphan the core and leave it holding a
/// duplicate TUN descriptor.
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
    let helper_pid = std::process::id() as libc::pid_t;
    let mut command = Command::new(&argv[0]);
    unsafe {
        command
            .args(&argv[1..])
            .stdin(Stdio::null())
            .stdout(Stdio::inherit())
            .stderr(Stdio::inherit())
            .env("BAMDAD_TUN_FD", "3")
            .env("BAMDAD_TUN_NAME", tun_name)
            // Move the tun descriptor to fd 3. CLOEXEC is cleared by the dup.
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
                // If the privileged helper dies abruptly, close the duplicated
                // TUN descriptor with the sidecar instead of leaving an orphaned
                // tun2socks owning bamdad0 and the default route.
                if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                if libc::getppid() != helper_pid {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::Other,
                        "helper exited during payload spawn",
                    ));
                }
                Ok(())
            });
    }
    command
        .spawn()
        .map_err(|error| format!("spawn {}: {error}", argv[0]))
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

fn ip_binary() -> &'static str {
    for candidate in ["/usr/sbin/ip", "/sbin/ip", "/usr/bin/ip", "/bin/ip"] {
        if std::path::Path::new(candidate).exists() {
            return candidate;
        }
    }
    "ip"
}

/// Installs the bypass routes in one `ip -batch` process. Country profiles
/// carry thousands of prefixes; spawning one `ip` per prefix dominates the
/// connect time. A failed batch falls back to individual calls so the first
/// real error is still reported, and every route actually changed is recorded
/// so the caller can roll it back.
fn existing_route_prefixes(ipv6: bool) -> HashSet<String> {
    let args: Vec<&str> = if ipv6 {
        vec!["-6", "-o", "route", "show", "table", "main"]
    } else {
        vec!["-o", "route", "show", "table", "main"]
    };
    let Ok(output) = ip_output(&args) else {
        return HashSet::new();
    };
    let default = if ipv6 { "::/0" } else { "0.0.0.0/0" };
    let mut prefixes = HashSet::new();
    for line in output.lines() {
        let mut tokens = line.split_whitespace();
        let Some(first) = tokens.next() else {
            continue;
        };
        let candidate = if first == "default" {
            Some(default.to_string())
        } else if matches!(
            first,
            "blackhole"
                | "unreachable"
                | "prohibit"
                | "throw"
                | "local"
                | "broadcast"
                | "anycast"
                | "unicast"
                | "multicast"
                | "nat"
        ) {
            match tokens.next() {
                Some("default") => Some(default.to_string()),
                Some(token) => crate::cidr::prefix_key(token),
                None => None,
            }
        } else {
            crate::cidr::prefix_key(first)
        };
        if let Some(candidate) = candidate {
            prefixes.insert(candidate);
        }
    }
    prefixes
}

fn add_bypass_routes(
    bypass: &[String],
    route: &DefaultRoute,
    ipv6: bool,
    added: &mut Vec<String>,
) -> Result<(), String> {
    if bypass.is_empty() {
        return Ok(());
    }
    // A connected or static route already covering this exact prefix must not
    // be replaced and then deleted on teardown. Leave existing routes alone so
    // stopping the tunnel never removes the host's LAN/static routing.
    let existing = existing_route_prefixes(ipv6);
    let mut keys = HashSet::new();
    let mut selected = Vec::new();
    let mut skipped = 0usize;
    for cidr in bypass {
        let key = crate::cidr::prefix_key(cidr).unwrap_or_else(|| cidr.clone());
        if existing.contains(&key) || !keys.insert(key) {
            skipped += 1;
            continue;
        }
        selected.push(cidr.clone());
    }
    if skipped > 0 {
        eprintln!("bamdad-tun-helper: kept {skipped} existing bypass route(s) untouched");
    }
    if selected.is_empty() {
        return Ok(());
    }
    let mut script = String::new();
    for cidr in &selected {
        let args = route_args(ipv6, "replace", cidr, Some(route), "");
        script.push_str(&args.join(" "));
        script.push('\n');
    }
    let mut command = Command::new(ip_binary());
    if ipv6 {
        command.args(["-6", "-batch", "-"]);
    } else {
        command.args(["-batch", "-"]);
    }
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|error| format!("ip -batch: {error}"))?;
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(script.as_bytes());
    }
    let output = child
        .wait_with_output()
        .map_err(|error| format!("ip -batch: {error}"))?;
    if output.status.success() {
        added.extend(selected);
        return Ok(());
    }
    for cidr in selected {
        run_ip_owned(&route_args(ipv6, "replace", &cidr, Some(route), ""))?;
        added.push(cidr);
    }
    Ok(())
}

fn run_ip(args: &[&str]) -> Result<(), String> {
    let output = Command::new(ip_binary())
        .args(args)
        .output()
        .map_err(|error| format!("ip {}: {error}", args.join(" ")))?;
    if !output.status.success() {
        return Err(format!(
            "ip {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    Ok(())
}

fn ip_output(args: &[&str]) -> Result<String, String> {
    let output = Command::new(ip_binary())
        .args(args)
        .output()
        .map_err(|error| format!("ip {}: {error}", args.join(" ")))?;
    if !output.status.success() {
        return Err(String::from_utf8_lossy(&output.stderr).trim().to_string());
    }
    Ok(String::from_utf8_lossy(&output.stdout).to_string())
}

#[allow(dead_code)]
fn parse_cidr(value: &str) -> Option<(Ipv4Addr, u8)> {
    let (addr, prefix) = value.split_once('/')?;
    Some((addr.parse().ok()?, prefix.parse().ok()?))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn address_cidr_comparison_normalizes_forms() {
        assert!(cidr_matches("10.8.0.2/24", "10.8.0.2/24"));
        assert!(cidr_matches("fd00:0::2/64", "fd00::2/64"));
        assert!(!cidr_matches("10.255.0.1/24", "10.8.0.2/24"));
        assert!(!cidr_matches("10.8.0.2/24", "10.8.0.2/32"));
        assert!(!cidr_matches("bad", "10.8.0.2/24"));
    }

    #[test]
    fn parses_on_link_default_routes() {
        let route = parse_default("default dev ppp0 proto static metric 100").unwrap();
        assert_eq!(route.via, None);
        assert_eq!(route.dev, "ppp0");
        let args = route_args(false, "replace", "default", Some(&route), "");
        assert_eq!(args, vec!["route", "replace", "default", "dev", "ppp0"]);
    }

    #[test]
    fn dns_file_restore_handles_existing_and_missing_original() {
        let base =
            std::env::temp_dir().join(format!("bamdad-helper-dns-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();
        let existing = base.join("resolv.conf");
        fs::write(&existing, "nameserver 192.0.2.53\n").unwrap();
        let dns = apply_dns_file(&["203.0.113.53".to_string()], &existing).unwrap();
        assert!(fs::read_to_string(&existing)
            .unwrap()
            .contains("nameserver 203.0.113.53"));
        restore_dns("bamdad0", &dns, &existing);
        assert_eq!(
            fs::read_to_string(&existing).unwrap(),
            "nameserver 192.0.2.53\n"
        );
        assert!(!PathBuf::from(format!("{}.bamdad-backup", existing.display())).exists());

        let absent = base.join("absent-resolv.conf");
        let dns = apply_dns_file(&["203.0.113.53".to_string()], &absent).unwrap();
        assert!(absent.exists());
        restore_dns("bamdad0", &dns, &absent);
        assert!(!absent.exists());
        assert!(!PathBuf::from(format!("{}.bamdad-backup", absent.display())).exists());
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn relay_default_route_uses_high_metric_and_physical_gateway() {
        let route = parse_default("default via 192.0.2.1 dev eth0 proto dhcp").unwrap();
        assert_eq!(
            relay_route_args(false, "add", &route),
            vec![
                "route",
                "add",
                "default",
                "via",
                "192.0.2.1",
                "dev",
                "eth0",
                "metric",
                "60000"
            ]
        );
        let onlink = parse_default("default dev ppp0").unwrap();
        assert_eq!(
            relay_route_args(true, "del", &onlink),
            vec!["-6", "route", "del", "default", "dev", "ppp0", "metric", "60000"]
        );
    }

    #[test]
    fn parses_gateway_default_routes() {
        let route = parse_default("default via 192.0.2.1 dev eth0 proto dhcp").unwrap();
        assert_eq!(route.via.as_deref(), Some("192.0.2.1"));
        assert_eq!(route.dev, "eth0");
        let args = route_args(true, "replace", "203.0.113.0/24", Some(&route), "");
        assert_eq!(
            args,
            vec![
                "-6",
                "route",
                "replace",
                "203.0.113.0/24",
                "via",
                "192.0.2.1",
                "dev",
                "eth0"
            ]
        );
    }
}
