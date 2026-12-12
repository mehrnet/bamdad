//! Capability probe for kernel/OS data-plane acceleration.
//!
//! This only inspects the host; it never installs or changes anything. The app
//! uses it for the diagnostics export and, later, backend selection.

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Acceleration {
    pub kernel_wireguard: bool,
    pub wireguard_nt: bool,
    pub ovpn_dco: bool,
    pub wintun: bool,
    pub openvpn_tun: bool,
    pub network_extension: bool,
}

impl Acceleration {
    pub fn summary(&self) -> String {
        format!(
            "kernel-wg={} wireguard-nt={} ovpn-dco={} wintun={} openvpn-tun={} network-extension={}",
            self.kernel_wireguard,
            self.wireguard_nt,
            self.ovpn_dco,
            self.wintun,
            self.openvpn_tun,
            self.network_extension
        )
    }
}

pub fn detect() -> Acceleration {
    let mut out = Acceleration::default();
    #[cfg(target_os = "linux")]
    {
        if module_loaded("wireguard") {
            out.kernel_wireguard = true;
        }
        if module_loaded("ovpn_dco") || module_loaded("ovpn-dco") {
            out.ovpn_dco = true;
        }
        out.openvpn_tun = true;
    }
    #[cfg(target_os = "windows")]
    {
        out.wintun = windows_file("wintun.dll").is_some();
        out.wireguard_nt = std::path::Path::new(r"C:\Program Files\WireGuard\wireguard.exe")
            .is_file()
            || std::path::Path::new(r"C:\Windows\System32\drivers\wireguard.sys").is_file();
        out.ovpn_dco = std::path::Path::new(r"C:\Windows\System32\drivers\ovpn-dco-win.sys")
            .is_file();
        out.openvpn_tun = out.wintun;
    }
    #[cfg(target_os = "macos")]
    {
        out.openvpn_tun = true;
        // A NetworkExtension needs a signed/notarized build; it is not
        // detectable at runtime from an unsigned binary.
        out.network_extension = false;
    }
    out
}

#[cfg(target_os = "linux")]
fn module_loaded(name: &str) -> bool {
    if std::path::Path::new(&format!("/sys/module/{}", name.replace('-', "_"))).exists() {
        return true;
    }
    std::fs::read_to_string("/proc/modules")
        .map(|modules| {
            modules
                .lines()
                .any(|line| line.split_whitespace().next() == Some(name))
        })
        .unwrap_or(false)
}

#[cfg(target_os = "windows")]
fn windows_file(name: &str) -> Option<std::path::PathBuf> {
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            let candidate = dir.join(name);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    let system = std::path::Path::new(r"C:\Windows\System32").join(name);
    system.is_file().then_some(system)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detection_is_total_and_truthful() {
        let capabilities = detect();
        let _ = capabilities.summary();
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        assert!(capabilities.openvpn_tun);
        #[cfg(not(target_os = "windows"))]
        assert!(!capabilities.wintun && !capabilities.wireguard_nt);
    }
}
