//! Best-effort OS-level proxy toggles.
//!
//! These are deliberately conservative: applications that honor the system
//! proxy will route through Bamdad's local SOCKS/HTTP listeners after
//! `enable()`. TUN mode (which captures traffic regardless of app support) is
//! a separate, privileged path planned on top of the same engine.
//!
//! Command construction is kept separate from execution so CI can verify the
//! GNOME/KDE, networksetup, and Windows Registry paths without mutating a
//! runner's live proxy settings.

#[cfg(any(target_os = "linux", target_os = "macos", target_os = "windows"))]
use std::process::Command;
use std::sync::Mutex;

use crate::error::{CoreError, Result};

#[derive(Debug, Clone, Copy)]
pub struct ProxySettings {
    pub socks_port: u16,
    pub http_port: u16,
}

static OP_LOCK: Mutex<()> = Mutex::new(());

pub fn enable(settings: ProxySettings) -> Result<()> {
    let _guard = OP_LOCK.lock().unwrap_or_else(|error| error.into_inner());
    platform_enable(settings)
}

pub fn disable() -> Result<()> {
    let _guard = OP_LOCK.lock().unwrap_or_else(|error| error.into_inner());
    platform_disable()
}

#[cfg(any(test, target_os = "linux", target_os = "macos", target_os = "windows"))]
#[derive(Debug, Clone, PartialEq, Eq)]
struct PlannedCommand {
    program: &'static str,
    args: Vec<String>,
    best_effort: bool,
}

#[cfg(any(test, target_os = "linux", target_os = "macos", target_os = "windows"))]
impl PlannedCommand {
    fn new(program: &'static str, args: &[&str]) -> Self {
        Self {
            program,
            args: args.iter().map(|arg| (*arg).to_string()).collect(),
            best_effort: false,
        }
    }

    #[allow(dead_code)]
    fn best_effort(program: &'static str, args: &[&str]) -> Self {
        Self {
            best_effort: true,
            ..Self::new(program, args)
        }
    }
}

#[cfg(any(target_os = "linux", target_os = "macos", target_os = "windows"))]
fn run(program: &str, args: &[&str]) -> Result<()> {
    let mut command = Command::new(program);
    crate::process::hide_console(&mut command);
    let status = command
        .args(args)
        .status()
        .map_err(|e| CoreError::Spawn(format!("{program}: {e}")))?;
    if status.success() {
        Ok(())
    } else {
        Err(CoreError::Spawn(format!("{program} exited with {status}")))
    }
}

#[cfg(any(target_os = "linux", target_os = "macos", target_os = "windows"))]
fn run_planned(commands: &[PlannedCommand]) -> Result<()> {
    for command in commands {
        let args: Vec<&str> = command.args.iter().map(String::as_str).collect();
        if let Err(error) = run(command.program, &args) {
            if command.best_effort {
                continue;
            }
            return Err(error);
        }
    }
    Ok(())
}

// --------------------------------------------------------------------- Linux

#[cfg(any(test, target_os = "linux"))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LinuxProxyBackend {
    Gnome,
    Kde(&'static str),
}

#[cfg(any(test, target_os = "linux"))]
fn linux_enable_plan(settings: ProxySettings, backend: LinuxProxyBackend) -> Vec<PlannedCommand> {
    match backend {
        LinuxProxyBackend::Gnome => {
            let socks_port = settings.socks_port.to_string();
            let http_port = settings.http_port.to_string();
            vec![
                PlannedCommand::new(
                    "gsettings",
                    &["set", "org.gnome.system.proxy", "mode", "manual"],
                ),
                PlannedCommand::new(
                    "gsettings",
                    &["set", "org.gnome.system.proxy.socks", "host", "127.0.0.1"],
                ),
                PlannedCommand::new(
                    "gsettings",
                    &[
                        "set",
                        "org.gnome.system.proxy.socks",
                        "port",
                        socks_port.as_str(),
                    ],
                ),
                PlannedCommand::new(
                    "gsettings",
                    &["set", "org.gnome.system.proxy.http", "host", "127.0.0.1"],
                ),
                PlannedCommand::new(
                    "gsettings",
                    &[
                        "set",
                        "org.gnome.system.proxy.http",
                        "port",
                        http_port.as_str(),
                    ],
                ),
                PlannedCommand::new(
                    "gsettings",
                    &["set", "org.gnome.system.proxy.https", "host", "127.0.0.1"],
                ),
                PlannedCommand::new(
                    "gsettings",
                    &[
                        "set",
                        "org.gnome.system.proxy.https",
                        "port",
                        http_port.as_str(),
                    ],
                ),
            ]
        }
        LinuxProxyBackend::Kde(program) => {
            let http = format!("http://127.0.0.1:{}", settings.http_port);
            let socks = format!("socks://127.0.0.1:{}", settings.socks_port);
            vec![
                PlannedCommand::new(
                    program,
                    &[
                        "--file",
                        "kioslaverc",
                        "--group",
                        "Proxy Settings",
                        "--key",
                        "ProxyType",
                        "1",
                    ],
                ),
                PlannedCommand::new(
                    program,
                    &[
                        "--file",
                        "kioslaverc",
                        "--group",
                        "Proxy Settings",
                        "--key",
                        "httpProxy",
                        http.as_str(),
                    ],
                ),
                PlannedCommand::new(
                    program,
                    &[
                        "--file",
                        "kioslaverc",
                        "--group",
                        "Proxy Settings",
                        "--key",
                        "socksProxy",
                        socks.as_str(),
                    ],
                ),
            ]
        }
    }
}

#[cfg(any(test, target_os = "linux"))]
fn linux_disable_plan(backend: LinuxProxyBackend) -> Vec<PlannedCommand> {
    match backend {
        LinuxProxyBackend::Gnome => vec![PlannedCommand::new(
            "gsettings",
            &["set", "org.gnome.system.proxy", "mode", "none"],
        )],
        LinuxProxyBackend::Kde(program) => vec![PlannedCommand::new(
            program,
            &[
                "--file",
                "kioslaverc",
                "--group",
                "Proxy Settings",
                "--key",
                "ProxyType",
                "0",
            ],
        )],
    }
}

#[cfg(any(test, target_os = "linux"))]
fn linux_desktop_is_kde() -> bool {
    if std::env::var("KDE_FULL_SESSION")
        .map(|value| !value.trim().is_empty() && !value.eq_ignore_ascii_case("false"))
        .unwrap_or(false)
    {
        return true;
    }
    let current = std::env::var("XDG_CURRENT_DESKTOP").unwrap_or_default();
    if current
        .split(':')
        .any(|part| matches!(part.to_ascii_lowercase().as_str(), "kde" | "plasma"))
    {
        return true;
    }
    std::env::var("DESKTOP_SESSION")
        .map(|value| {
            let value = value.to_ascii_lowercase();
            value.contains("kde") || value.contains("plasma")
        })
        .unwrap_or(false)
}

#[cfg(any(test, target_os = "linux"))]
fn choose_linux_backend(
    kde_session: bool,
    has_gsettings: bool,
    has_kwriteconfig6: bool,
    has_kwriteconfig5: bool,
) -> Option<LinuxProxyBackend> {
    let kde = || {
        if has_kwriteconfig6 {
            Some(LinuxProxyBackend::Kde("kwriteconfig6"))
        } else if has_kwriteconfig5 {
            Some(LinuxProxyBackend::Kde("kwriteconfig5"))
        } else {
            None
        }
    };
    // On KDE, gsettings usually exists because GTK libraries are installed, but
    // KDE applications read kioslaverc. Writing only the GNOME setting would
    // report success while user apps ignored the proxy.
    if kde_session {
        return kde();
    }
    if has_gsettings {
        Some(LinuxProxyBackend::Gnome)
    } else {
        kde()
    }
}

#[cfg(target_os = "linux")]
fn linux_backend() -> Option<LinuxProxyBackend> {
    choose_linux_backend(
        linux_desktop_is_kde(),
        command_exists("gsettings"),
        command_exists("kwriteconfig6"),
        command_exists("kwriteconfig5"),
    )
}

#[cfg(target_os = "linux")]
fn platform_enable(settings: ProxySettings) -> Result<()> {
    let backend = linux_backend().ok_or_else(|| {
        CoreError::Spawn(
            "no supported desktop proxy backend found (GNOME gsettings or KDE kwriteconfig). \
             Configure 127.0.0.1 SOCKS/HTTP manually."
                .to_string(),
        )
    })?;
    run_planned(&linux_enable_plan(settings, backend))
}

#[cfg(target_os = "linux")]
fn platform_disable() -> Result<()> {
    match linux_backend() {
        Some(backend) => run_planned(&linux_disable_plan(backend)),
        None => Ok(()),
    }
}

// --------------------------------------------------------------------- macOS

#[cfg(any(test, target_os = "macos"))]
fn macos_enable_plan(settings: ProxySettings, services: &[String]) -> Vec<PlannedCommand> {
    let socks = settings.socks_port.to_string();
    let http = settings.http_port.to_string();
    let mut commands = Vec::new();
    for service in services {
        let service = service.as_str();
        commands.push(PlannedCommand::new(
            "networksetup",
            &[
                "-setsocksfirewallproxy",
                service,
                "127.0.0.1",
                socks.as_str(),
            ],
        ));
        commands.push(PlannedCommand::new(
            "networksetup",
            &["-setsocksfirewallproxystate", service, "on"],
        ));
        commands.push(PlannedCommand::new(
            "networksetup",
            &["-setwebproxy", service, "127.0.0.1", http.as_str()],
        ));
        commands.push(PlannedCommand::new(
            "networksetup",
            &["-setwebproxystate", service, "on"],
        ));
        commands.push(PlannedCommand::new(
            "networksetup",
            &["-setsecurewebproxy", service, "127.0.0.1", http.as_str()],
        ));
        commands.push(PlannedCommand::new(
            "networksetup",
            &["-setsecurewebproxystate", service, "on"],
        ));
    }
    commands
}

#[cfg(any(test, target_os = "macos"))]
fn macos_disable_plan(services: &[String]) -> Vec<PlannedCommand> {
    let mut commands = Vec::new();
    for service in services {
        let service = service.as_str();
        commands.push(PlannedCommand::best_effort(
            "networksetup",
            &["-setsocksfirewallproxystate", service, "off"],
        ));
        commands.push(PlannedCommand::best_effort(
            "networksetup",
            &["-setwebproxystate", service, "off"],
        ));
        commands.push(PlannedCommand::best_effort(
            "networksetup",
            &["-setsecurewebproxystate", service, "off"],
        ));
    }
    commands
}

#[cfg(target_os = "macos")]
fn platform_enable(settings: ProxySettings) -> Result<()> {
    let services = network_services();
    if services.is_empty() {
        return Err(CoreError::Spawn(
            "networksetup reported no network services".to_string(),
        ));
    }
    // Every command for every enabled service must succeed. A partial success
    // is not a working system proxy: traffic on the unconfigured service would
    // bypass the VPN while the UI says Connected.
    let plan = macos_enable_plan(settings, &services);
    for command in plan {
        let args: Vec<&str> = command.args.iter().map(String::as_str).collect();
        run(command.program, &args).map_err(|error| {
            CoreError::Spawn(format!(
                "networksetup command `{}` failed: {error}",
                command.args.join(" ")
            ))
        })?;
    }
    Ok(())
}

#[cfg(target_os = "macos")]
fn platform_disable() -> Result<()> {
    let mut first_error: Option<String> = None;
    for command in macos_disable_plan(&network_services()) {
        let args: Vec<&str> = command.args.iter().map(String::as_str).collect();
        if let Err(error) = run(command.program, &args) {
            first_error.get_or_insert_with(|| {
                format!(
                    "networksetup command `{}` failed: {error}",
                    command.args.join(" ")
                )
            });
        }
    }
    if let Some(error) = first_error {
        Err(CoreError::Spawn(error))
    } else {
        Ok(())
    }
}

/// Every user-visible network service. Hard-coding "Wi-Fi"/"Ethernet" missed
/// USB/Thunderbolt/Bridge adapters, which is exactly what a desktop Mac uses.
#[cfg(target_os = "macos")]
fn network_services() -> Vec<String> {
    let mut services: Vec<String> = Vec::new();
    if let Ok(output) = Command::new("networksetup")
        .arg("-listallnetworkservices")
        .output()
    {
        if output.status.success() {
            for line in String::from_utf8_lossy(&output.stdout).lines() {
                let line = line.trim();
                // First line is the asterisk legend; `*name` is disabled.
                if line.is_empty() || line.starts_with("An asterisk") || line.starts_with('*') {
                    continue;
                }
                services.push(line.to_string());
            }
        }
    }
    if services.is_empty() {
        services.push("Wi-Fi".to_string());
        services.push("Ethernet".to_string());
    }
    services
}

// ------------------------------------------------------------------- Windows

// WinINET keeps proxy settings per connection: the LAN connection plus every
// dial-up/PPPoE/VPN connectoid. Writing only the top-level Internet Settings
// registry values changes the LAN display, while an active RAS connection can
// keep using its own settings; and `rundll32 wininet.dll,InternetSetOption`
// does not call InternetSetOption with valid arguments, so already-running
// apps never receive the change notification. Configure each connection with
// WinINET and announce the change through the same API.
#[cfg(target_os = "windows")]
mod windows_proxy {
    use std::collections::HashMap;
    use std::ffi::c_void;
    use std::mem::size_of;
    use std::sync::Mutex;

    use windows_sys::Win32::Foundation::GetLastError;
    use windows_sys::Win32::NetworkManagement::Rras::{RasEnumEntriesW, RASENTRYNAMEW};
    use windows_sys::Win32::Networking::WinInet::{
        InternetQueryOptionW, InternetSetOptionW, INTERNET_OPTION_PER_CONNECTION_OPTION,
        INTERNET_OPTION_PROXY_SETTINGS_CHANGED, INTERNET_OPTION_REFRESH,
        INTERNET_OPTION_SETTINGS_CHANGED, INTERNET_PER_CONN_FLAGS, INTERNET_PER_CONN_FLAGS_UI,
        INTERNET_PER_CONN_OPTIONW, INTERNET_PER_CONN_OPTION_LISTW, INTERNET_PER_CONN_PROXY_BYPASS,
        INTERNET_PER_CONN_PROXY_SERVER, PROXY_TYPE_AUTO_DETECT, PROXY_TYPE_AUTO_PROXY_URL,
        PROXY_TYPE_DIRECT, PROXY_TYPE_PROXY,
    };

    const ERROR_BUFFER_TOO_SMALL: u32 = 603;
    const AUTO_FLAGS: u32 = PROXY_TYPE_AUTO_DETECT | PROXY_TYPE_AUTO_PROXY_URL;
    const PROXY_OVERRIDE: &str = "<local>";

    // Original auto-detect/PAC flags per connection. They are restored on
    // disable instead of leaving the user's PAC setting permanently cleared.
    static SAVED_AUTO_FLAGS: Mutex<Option<HashMap<String, u32>>> = Mutex::new(None);

    fn wide(value: &str) -> Vec<u16> {
        value.encode_utf16().chain(std::iter::once(0)).collect()
    }

    fn wide_string(buffer: &[u16]) -> String {
        let end = buffer.iter().position(|&c| c == 0).unwrap_or(buffer.len());
        String::from_utf16_lossy(&buffer[..end])
    }

    fn last_error() -> String {
        let code = unsafe { GetLastError() };
        std::io::Error::from_raw_os_error(code as i32).to_string()
    }

    fn query_flags(connection: Option<&str>) -> Result<u32, String> {
        let name = connection.map(wide);
        let mut last = String::new();
        for option in [INTERNET_PER_CONN_FLAGS_UI, INTERNET_PER_CONN_FLAGS] {
            let mut value: INTERNET_PER_CONN_OPTIONW = unsafe { std::mem::zeroed() };
            value.dwOption = option;
            let mut list = INTERNET_PER_CONN_OPTION_LISTW {
                dwSize: size_of::<INTERNET_PER_CONN_OPTION_LISTW>() as u32,
                pszConnection: name
                    .as_ref()
                    .map_or(std::ptr::null_mut(), |value| value.as_ptr() as *mut u16),
                dwOptionCount: 1,
                dwOptionError: 0,
                pOptions: &mut value as *mut _,
            };
            let mut size = size_of::<INTERNET_PER_CONN_OPTION_LISTW>() as u32;
            let ok = unsafe {
                InternetQueryOptionW(
                    std::ptr::null(),
                    INTERNET_OPTION_PER_CONNECTION_OPTION,
                    &mut list as *mut _ as *mut c_void,
                    &mut size,
                )
            };
            if ok != 0 {
                return Ok(unsafe { value.Value.dwValue });
            }
            last = last_error();
        }
        Err(format!(
            "InternetQueryOptionW({}): {last}",
            connection.unwrap_or("LAN")
        ))
    }

    fn set_connection(
        connection: Option<&str>,
        flags: u32,
        server: Option<&str>,
        bypass: Option<&str>,
    ) -> Result<(), String> {
        let name = connection.map(wide);
        let server = server.map(wide);
        let bypass = bypass.map(wide);
        let mut options: [INTERNET_PER_CONN_OPTIONW; 3] = unsafe { std::mem::zeroed() };
        let mut count = 0usize;
        options[count].dwOption = INTERNET_PER_CONN_FLAGS;
        options[count].Value.dwValue = flags;
        count += 1;
        if let Some(server) = &server {
            options[count].dwOption = INTERNET_PER_CONN_PROXY_SERVER;
            options[count].Value.pszValue = server.as_ptr() as *mut u16;
            count += 1;
        }
        if let Some(bypass) = &bypass {
            options[count].dwOption = INTERNET_PER_CONN_PROXY_BYPASS;
            options[count].Value.pszValue = bypass.as_ptr() as *mut u16;
            count += 1;
        }
        let mut list = INTERNET_PER_CONN_OPTION_LISTW {
            dwSize: size_of::<INTERNET_PER_CONN_OPTION_LISTW>() as u32,
            pszConnection: name
                .as_ref()
                .map_or(std::ptr::null_mut(), |value| value.as_ptr() as *mut u16),
            dwOptionCount: count as u32,
            dwOptionError: 0,
            pOptions: options.as_mut_ptr(),
        };
        let ok = unsafe {
            InternetSetOptionW(
                std::ptr::null(),
                INTERNET_OPTION_PER_CONNECTION_OPTION,
                &mut list as *mut _ as *const c_void,
                size_of::<INTERNET_PER_CONN_OPTION_LISTW>() as u32,
            )
        };
        if ok == 0 {
            return Err(format!(
                "InternetSetOptionW({}): {}",
                connection.unwrap_or("LAN"),
                last_error()
            ));
        }
        Ok(())
    }

    fn ras_entry_names() -> Result<Vec<String>, String> {
        fn entry() -> RASENTRYNAMEW {
            let mut value: RASENTRYNAMEW = unsafe { std::mem::zeroed() };
            value.dwSize = size_of::<RASENTRYNAMEW>() as u32;
            value
        }
        let mut entries = vec![entry()];
        let mut bytes = size_of::<RASENTRYNAMEW>() as u32;
        let mut count = 0u32;
        let mut result = unsafe {
            RasEnumEntriesW(
                std::ptr::null(),
                std::ptr::null(),
                entries.as_mut_ptr(),
                &mut bytes,
                &mut count,
            )
        };
        if result == ERROR_BUFFER_TOO_SMALL {
            let capacity = (bytes as usize / size_of::<RASENTRYNAMEW>()).max(1) + 1;
            entries = (0..capacity).map(|_| entry()).collect();
            bytes = (entries.len() * size_of::<RASENTRYNAMEW>()) as u32;
            count = 0;
            result = unsafe {
                RasEnumEntriesW(
                    std::ptr::null(),
                    std::ptr::null(),
                    entries.as_mut_ptr(),
                    &mut bytes,
                    &mut count,
                )
            };
        }
        if result != 0 {
            return Err(format!("RasEnumEntriesW failed ({result})"));
        }
        entries.truncate(count as usize);
        Ok(entries
            .iter()
            .map(|entry| wide_string(&entry.szEntryName))
            .filter(|name| !name.is_empty())
            .collect())
    }

    fn announce_change() {
        // WinINET's refresh notifications update already-running browsers and
        // apps. SETTINGS_CHANGED + REFRESH are the documented pair;
        // PROXY_SETTINGS_CHANGED also wakes WinHTTP-aware consumers.
        unsafe {
            InternetSetOptionW(
                std::ptr::null(),
                INTERNET_OPTION_SETTINGS_CHANGED,
                std::ptr::null(),
                0,
            );
            InternetSetOptionW(
                std::ptr::null(),
                INTERNET_OPTION_PROXY_SETTINGS_CHANGED,
                std::ptr::null(),
                0,
            );
            InternetSetOptionW(
                std::ptr::null(),
                INTERNET_OPTION_REFRESH,
                std::ptr::null(),
                0,
            );
        }
    }

    fn restore() -> Result<(), String> {
        let saved = SAVED_AUTO_FLAGS
            .lock()
            .map(|mut slot| slot.take().unwrap_or_default())
            .unwrap_or_default();
        let mut connections: Vec<Option<String>> = vec![None];
        match ras_entry_names() {
            Ok(names) => connections.extend(names.into_iter().map(Some)),
            Err(error) => eprintln!("bamdad: Windows system proxy: {error}"),
        }
        let mut errors = Vec::new();
        for connection in connections {
            let key = connection.clone().unwrap_or_default();
            let auto = saved.get(&key).copied().unwrap_or_else(|| {
                query_flags(connection.as_deref())
                    .map(|flags| flags & AUTO_FLAGS)
                    .unwrap_or(0)
            });
            if let Err(error) = set_connection(
                connection.as_deref(),
                PROXY_TYPE_DIRECT | auto,
                None,
                None,
            ) {
                errors.push(error);
            }
        }
        announce_change();
        if errors.is_empty() {
            Ok(())
        } else {
            Err(errors.join("; "))
        }
    }

    pub fn enable(http_port: u16) -> Result<(), String> {
        let server = format!("127.0.0.1:{http_port}");
        let mut connections: Vec<Option<String>> = vec![None];
        match ras_entry_names() {
            Ok(names) => connections.extend(names.into_iter().map(Some)),
            Err(error) => eprintln!("bamdad: Windows system proxy: {error}"),
        }

        {
            let mut saved = SAVED_AUTO_FLAGS
                .lock()
                .map_err(|_| "Windows proxy state is locked".to_string())?;
            let saved = saved.get_or_insert_with(HashMap::new);
            for connection in &connections {
                let key = connection.clone().unwrap_or_default();
                if !saved.contains_key(&key) {
                    let flags = query_flags(connection.as_deref()).unwrap_or(PROXY_TYPE_DIRECT);
                    saved.insert(key, flags & AUTO_FLAGS);
                }
            }
        }

        // LAN is mandatory. A failed RAS update would leave a PPPoE/VPN
        // connection on its old settings, so roll back rather than report
        // success for a partially applied system proxy.
        if let Err(error) = set_connection(
            None,
            PROXY_TYPE_DIRECT | PROXY_TYPE_PROXY,
            Some(&server),
            Some(PROXY_OVERRIDE),
        ) {
            let _ = restore();
            return Err(format!("Windows LAN proxy: {error}"));
        }
        let mut errors = Vec::new();
        for connection in connections.iter().skip(1) {
            if let Err(error) = set_connection(
                connection.as_deref(),
                PROXY_TYPE_DIRECT | PROXY_TYPE_PROXY,
                Some(&server),
                Some(PROXY_OVERRIDE),
            ) {
                errors.push(error);
            }
        }
        if !errors.is_empty() {
            let _ = restore();
            return Err(format!("Windows connection proxy: {}", errors.join("; ")));
        }
        announce_change();
        // Verify the API actually applied the LAN proxy before treating the
        // connection as usable; a successful Win32 call is not enough if the
        // settings failed to stick.
        let flags = query_flags(None).map_err(|error| {
            let _ = restore();
            format!("Windows proxy verification: {error}")
        })?;
        if flags & PROXY_TYPE_PROXY == 0 {
            let _ = restore();
            return Err("Windows proxy verification: LAN proxy flag did not stick".to_string());
        }
        Ok(())
    }

    pub fn disable() -> Result<(), String> {
        restore()
    }
}

#[cfg(target_os = "windows")]
fn platform_enable(settings: ProxySettings) -> Result<()> {
    windows_proxy::enable(settings.http_port).map_err(CoreError::Spawn)
}

#[cfg(target_os = "windows")]
fn platform_disable() -> Result<()> {
    windows_proxy::disable().map_err(CoreError::Spawn)
}

#[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
fn platform_enable(_settings: ProxySettings) -> Result<()> {
    Err(CoreError::Spawn(
        "system proxy is not implemented on this platform".to_string(),
    ))
}

#[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
fn platform_disable() -> Result<()> {
    Ok(())
}

#[cfg(target_os = "linux")]
fn command_exists(name: &str) -> bool {
    std::env::var_os("PATH")
        .map(|path| {
            std::env::split_paths(&path)
                .map(|dir| dir.join(name))
                .any(|candidate| candidate.is_file())
        })
        .unwrap_or(false)
}

#[cfg(test)]
mod plan_tests {
    use super::*;

    const SETTINGS: ProxySettings = ProxySettings {
        socks_port: 18080,
        http_port: 18081,
    };

    fn has(plan: &[PlannedCommand], program: &str, args: &[&str]) -> bool {
        let args: Vec<String> = args.iter().map(|arg| (*arg).to_string()).collect();
        plan.iter()
            .any(|command| command.program == program && command.args == args)
    }

    #[test]
    fn gnome_plan_sets_manual_proxy_and_ports() {
        let plan = linux_enable_plan(SETTINGS, LinuxProxyBackend::Gnome);
        assert_eq!(plan.len(), 7);
        assert!(has(
            &plan,
            "gsettings",
            &["set", "org.gnome.system.proxy", "mode", "manual"]
        ));
        assert!(has(
            &plan,
            "gsettings",
            &["set", "org.gnome.system.proxy.socks", "port", "18080"]
        ));
        assert!(has(
            &plan,
            "gsettings",
            &["set", "org.gnome.system.proxy.http", "port", "18081"]
        ));
        assert!(has(
            &plan,
            "gsettings",
            &["set", "org.gnome.system.proxy.https", "port", "18081"]
        ));
        assert!(has(
            &linux_disable_plan(LinuxProxyBackend::Gnome),
            "gsettings",
            &["set", "org.gnome.system.proxy", "mode", "none"]
        ));
    }

    #[test]
    fn linux_backend_prefers_kde_session_over_gsettings() {
        assert_eq!(
            choose_linux_backend(true, true, true, true),
            Some(LinuxProxyBackend::Kde("kwriteconfig6"))
        );
        assert_eq!(
            choose_linux_backend(true, true, false, true),
            Some(LinuxProxyBackend::Kde("kwriteconfig5"))
        );
        // On KDE with no KDE proxy tool, do not silently write a GNOME setting
        // that KDE applications ignore.
        assert_eq!(choose_linux_backend(true, true, false, false), None);
        assert_eq!(
            choose_linux_backend(false, true, true, false),
            Some(LinuxProxyBackend::Gnome)
        );
        assert_eq!(
            choose_linux_backend(false, false, true, true),
            Some(LinuxProxyBackend::Kde("kwriteconfig6"))
        );
        assert_eq!(choose_linux_backend(false, false, false, false), None);
    }

    #[test]
    fn kde_plan_uses_kioslaverc() {
        let plan = linux_enable_plan(SETTINGS, LinuxProxyBackend::Kde("kwriteconfig6"));
        assert_eq!(plan.len(), 3);
        assert!(has(
            &plan,
            "kwriteconfig6",
            &[
                "--file",
                "kioslaverc",
                "--group",
                "Proxy Settings",
                "--key",
                "ProxyType",
                "1",
            ]
        ));
        assert!(has(
            &plan,
            "kwriteconfig6",
            &[
                "--file",
                "kioslaverc",
                "--group",
                "Proxy Settings",
                "--key",
                "httpProxy",
                "http://127.0.0.1:18081",
            ]
        ));
        assert!(has(
            &linux_disable_plan(LinuxProxyBackend::Kde("kwriteconfig5")),
            "kwriteconfig5",
            &[
                "--file",
                "kioslaverc",
                "--group",
                "Proxy Settings",
                "--key",
                "ProxyType",
                "0",
            ]
        ));
    }

    #[test]
    fn macos_plan_covers_every_service() {
        let services = vec!["Wi-Fi".to_string(), "Ethernet".to_string()];
        let plan = macos_enable_plan(SETTINGS, &services);
        assert_eq!(plan.len(), 12);
        assert!(has(
            &plan,
            "networksetup",
            &["-setsocksfirewallproxy", "Wi-Fi", "127.0.0.1", "18080"]
        ));
        assert!(has(
            &plan,
            "networksetup",
            &["-setwebproxy", "Ethernet", "127.0.0.1", "18081"]
        ));
        assert!(plan.iter().all(|command| !command.best_effort));
        let disable = macos_disable_plan(&services);
        assert_eq!(disable.len(), 6);
        assert!(disable.iter().all(|command| command.best_effort));
        assert!(has(
            &disable,
            "networksetup",
            &["-setsecurewebproxystate", "Ethernet", "off"]
        ));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_lists_network_services() {
        assert!(!network_services().is_empty());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn gnome_read_path_works_when_a_session_bus_exists() {
        if std::env::var_os("DBUS_SESSION_BUS_ADDRESS").is_none() || !command_exists("gsettings") {
            return;
        }
        let status = Command::new("gsettings")
            .args(["get", "org.gnome.system.proxy", "mode"])
            .status()
            .unwrap();
        assert!(status.success());
    }
}

#[cfg(all(test, target_os = "windows"))]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::process::Command;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    struct Restore;
    impl Drop for Restore {
        fn drop(&mut self) {
            let _ = disable();
        }
    }

    #[test]
    fn windows_proxy_round_trip_and_wininet() {
        use windows_sys::Win32::Networking::WinInet::{
            InternetCloseHandle, InternetOpenUrlW, InternetOpenW, INTERNET_FLAG_NO_CACHE_WRITE,
            INTERNET_FLAG_RELOAD, INTERNET_OPEN_TYPE_PRECONFIG,
        };

        // A local HTTP listener stands in for the user's browser: WinINET must
        // send an absolute-form request to it after enable(), and must stop
        // doing so after disable().
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let proxy_port = listener.local_addr().unwrap().port();
        let seen = Arc::new(AtomicBool::new(false));
        let seen_by_server = seen.clone();
        let server = std::thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(8);
            while Instant::now() < deadline {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                        let mut buffer = [0u8; 2048];
                        let count = stream.read(&mut buffer).unwrap_or(0);
                        let request = String::from_utf8_lossy(&buffer[..count]);
                        if request.starts_with("GET http://bamdad-proxy-test.invalid/") {
                            seen_by_server.store(true, Ordering::SeqCst);
                        }
                        let _ = stream.write_all(
                            b"HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n",
                        );
                        return;
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(20));
                    }
                    Err(_) => return,
                }
            }
        });

        let _restore = Restore;
        enable(ProxySettings {
            socks_port: proxy_port,
            http_port: proxy_port,
        })
        .unwrap();

        let key = r"HKCU\Software\Microsoft\Windows\CurrentVersion\Internet Settings";
        let output = Command::new("reg")
            .args(["query", key, "/v", "ProxyServer"])
            .output()
            .unwrap();
        assert!(output.status.success());
        let text = String::from_utf8_lossy(&output.stdout);
        assert!(text.contains(&format!("127.0.0.1:{proxy_port}")), "{text}");

        let output = Command::new("reg")
            .args(["query", key, "/v", "ProxyEnable"])
            .output()
            .unwrap();
        assert!(
            String::from_utf8_lossy(&output.stdout).contains("0x1"),
            "WinINET did not set ProxyEnable"
        );

        let agent_name: Vec<u16> = "BamdadProxyTest\0".encode_utf16().collect();
        let url: Vec<u16> = "http://bamdad-proxy-test.invalid/\0"
            .encode_utf16()
            .collect();
        let request_handle = unsafe {
            let agent = InternetOpenW(
                agent_name.as_ptr(),
                INTERNET_OPEN_TYPE_PRECONFIG,
                std::ptr::null(),
                std::ptr::null(),
                0,
            );
            assert!(!agent.is_null(), "InternetOpenW failed");
            let handle = InternetOpenUrlW(
                agent,
                url.as_ptr(),
                std::ptr::null(),
                0,
                INTERNET_FLAG_RELOAD | INTERNET_FLAG_NO_CACHE_WRITE,
                0,
            );
            let handle_ok = !handle.is_null();
            if handle_ok {
                InternetCloseHandle(handle);
            }
            InternetCloseHandle(agent);
            handle_ok
        };
        let _ = server.join();
        assert!(request_handle, "WinINET request through the system proxy failed");
        assert!(
            seen.load(Ordering::SeqCst),
            "WinINET did not route the request through the configured proxy"
        );

        disable().unwrap();
        let output = Command::new("reg")
            .args(["query", key, "/v", "ProxyEnable"])
            .output()
            .unwrap();
        assert!(String::from_utf8_lossy(&output.stdout).contains("0x0"));
    }
}
