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

#[cfg(any(test, target_os = "windows"))]
fn windows_enable_plan(settings: ProxySettings) -> Vec<PlannedCommand> {
    // WinINET has one manual proxy address. Point it at the mixed
    // HTTP/SOCKS listener; `socks=...` in the address field left the port
    // empty in the Windows proxy UI.
    let server = format!("127.0.0.1:{}", settings.http_port);
    vec![
        PlannedCommand::new(
            "reg",
            &[
                "add",
                r"HKCU\Software\Microsoft\Windows\CurrentVersion\Internet Settings",
                "/v",
                "ProxyEnable",
                "/t",
                "REG_DWORD",
                "/d",
                "1",
                "/f",
            ],
        ),
        PlannedCommand::new(
            "reg",
            &[
                "add",
                r"HKCU\Software\Microsoft\Windows\CurrentVersion\Internet Settings",
                "/v",
                "ProxyServer",
                "/t",
                "REG_SZ",
                "/d",
                server.as_str(),
                "/f",
            ],
        ),
        PlannedCommand::new(
            "reg",
            &[
                "add",
                r"HKCU\Software\Microsoft\Windows\CurrentVersion\Internet Settings",
                "/v",
                "ProxyOverride",
                "/t",
                "REG_SZ",
                "/d",
                "<local>",
                "/f",
            ],
        ),
        // Best-effort: refresh WinINET settings for already-running apps.
        PlannedCommand::best_effort("rundll32", &["wininet.dll,InternetSetOption"]),
    ]
}

#[cfg(any(test, target_os = "windows"))]
fn windows_disable_plan() -> Vec<PlannedCommand> {
    vec![
        PlannedCommand::new(
            "reg",
            &[
                "add",
                r"HKCU\Software\Microsoft\Windows\CurrentVersion\Internet Settings",
                "/v",
                "ProxyEnable",
                "/t",
                "REG_DWORD",
                "/d",
                "0",
                "/f",
            ],
        ),
        PlannedCommand::best_effort("rundll32", &["wininet.dll,InternetSetOption"]),
    ]
}

#[cfg(target_os = "windows")]
fn platform_enable(settings: ProxySettings) -> Result<()> {
    run_planned(&windows_enable_plan(settings))
}

#[cfg(target_os = "windows")]
fn platform_disable() -> Result<()> {
    run_planned(&windows_disable_plan())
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

    #[test]
    fn windows_plan_sets_and_clears_the_registry() {
        let plan = windows_enable_plan(SETTINGS);
        assert_eq!(plan.len(), 4);
        assert!(has(
            &plan,
            "reg",
            &[
                "add",
                r"HKCU\Software\Microsoft\Windows\CurrentVersion\Internet Settings",
                "/v",
                "ProxyServer",
                "/t",
                "REG_SZ",
                "/d",
                "127.0.0.1:18081",
                "/f",
            ]
        ));
        assert!(plan.iter().any(|command| command.best_effort));
        let disable = windows_disable_plan();
        assert_eq!(disable.len(), 2);
        assert!(has(
            &disable,
            "reg",
            &[
                "add",
                r"HKCU\Software\Microsoft\Windows\CurrentVersion\Internet Settings",
                "/v",
                "ProxyEnable",
                "/t",
                "REG_DWORD",
                "/d",
                "0",
                "/f",
            ]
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

    struct Restore;
    impl Drop for Restore {
        fn drop(&mut self) {
            let _ = disable();
        }
    }

    #[test]
    fn windows_proxy_registry_round_trip() {
        let _restore = Restore;
        enable(ProxySettings {
            socks_port: 18080,
            http_port: 18081,
        })
        .unwrap();

        let key = r"HKCU\Software\Microsoft\Windows\CurrentVersion\Internet Settings";
        let output = Command::new("reg")
            .args(["query", key, "/v", "ProxyServer"])
            .output()
            .unwrap();
        assert!(output.status.success());
        let text = String::from_utf8_lossy(&output.stdout);
        assert!(text.contains("127.0.0.1:18081"), "{text}");

        let output = Command::new("reg")
            .args(["query", key, "/v", "ProxyEnable"])
            .output()
            .unwrap();
        assert!(String::from_utf8_lossy(&output.stdout).contains("0x1"));

        disable().unwrap();
        let output = Command::new("reg")
            .args(["query", key, "/v", "ProxyEnable"])
            .output()
            .unwrap();
        assert!(String::from_utf8_lossy(&output.stdout).contains("0x0"));
    }
}
