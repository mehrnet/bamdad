//! Persistent installation identity and device telemetry.
//!
//! Subscription providers commonly require a stable hardware/installation id
//! plus coarse device information. Everything here is generated locally, cached
//! for the process lifetime, and never derived from account data.

use std::sync::OnceLock;

/// Stable per-installation identifier (`x-hwid`). Stored in the app data
/// directory; deleting that file generates a new identity.
pub fn hardware_id() -> String {
    static CACHED: OnceLock<String> = OnceLock::new();
    CACHED.get_or_init(load_or_create_id).clone()
}

/// OS family exactly as providers expect it (`Windows`, `macOS`, `Linux`,
/// `Android`).
pub fn os_name() -> &'static str {
    crate::config::platform_name()
}

/// OS release/version (`10.0.26100`, `14.5`, `18.3`, `23.10`).
pub fn os_version() -> String {
    static CACHED: OnceLock<String> = OnceLock::new();
    CACHED
        .get_or_init(|| platform_os_version().unwrap_or_default())
        .clone()
}

/// Hardware model identifier (`SystemProductName`, `hw.model`, DMI product,
/// `ro.product.model`). Empty when unknown.
pub fn model() -> String {
    static CACHED: OnceLock<String> = OnceLock::new();
    CACHED
        .get_or_init(|| platform_model().unwrap_or_default())
        .clone()
}

/// `Bamdad/<version> (<OS> <version>)`, the default subscription UA.
pub fn user_agent() -> String {
    let version = env!("CARGO_PKG_VERSION");
    let os = os_name();
    let release = os_version();
    if release.trim().is_empty() {
        format!("Bamdad/{version} ({os})")
    } else {
        format!("Bamdad/{version} ({os} {release})")
    }
}

fn load_or_create_id() -> String {
    let path = crate::paths::data_dir().join("device-id");
    if let Ok(text) = std::fs::read_to_string(&path) {
        let text = text.trim();
        if !text.is_empty() && text.len() <= 128 {
            return text.to_string();
        }
    }
    let value = format!("{:032x}", random_u128());
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    if std::fs::write(&path, &value).is_ok() {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));
        }
    }
    value
}

fn random_u128() -> u128 {
    let mut bytes = [0u8; 16];
    if fill_random(&mut bytes) {
        return u128::from_le_bytes(bytes);
    }
    // Extremely unlikely fallback: mix the clock, pid and a stack address.
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or(0);
    let pid = std::process::id() as u128;
    let local = &bytes as *const _ as usize as u128;
    now ^ pid.rotate_left(37) ^ local.rotate_left(71) ^ 0x9e3779b97f4a7c15
}

#[cfg(unix)]
fn fill_random(bytes: &mut [u8]) -> bool {
    use std::io::Read;
    let Ok(mut file) = std::fs::File::open("/dev/urandom") else {
        return false;
    };
    file.read_exact(bytes).is_ok()
}

#[cfg(windows)]
fn fill_random(bytes: &mut [u8]) -> bool {
    #[link(name = "bcrypt")]
    extern "system" {
        fn BCryptGenRandom(
            algorithm: *mut core::ffi::c_void,
            buffer: *mut u8,
            length: u32,
            flags: u32,
        ) -> i32;
    }
    // BCRYPT_USE_SYSTEM_PREFERRED_RNG
    const FLAGS: u32 = 0x0000_0002;
    unsafe {
        BCryptGenRandom(
            std::ptr::null_mut(),
            bytes.as_mut_ptr(),
            bytes.len() as u32,
            FLAGS,
        ) == 0
    }
}

#[cfg(windows)]
fn platform_os_version() -> Option<String> {
    #[repr(C)]
    struct OsVersionInfoW {
        size: u32,
        major: u32,
        minor: u32,
        build: u32,
        platform_id: u32,
        csd_version: [u16; 128],
    }
    #[link(name = "ntdll")]
    extern "system" {
        fn RtlGetVersion(info: *mut OsVersionInfoW) -> i32;
    }
    let mut info = OsVersionInfoW {
        size: std::mem::size_of::<OsVersionInfoW>() as u32,
        major: 0,
        minor: 0,
        build: 0,
        platform_id: 0,
        csd_version: [0; 128],
    };
    // RtlGetVersion reports the real build (GetVersionExW would lie without a
    // matching manifest).
    if unsafe { RtlGetVersion(&mut info) } == 0 {
        Some(format!("{}.{}.{}", info.major, info.minor, info.build))
    } else {
        None
    }
}

#[cfg(windows)]
fn platform_model() -> Option<String> {
    let mut command = std::process::Command::new("reg");
    crate::process::hide_console(&mut command);
    let output = command
        .args([
            "query",
            r"HKLM\HARDWARE\DESCRIPTION\System\BIOS",
            "/v",
            "SystemProductName",
        ])
        .output()
        .ok()?;
    let text = String::from_utf8_lossy(&output.stdout);
    text.lines()
        .find_map(|line| line.split_once("REG_SZ").map(|(_, value)| value.trim()))
        .filter(|value| !value.is_empty())
        .map(ToOwned::to_owned)
}

#[cfg(target_os = "macos")]
fn platform_os_version() -> Option<String> {
    // Reading the plist avoids a process spawn on the UI thread (the default
    // UA placeholder is computed while seeding the window).
    let text = std::fs::read_to_string(
        "/System/Library/CoreServices/SystemVersion.plist",
    )
    .ok()?;
    let key = text.find("<key>ProductVersion</key>")?;
    let rest = &text[key..];
    let start = rest.find("<string>")? + "<string>".len();
    let end = rest[start..].find("</string>")?;
    let version = rest[start..start + end].trim();
    (!version.is_empty()).then(|| version.to_string())
}

#[cfg(target_os = "macos")]
fn platform_model() -> Option<String> {
    let output = std::process::Command::new("sysctl")
        .args(["-n", "hw.model"])
        .output()
        .ok()?;
    let text = String::from_utf8_lossy(&output.stdout).trim().to_string();
    (!text.is_empty()).then_some(text)
}

#[cfg(all(unix, not(target_os = "macos"), not(target_os = "android")))]
fn platform_os_version() -> Option<String> {
    let text = std::fs::read_to_string("/etc/os-release").ok()?;
    text.lines()
        .find_map(|line| line.strip_prefix("VERSION_ID="))
        .map(|value| value.trim_matches(['"', '\'']).to_string())
        .filter(|value| !value.is_empty())
}

#[cfg(all(unix, not(target_os = "macos"), not(target_os = "android")))]
fn platform_model() -> Option<String> {
    for path in [
        "/sys/devices/virtual/dmi/id/product_name",
        "/sys/devices/virtual/dmi/id/board_name",
        "/sys/devices/virtual/dmi/id/sys_vendor",
    ] {
        if let Ok(text) = std::fs::read_to_string(path) {
            let text = text.trim();
            if !text.is_empty() && text != "None" {
                return Some(text.to_string());
            }
        }
    }
    None
}

#[cfg(target_os = "android")]
fn android_property(name: &str) -> Option<String> {
    extern "C" {
        fn __system_property_get(name: *const core::ffi::c_char, value: *mut core::ffi::c_char)
            -> i32;
    }
    let name = std::ffi::CString::new(name).ok()?;
    let mut buffer = [0 as core::ffi::c_char; 256];
    let length = unsafe { __system_property_get(name.as_ptr(), buffer.as_mut_ptr()) };
    if length <= 0 {
        return None;
    }
    let bytes: Vec<u8> = buffer[..(length as usize).min(buffer.len())]
        .iter()
        .map(|value| *value as u8)
        .collect();
    String::from_utf8(bytes).ok().filter(|value| !value.is_empty())
}

#[cfg(target_os = "android")]
fn platform_os_version() -> Option<String> {
    android_property("ro.build.version.release")
}

#[cfg(target_os = "android")]
fn platform_model() -> Option<String> {
    android_property("ro.product.model").or_else(|| android_property("ro.product.device"))
}

#[cfg(test)]
mod tests {
    #[test]
    fn ids_are_stable_and_advertised() {
        let first = super::hardware_id();
        assert_eq!(first, super::hardware_id());
        assert!(!first.is_empty());
        assert!(super::user_agent().starts_with("Bamdad/"));
        assert!(super::user_agent().contains(super::os_name()));
    }
}
