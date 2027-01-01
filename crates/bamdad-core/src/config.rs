use std::collections::{HashMap, HashSet};
use std::net::TcpListener;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::error::Result;
use crate::kind::CoreKind;
use crate::link::{self, ProxySpec};
use crate::paths;
use crate::transport::{Transport, TunnelProfile};

/// Default number of automatic reconnect attempts after an established
/// connection drops. Zero means retry until the user disconnects.
pub const DEFAULT_RECONNECT_ATTEMPTS: u32 = 30;
/// Default maximum delay between automatic reconnect attempts.
pub const DEFAULT_RECONNECT_MAX_DELAY_SECS: u32 = 30;
/// Default lifetime for cached profile endpoint DNS answers.
pub const DEFAULT_DNS_CACHE_TTL_SECS: u32 = 600;
pub const MIN_DNS_CACHE_TTL_SECS: u32 = 30;
pub const MAX_DNS_CACHE_TTL_SECS: u32 = 86_400;
/// Loopback DNS-over-TCP relay owned by the desktop tunnel helper.
pub const DESKTOP_DNS_RELAY_HOST: &str = "127.0.0.1";
pub const DESKTOP_DNS_RELAY_PORT: u16 = 15353;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AppSettings {
    #[serde(default = "default_socks_port")]
    pub socks_port: u16,
    #[serde(default = "default_http_port")]
    pub http_port: u16,
    #[serde(default = "default_system_proxy")]
    pub system_proxy: bool,
    #[serde(default = "default_api_addr")]
    pub api_addr: String,
    #[serde(default = "default_theme")]
    pub theme: String,
    #[serde(default = "default_accent")]
    pub accent: String,
    /// `system` follows the OS preferred locale (with English fallback);
    /// an explicit language code overrides it until changed in settings.
    #[serde(default = "default_language")]
    pub language: String,
    /// `default`, `large`, or `xlarge`: extra text scaling on top of the OS
    /// font scale / Android accessibility setting.
    #[serde(default = "default_text_scale")]
    pub text_scale: String,
    #[serde(default)]
    pub kill_switch: bool,
    #[serde(default)]
    pub custom_dns: String,
    #[serde(default = "default_split_mode")]
    pub split_mode: String,
    #[serde(default)]
    pub split_apps: Vec<String>,
    /// CIDRs that stay on the physical network instead of the tunnel.
    #[serde(default)]
    pub bypass_cidrs: String,
    /// ISO country codes whose bundled CIDR blocks stay on the physical
    /// network. Routing is CIDR-only so every transport and OS behaves the
    /// same way.
    #[serde(default)]
    pub bypass_countries: Vec<String>,
    /// Route all desktop traffic through the tunnel (privileged helper).
    #[serde(default)]
    pub tunnel_mode: bool,
    /// When set, only these CIDRs go through the desktop tunnel.
    #[serde(default)]
    pub tunnel_routes: String,
    /// Keep RFC1918/link-local/ULA destinations on the physical network.
    #[serde(default)]
    pub allow_lan: bool,
    /// Automatic reconnect attempts after an established connection drops.
    /// Zero keeps retrying with backoff until the user disconnects.
    #[serde(default = "default_reconnect_attempts")]
    pub reconnect_attempts: u32,
    /// Upper bound in seconds for the reconnect backoff delay.
    #[serde(default = "default_reconnect_max_delay_secs")]
    pub reconnect_max_delay_secs: u32,
    /// Cache profile endpoint DNS answers for split-tunnel bypass routes.
    #[serde(default = "default_dns_cache_enabled")]
    pub dns_cache_enabled: bool,
    /// Lifetime in seconds for cached endpoint DNS answers.
    #[serde(default = "default_dns_cache_ttl_secs")]
    pub dns_cache_ttl_secs: u32,
    /// Put short paired fields side by side instead of stacking every field.
    #[serde(default)]
    pub compact_layout: bool,
    /// Draw the custom CSD title controls instead of the system window frame.
    #[serde(default = "default_custom_csd")]
    pub custom_csd: bool,
    /// Raw log sharing has been acknowledged; do not warn again.
    #[serde(default)]
    pub raw_logs_warning: bool,
    /// Plain-HTTP subscription warning has been acknowledged.
    #[serde(default)]
    pub http_warning: bool,
    /// `User-Agent` sent when fetching subscriptions. Empty means the
    /// platform default (`Bamdad/<version> (<OS>)`).
    #[serde(default)]
    pub subscription_ua: String,
    /// One-time migration marker for the Windows window-frame default.
    #[serde(default)]
    pub frame_migrated: bool,
}

impl Default for AppSettings {
    fn default() -> Self {
        Self {
            socks_port: default_socks_port(),
            http_port: default_http_port(),
            system_proxy: default_system_proxy(),
            api_addr: default_api_addr(),
            theme: default_theme(),
            accent: default_accent(),
            language: default_language(),
            text_scale: default_text_scale(),
            kill_switch: false,
            custom_dns: String::new(),
            split_mode: default_split_mode(),
            split_apps: Vec::new(),
            bypass_cidrs: String::new(),
            bypass_countries: Vec::new(),
            tunnel_mode: false,
            tunnel_routes: String::new(),
            allow_lan: false,
            reconnect_attempts: default_reconnect_attempts(),
            reconnect_max_delay_secs: default_reconnect_max_delay_secs(),
            dns_cache_enabled: default_dns_cache_enabled(),
            dns_cache_ttl_secs: default_dns_cache_ttl_secs(),
            compact_layout: false,
            custom_csd: default_custom_csd(),
            raw_logs_warning: false,
            http_warning: false,
            subscription_ua: String::new(),
            frame_migrated: false,
        }
    }
}

/// Human-readable platform name used in the default subscription UA.
pub fn platform_name() -> &'static str {
    if cfg!(target_os = "android") {
        "Android"
    } else if cfg!(target_os = "windows") {
        "Windows"
    } else if cfg!(target_os = "macos") {
        "macOS"
    } else {
        "Linux"
    }
}

/// Default `User-Agent` for subscription requests, for example
/// `Bamdad/<version> (Windows 10.0.26100)`. Providers use it to serve
/// platform-appropriate formats and to identify the client in their
/// dashboards.
pub fn default_subscription_user_agent() -> String {
    crate::device::user_agent()
}

/// The UA to send: the user's override when set, otherwise the default.
pub fn subscription_user_agent(settings: &AppSettings) -> String {
    let custom = settings.subscription_ua.trim();
    if custom.is_empty() {
        default_subscription_user_agent()
    } else {
        custom.to_string()
    }
}

/// Prefixes that are treated as local network when "Allow LAN" is enabled:
/// RFC1918, IPv4 link-local, and IPv6 ULA/link-local.
pub const LAN_CIDRS: &[&str] = &[
    "10.0.0.0/8",
    "172.16.0.0/12",
    "192.168.0.0/16",
    "169.254.0.0/16",
    "fc00::/7",
    "fe80::/10",
];

/// Country bypass profiles shipped with the app. The lists are CIDR-only so
/// WireGuard/AmneziaWG, OpenVPN, IPSec, and the desktop TUN all understand the
/// same policy. Domains are intentionally not routed here.
pub const BYPASS_COUNTRIES: &[&str] = &["IR", "CN", "RU"];

/// Aggregated IPv4 + IPv6 CIDR blocks for a supported country code.
pub fn country_cidrs(code: &str) -> Vec<&'static str> {
    let raw = match code.trim().to_ascii_uppercase().as_str() {
        "IR" => include_str!("../assets/country-cidrs/ir.cidr"),
        "CN" => include_str!("../assets/country-cidrs/cn.cidr"),
        "RU" => include_str!("../assets/country-cidrs/ru.cidr"),
        _ => return Vec::new(),
    };
    raw.lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect()
}

fn default_custom_csd() -> bool {
    // Windows defaults to the native frame: Slint/winit's frameless window has
    // GL surface resize artifacts on several Windows drivers, and a native
    // frame gives working minimize/maximize/snap and a reliable resize path.
    !cfg!(target_os = "android") && !cfg!(target_os = "windows")
}

/// Point the OS proxy at Bamdad by default on desktop. Android's VPN owns the
/// tunnel and has no writable system proxy, so keep it off there.
fn default_system_proxy() -> bool {
    !cfg!(target_os = "android")
}

fn default_socks_port() -> u16 {
    10808
}
fn default_http_port() -> u16 {
    10809
}
fn default_api_addr() -> String {
    "127.0.0.1".to_string()
}

fn default_theme() -> String {
    "system".to_string()
}

fn default_accent() -> String {
    "cyan".to_string()
}
fn default_language() -> String {
    "system".to_string()
}
fn default_text_scale() -> String {
    "default".to_string()
}

fn default_split_mode() -> String {
    "off".to_string()
}

fn default_reconnect_attempts() -> u32 {
    DEFAULT_RECONNECT_ATTEMPTS
}

fn default_reconnect_max_delay_secs() -> u32 {
    DEFAULT_RECONNECT_MAX_DELAY_SECS
}

fn default_dns_cache_enabled() -> bool {
    true
}

fn default_dns_cache_ttl_secs() -> u32 {
    DEFAULT_DNS_CACHE_TTL_SECS
}

fn default_group_name() -> String {
    "Default".to_string()
}
fn custom_protocol() -> String {
    "custom".to_string()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Profile {
    #[serde(default)]
    pub id: String,
    pub name: String,
    /// Set when the user renamed this profile. Subscription refreshes keep the
    /// custom name instead of replacing it with the provider's label.
    #[serde(default)]
    pub name_customized: bool,
    #[serde(default)]
    pub core: CoreKind,
    #[serde(default)]
    pub transport: Transport,
    #[serde(default = "custom_protocol")]
    pub protocol: String,
    #[serde(default)]
    pub address: String,
    #[serde(default)]
    pub port: u16,
    /// A complete native configuration for `core`. Native transports use
    /// `raw_config` instead.
    #[serde(default)]
    pub config: Value,
    /// Original `.conf` / `.ovpn` / `.sswan` body for native transports.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub raw_config: Option<String>,
    /// Original share link, if imported.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    /// Subscription group id. `None` means the pinned Default group.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group_id: Option<String>,
    /// Human-readable subscription group name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group_name: Option<String>,
    /// Subscription source URL, if this node came from a subscription.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group_url: Option<String>,
    /// Set on the placeholder row shown while a new subscription is being
    /// fetched ("loading") or after it failed ("failed:...").
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subscription_state: Option<String>,
    /// The user edited this config by hand. Subscription refreshes keep the
    /// edited profile instead of replacing it with the provider's node.
    #[serde(default)]
    pub config_customized: bool,
    /// OpenVPN username, if the profile needs auth-user-pass.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auth_user: Option<String>,
    /// OpenVPN password. Stored in the app-private profile store.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auth_pass: Option<String>,
}

impl Profile {
    pub fn from_spec(spec: &ProxySpec, core: CoreKind) -> Self {
        Self {
            id: new_id(),
            name: spec.name.clone(),
            core,
            transport: Transport::Proxy,
            protocol: spec.protocol.as_str().to_string(),
            address: spec.address.clone(),
            port: spec.port,
            config: config_from_spec(core, spec),
            raw_config: None,
            source: Some(spec.source.clone()),
            group_id: None,
            group_name: None,
            group_url: None,
            auth_user: None,
            auth_pass: None,
            name_customized: false,
            subscription_state: None,
            config_customized: false,
        }
    }

    pub fn is_proxy(&self) -> bool {
        self.transport.is_proxy()
    }

    pub fn subscription_loading(&self) -> bool {
        self.subscription_state.as_deref() == Some("loading")
    }

    pub fn subscription_failed(&self) -> bool {
        self.subscription_state
            .as_deref()
            .is_some_and(|state| state.starts_with("failed"))
    }

    pub fn subscription_placeholder(&self) -> bool {
        self.subscription_state.is_some()
    }

    pub fn tunnel_profile(&self) -> Option<TunnelProfile> {
        if self.is_proxy() {
            return None;
        }
        Some(TunnelProfile {
            id: self.id.clone(),
            name: self.name.clone(),
            transport: self.transport,
            config: self.raw_config.clone().unwrap_or_default(),
            dns: Vec::new(),
            allowed_apps: Vec::new(),
            excluded_apps: Vec::new(),
            bypass_cidrs: Vec::new(),
            mtu: None,
            accent: "cyan".to_string(),
            auth_user: self.auth_user.clone(),
            auth_pass: self.auth_pass.clone(),
            session: 0,
        })
    }

    pub fn transport_label(&self) -> &'static str {
        if self.is_proxy() {
            self.core.label()
        } else {
            match self.transport {
                Transport::WireGuard => "WireGuard",
                Transport::AmneziaWg => "AmneziaWG",
                Transport::IpSec => "IPSec",
                Transport::OpenVpn => "OpenVPN",
                Transport::Proxy => self.core.label(),
            }
        }
    }

    pub fn group_key(&self) -> String {
        self.group_id
            .clone()
            .unwrap_or_else(|| "default".to_string())
    }

    pub fn group_title(&self) -> String {
        self.group_name
            .clone()
            .unwrap_or_else(|| "Default".to_string())
    }

    pub fn is_default_group(&self) -> bool {
        self.group_id.is_none()
    }

    pub fn endpoint(&self) -> String {
        if self.protocol.eq_ignore_ascii_case("direct") {
            "local direct".to_string()
        } else if self.address.is_empty() || self.port == 0 {
            "custom config".to_string()
        } else {
            format!("{}:{}", self.address, self.port)
        }
    }

    /// Server address/port for a raw custom config. Link-based profiles already
    /// carry these fields; a full Xray/sing-box JSON keeps them inside its
    /// primary outbound.
    pub fn probe_endpoint(&self) -> Option<(String, u16)> {
        if !self.address.is_empty() && self.port != 0 {
            return Some((self.address.clone(), self.port));
        }
        let outbounds = self.config.get("outbounds")?.as_array()?;
        for outbound in outbounds {
            let protocol = outbound
                .get("protocol")
                .or_else(|| outbound.get("type"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_ascii_lowercase();
            if matches!(
                protocol.as_str(),
                "freedom" | "blackhole" | "dns" | "direct" | "block"
            ) {
                continue;
            }
            let settings = outbound.get("settings");
            let mut address = settings
                .and_then(|settings| settings.get("address"))
                .and_then(Value::as_str)
                .or_else(|| outbound.get("server").and_then(Value::as_str));
            let mut port = settings
                .and_then(|settings| settings.get("port"))
                .and_then(Value::as_u64)
                .or_else(|| outbound.get("server_port").and_then(Value::as_u64));
            if address.is_none() || port.is_none() {
                let server = settings
                    .and_then(|settings| settings.get("vnext").or_else(|| settings.get("servers")))
                    .and_then(Value::as_array)
                    .and_then(|servers| servers.first());
                if let Some(server) = server {
                    address = server.get("address").and_then(Value::as_str);
                    port = server.get("port").and_then(Value::as_u64);
                }
            }
            if let (Some(address), Some(port)) = (address, port) {
                if !address.is_empty() && port > 0 && port <= u16::MAX as u64 {
                    return Some((address.to_string(), port as u16));
                }
            }
        }
        None
    }

    fn ensure_fields(&mut self) {
        if self.id.is_empty() {
            self.id = new_id();
        }
        if self.protocol.is_empty() {
            self.protocol = custom_protocol();
        }
    }
}

/// Provider metadata advertised by a subscription response. All fields are
/// optional because every panel sends a different subset.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SubscriptionMeta {
    /// `Profile-Title` (decoded from `base64:` when present).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// `Profile-Web-Page-Url`
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub web_page: Option<String>,
    /// `Support-Url`
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub support: Option<String>,
    /// `Profile-Update-Interval` in hours.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub update_interval_hours: Option<u32>,
    /// `Subscription-Userinfo` upload/download/total in bytes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub upload: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub download: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total: Option<u64>,
    /// Unix seconds, from `Subscription-Userinfo expire=`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expire: Option<i64>,
    /// Day of month (1-31) when the provider resets the traffic counters.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reset_day: Option<u32>,
    /// Provider announcement shown on the subscription card.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub announce: Option<String>,
    /// Optional link opened by the announcement.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub announce_url: Option<String>,
    /// User override for the automatic refresh interval, in hours.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub interval_override_hours: Option<u32>,
    /// When this response was fetched (Unix seconds).
    #[serde(default)]
    pub updated_at: u64,
}

impl SubscriptionMeta {
    pub fn has_usage(&self) -> bool {
        self.upload.is_some() || self.download.is_some() || self.total.is_some()
    }
}

/// Stable key for subscription metadata: the request URL without the fragment
/// (the fragment is a local display name and is never sent to the server).
pub fn subscription_key(url: &str) -> String {
    match url::Url::parse(url) {
        Ok(mut parsed) => {
            parsed.set_fragment(None);
            parsed.to_string()
        }
        Err(_) => url.split('#').next().unwrap_or(url).to_string(),
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Store {
    #[serde(default)]
    pub settings: AppSettings,
    #[serde(default)]
    pub profiles: Vec<Profile>,
    /// Legacy selected profile name, kept so old stores still load.
    #[serde(default)]
    pub selected: Option<String>,
    #[serde(default)]
    pub selected_id: Option<String>,
    #[serde(default = "default_group_name")]
    pub default_group_name: String,
    /// Custom display order per group: group key -> profile ids.
    #[serde(default)]
    pub group_order: HashMap<String, Vec<String>>,
    /// Group ids whose display name was renamed by the user. Subscription
    /// refreshes keep the custom name instead of the provider's title.
    #[serde(default)]
    pub group_name_customized: HashSet<String>,
    /// Provider metadata per subscription URL (keyed by [`subscription_key`]).
    #[serde(default)]
    pub subscriptions: HashMap<String, SubscriptionMeta>,
}

impl Default for Store {
    fn default() -> Self {
        Self {
            settings: AppSettings::default(),
            profiles: Vec::new(),
            selected: None,
            selected_id: None,
            default_group_name: default_group_name(),
            group_order: HashMap::new(),
            group_name_customized: HashSet::new(),
            subscriptions: HashMap::new(),
        }
    }
}

impl Store {
    pub fn load_or_default(path: &Path) -> Self {
        let mut store = match std::fs::read_to_string(path) {
            Ok(text) => {
                // Older builds created the store with the process umask; make
                // an existing file owner-only as soon as it is opened.
                let _ = paths::restrict_private_file(path);
                serde_json::from_str(&text).unwrap_or_else(|_| Self::default())
            }
            Err(_) => Self::default(),
        };
        store.remove_legacy_defaults();
        store.ensure_defaults();
        if store.migrate_platform_defaults() {
            let _ = store.save(path);
        }
        store
    }

    /// One-time adjustments that must also reach stores created by older
    /// builds. Returns true when something changed and should be saved.
    fn migrate_platform_defaults(&mut self) -> bool {
        let mut changed = false;
        #[cfg(windows)]
        {
            if !self.settings.frame_migrated {
                // Older Windows builds defaulted to custom window controls. The
                // frameless window produced stale/overflowing frames on many
                // Windows systems, so move those stores to the system frame once.
                self.settings.custom_csd = false;
                self.settings.frame_migrated = true;
                changed = true;
            }
        }
        changed
    }

    fn remove_legacy_defaults(&mut self) {
        self.profiles.retain(|profile| {
            !(profile.source.is_none()
                && profile.protocol.eq_ignore_ascii_case("direct")
                && matches!(profile.name.as_str(), "Direct · Xray" | "Direct · sing-box"))
        });
    }

    pub fn save(&self, path: &Path) -> Result<()> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let text = serde_json::to_string_pretty(self)?;
        // Write-then-rename: a crash or power loss mid-save must never leave a
        // truncated store behind, which would reset every profile on load.
        // The temp name is unique per save: a second app instance saving at
        // the same time would otherwise interleave both payloads in one temp
        // file and publish the mixture.
        let temp = unique_temp_path(path);
        let written = (|| -> Result<()> {
            use std::io::Write;
            let mut options = std::fs::OpenOptions::new();
            options.write(true).create(true).truncate(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                options.mode(0o600);
            }
            let mut file = options.open(&temp)?;
            paths::restrict_private_file(&temp)?;
            file.write_all(text.as_bytes())?;
            file.sync_all()?;
            Ok(())
        })();
        if let Err(error) = written {
            let _ = std::fs::remove_file(&temp);
            return Err(error);
        }
        // `std::fs::rename` already replaces an existing destination on
        // Windows (MoveFileEx + MOVEFILE_REPLACE_EXISTING). Removing it first
        // opens a race where concurrent saves can lose the destination or fail
        // with access denied.
        if let Err(error) = std::fs::rename(&temp, path) {
            let _ = std::fs::remove_file(&temp);
            return Err(error.into());
        }
        paths::restrict_private_file(path)?;
        Ok(())
    }

    /// Provider metadata for a subscription URL.
    pub fn subscription_meta(&self, url: &str) -> Option<&SubscriptionMeta> {
        self.subscriptions.get(&subscription_key(url))
    }

    /// Stores provider metadata for a subscription URL. A user's refresh
    /// interval override survives provider refreshes.
    pub fn set_subscription_meta(&mut self, url: &str, mut meta: SubscriptionMeta) {
        let key = subscription_key(url);
        if let Some(previous) = self.subscriptions.get(&key) {
            meta.interval_override_hours = previous.interval_override_hours;
        }
        self.subscriptions.insert(key, meta);
    }

    pub fn ensure_defaults(&mut self) {
        for profile in &mut self.profiles {
            profile.ensure_fields();
            // A fetch cannot survive an app restart. Keep the placeholder row
            // visible, but switch it to the retryable failed state.
            if profile.subscription_loading() {
                profile.subscription_state =
                    Some("failed:interrupted; refresh to retry".to_string());
                profile.name = "Subscription failed".to_string();
            }
            // Link-based profiles are generated artifacts: re-render them so
            // transport/config fixes (for example XHTTP settings) reach users
            // without requiring a re-import.
            if profile.is_proxy() && !profile.config_customized {
                if let Some(source) = profile.source.clone() {
                    if !source.trim().is_empty() {
                        if let Ok(spec) = crate::link::parse(Some(&profile.name), &source) {
                            let mut core = profile.core;
                            if !spec.plugin.is_empty() {
                                core = CoreKind::SingBox;
                            } else if matches!(spec.network.as_str(), "xhttp" | "splithttp")
                                && core == CoreKind::SingBox
                            {
                                core = CoreKind::Xray;
                            }
                            profile.core = core;
                            profile.protocol = spec.protocol.as_str().to_string();
                            profile.address = spec.address.clone();
                            profile.port = spec.port;
                            profile.config = config_from_spec(core, &spec);
                        }
                    }
                }
            }
        }

        // Migrate a legacy name-based selection.
        if self.selected_id.is_none() {
            if let Some(name) = self.selected.as_ref() {
                self.selected_id = self
                    .profiles
                    .iter()
                    .find(|profile| &profile.name == name)
                    .map(|profile| profile.id.clone());
            }
        }

        let selected_is_valid = self.selected_id.as_ref().is_some_and(|id| {
            self.profiles
                .iter()
                .any(|profile| &profile.id == id && !profile.subscription_placeholder())
        });
        if !selected_is_valid {
            self.selected_id = self
                .profiles
                .iter()
                .find(|profile| !profile.subscription_placeholder())
                .map(|profile| profile.id.clone());
        }

        self.selected = self
            .selected_id
            .as_ref()
            .and_then(|id| self.profile_by_id(id))
            .map(|profile| profile.name.clone());
    }

    /// Profiles of the same group, in the order the UI lists them.
    pub fn group_sequence(&self, id: &str) -> Vec<&Profile> {
        let Some(profile) = self.profile_by_id(id) else {
            return Vec::new();
        };
        let key = profile.group_key();
        let mut group: Vec<&Profile> = self
            .profiles
            .iter()
            .filter(|candidate| candidate.group_key() == key)
            .collect();
        if let Some(order) = self.group_order.get(&key) {
            let positions: HashMap<&str, usize> = order
                .iter()
                .enumerate()
                .map(|(position, entry)| (entry.as_str(), position))
                .collect();
            group.sort_by_key(|candidate| {
                positions
                    .get(candidate.id.as_str())
                    .copied()
                    .unwrap_or(usize::MAX)
            });
        }
        group
    }

    pub fn profile_by_id(&self, id: &str) -> Option<&Profile> {
        self.profiles.iter().find(|profile| profile.id == id)
    }

    pub fn index_of(&self, id: &str) -> Option<usize> {
        self.profiles.iter().position(|profile| profile.id == id)
    }

    pub fn selected_profile(&self) -> Option<&Profile> {
        self.selected_id
            .as_ref()
            .and_then(|id| self.profile_by_id(id))
            .or_else(|| self.profiles.first())
    }

    pub fn add_profile(&mut self, profile: Profile) {
        self.selected_id = Some(profile.id.clone());
        self.selected = Some(profile.name.clone());
        self.profiles.push(profile);
    }

    pub fn remove_profile(&mut self, id: &str) -> bool {
        let Some(index) = self.index_of(id) else {
            return false;
        };
        self.profiles.remove(index);
        if self.selected_id.as_deref() == Some(id) {
            self.selected_id = self.profiles.first().map(|profile| profile.id.clone());
        }
        true
    }

    /// Replace every node of a subscription group, keeping the group's
    /// position in the profile list. Refreshing a subscription must not move
    /// the group (and every row in it) to the end of the UI.
    pub fn replace_group(&mut self, group_id: &str, nodes: Vec<Profile>) {
        let mut rebuilt = Vec::with_capacity(self.profiles.len() + nodes.len());
        let mut pending = Some(nodes);
        for profile in std::mem::take(&mut self.profiles) {
            if profile.group_key() == group_id {
                if let Some(nodes) = pending.take() {
                    rebuilt.extend(nodes);
                }
            } else {
                rebuilt.push(profile);
            }
        }
        if let Some(nodes) = pending {
            rebuilt.extend(nodes);
        }
        self.profiles = rebuilt;
    }

    /// Remove every node belonging to a subscription group. The pinned
    /// Default group (`None`) cannot be removed.
    pub fn remove_group(&mut self, group_id: &str) -> bool {
        if group_id == "default" || group_id.is_empty() {
            return false;
        }
        let before = self.profiles.len();
        self.profiles
            .retain(|profile| profile.group_id.as_deref() != Some(group_id));
        self.group_name_customized.remove(group_id);
        if self
            .selected_id
            .as_ref()
            .is_some_and(|id| self.profile_by_id(id).is_none())
        {
            self.selected_id = self.profiles.first().map(|profile| profile.id.clone());
        }
        self.profiles.len() != before
    }

    /// Older builds detached an edited subscription node into Default. Once a
    /// refresh or a stored subscription provides a node with the same name,
    /// that detached copy is a duplicate and can be removed.
    pub fn remove_orphaned_subscription_edits(&mut self) -> usize {
        let names: std::collections::HashSet<String> = self
            .profiles
            .iter()
            .filter(|profile| profile.group_url.is_some() && !profile.subscription_placeholder())
            .map(|profile| profile.name.clone())
            .collect();
        let before = self.profiles.len();
        self.profiles.retain(|profile| {
            !(profile.config_customized
                && profile.source.is_none()
                && profile.group_id.is_none()
                && names.contains(&profile.name))
        });
        if self
            .selected_id
            .as_ref()
            .is_some_and(|id| self.profile_by_id(id).is_none())
        {
            let first = self.profiles.first();
            self.selected_id = first.map(|profile| profile.id.clone());
            self.selected = first.map(|profile| profile.name.clone());
        }
        before - self.profiles.len()
    }
}

/// `profiles.json.<pid>.<n>.tmp` next to the store. Concurrent writers get
/// distinct files, so only a complete payload can ever be renamed into place.
fn unique_temp_path(path: &Path) -> std::path::PathBuf {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("bamdad-store.json");
    let unique = COUNTER.fetch_add(1, Ordering::Relaxed);
    path.with_file_name(format!("{name}.{}.{unique}.tmp", std::process::id()))
}

pub fn new_id() -> String {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    format!("p{:x}{:x}", nanos, COUNTER.fetch_add(1, Ordering::Relaxed))
}

pub fn load_store() -> Store {
    let mut store = Store::load_or_default(&paths::store_path());
    if store.remove_orphaned_subscription_edits() > 0 {
        let _ = save_store(&store);
    }
    store
}

pub fn save_store(store: &Store) -> Result<()> {
    paths::ensure_layout()?;
    store.save(&paths::store_path())
}

pub fn default_profiles() -> Vec<Profile> {
    vec![
        Profile {
            id: new_id(),
            name: "Direct · Xray".to_string(),
            core: CoreKind::Xray,
            transport: Transport::Proxy,
            raw_config: None,
            protocol: "direct".to_string(),
            address: "local".to_string(),
            port: 0,
            source: None,
            group_id: None,
            group_name: None,
            group_url: None,
            auth_user: None,
            auth_pass: None,
            name_customized: false,
            subscription_state: None,
            config_customized: false,
            config: json!({
                "log": { "loglevel": "warning" },
                "inbounds": [
                    {
                        "tag": "socks",
                        "listen": "127.0.0.1",
                        "port": 10808,
                        "protocol": "socks",
                        "settings": { "auth": "noauth", "udp": true }
                    },
                    {
                        "tag": "http",
                        "listen": "127.0.0.1",
                        "port": 10809,
                        "protocol": "http",
                        "settings": {}
                    }
                ],
                "outbounds": [
                    { "tag": "direct", "protocol": "freedom" },
                    { "tag": "block", "protocol": "blackhole" }
                ]
            }),
        },
        Profile {
            id: new_id(),
            name: "Direct · sing-box".to_string(),
            core: CoreKind::SingBox,
            transport: Transport::Proxy,
            raw_config: None,
            protocol: "direct".to_string(),
            address: "local".to_string(),
            port: 0,
            source: None,
            group_id: None,
            group_name: None,
            group_url: None,
            auth_user: None,
            auth_pass: None,
            name_customized: false,
            subscription_state: None,
            config_customized: false,
            config: json!({
                "log": { "level": "warn", "timestamp": true },
                "inbounds": [
                    { "type": "socks", "tag": "socks", "listen": "127.0.0.1", "listen_port": 10808 },
                    { "type": "mixed", "tag": "mixed", "listen": "127.0.0.1", "listen_port": 10809 }
                ],
                "outbounds": [
                    { "type": "direct", "tag": "direct" },
                    { "type": "block", "tag": "block" }
                ],
                "route": { "final": "direct", "auto_detect_interface": true }
            }),
        },
    ]
}

/// Keep the old helper name working for the default Xray test profile.
pub fn default_profile() -> Profile {
    default_profiles().remove(0)
}

pub fn config_from_spec(core: CoreKind, spec: &ProxySpec) -> Value {
    match core {
        CoreKind::Xray => config_from_outbound(link::xray_outbound(spec)),
        CoreKind::SingBox => singbox_config_from_outbound(link::singbox_outbound(spec)),
    }
}

/// Wrap an Xray outbound in a complete config with local inbounds and a routing
/// table that keeps private traffic direct.
pub fn config_from_outbound(outbound: Value) -> Value {
    json!({
        "log": { "loglevel": "warning" },
        "inbounds": [
            {
                "tag": "socks",
                "listen": "127.0.0.1",
                "port": 10808,
                "protocol": "socks",
                "settings": { "auth": "noauth", "udp": true },
                "sniffing": { "enabled": true, "destOverride": ["http", "tls", "quic"] }
            },
            {
                "tag": "mixed",
                "listen": "127.0.0.1",
                "port": 10809,
                "protocol": "mixed",
                "settings": {}
            }
        ],
        "outbounds": [
            outbound,
            { "tag": "direct", "protocol": "freedom" },
            { "tag": "block", "protocol": "blackhole" }
        ],
        "routing": {
            "domainStrategy": "AsIs",
            "rules": [
                {
                    "type": "field",
                    "ip": [
                        "127.0.0.0/8",
                        "10.0.0.0/8",
                        "172.16.0.0/12",
                        "192.168.0.0/16",
                        "169.254.0.0/16",
                        "::1/128",
                        "fc00::/7",
                        "fe80::/10"
                    ],
                    "outboundTag": "direct"
                }
            ]
        }
    })
}

/// Wrap a sing-box outbound in a complete config.
pub fn singbox_config_from_outbound(outbound: Value) -> Value {
    json!({
        "log": { "level": "warn", "timestamp": true },
        "inbounds": [
            { "type": "socks", "tag": "socks", "listen": "127.0.0.1", "listen_port": 10808 },
            { "type": "mixed", "tag": "mixed", "listen": "127.0.0.1", "listen_port": 10809 }
        ],
        "outbounds": [
            outbound,
            { "type": "direct", "tag": "direct" },
            { "type": "block", "tag": "block" }
        ],
        "route": {
            "rules": [
                {
                    "ip_cidr": [
                        "127.0.0.0/8",
                        "10.0.0.0/8",
                        "172.16.0.0/12",
                        "192.168.0.0/16",
                        "169.254.0.0/16",
                        "::1/128",
                        "fc00::/7",
                        "fe80::/10"
                    ],
                    "outbound": "direct"
                }
            ],
            "final": "proxy",
            "auto_detect_interface": true
        }
    })
}

/// Pick a free TCP port on the loopback interface.
pub fn free_port() -> Result<u16> {
    let listener = TcpListener::bind("127.0.0.1:0")?;
    Ok(listener.local_addr()?.port())
}

fn managed_socks_inbound(core: CoreKind, port: u16) -> Value {
    match core {
        CoreKind::Xray => json!({
            "tag": "socks",
            "listen": "127.0.0.1",
            "port": port,
            "protocol": "socks",
            "settings": { "auth": "noauth", "udp": true },
            "sniffing": { "enabled": true, "destOverride": ["http", "tls", "quic"] }
        }),
        CoreKind::SingBox => json!({
            "type": "socks",
            "tag": "socks",
            "listen": "127.0.0.1",
            "listen_port": port
        }),
    }
}

/// One listener that accepts both HTTP CONNECT and SOCKS5. Windows only has
/// a single manual proxy field, so the system proxy uses this port while
/// SOCKS-aware apps can share it.
fn managed_http_inbound(core: CoreKind, port: u16) -> Value {
    match core {
        CoreKind::Xray => json!({
            "tag": "mixed",
            "listen": "127.0.0.1",
            "port": port,
            "protocol": "mixed",
            "settings": {}
        }),
        CoreKind::SingBox => json!({
            "type": "mixed",
            "tag": "mixed",
            "listen": "127.0.0.1",
            "listen_port": port
        }),
    }
}

fn custom_dns_servers(settings: &AppSettings) -> Vec<String> {
    settings
        .custom_dns
        .split(|character: char| character == ',' || character.is_whitespace())
        .filter_map(|entry| entry.trim().parse::<std::net::IpAddr>().ok())
        .map(|address| address.to_string())
        .collect()
}

fn rewrite_dns_tag_value(
    value: &mut Value,
    old_tags: &std::collections::HashSet<String>,
    new_tag: &str,
) {
    match value {
        Value::Object(map) => {
            for (key, entry) in map.iter_mut() {
                if matches!(key.as_str(), "server" | "resolver")
                    && entry.as_str().is_some_and(|tag| old_tags.contains(tag))
                {
                    *entry = json!(new_tag);
                    continue;
                }
                rewrite_dns_tag_value(entry, old_tags, new_tag);
            }
        }
        Value::Array(items) => {
            for item in items {
                rewrite_dns_tag_value(item, old_tags, new_tag);
            }
        }
        _ => {}
    }
}

fn rewrite_dns_tag_references(
    object: &mut serde_json::Map<String, Value>,
    old_tags: &std::collections::HashSet<String>,
    new_tag: &str,
) {
    if let Some(dns) = object.get_mut("dns").and_then(Value::as_object_mut) {
        if let Some(final_tag) = dns.get_mut("final") {
            if final_tag.as_str().is_some_and(|tag| old_tags.contains(tag)) {
                *final_tag = json!(new_tag);
            }
        }
        if let Some(rules) = dns.get_mut("rules") {
            rewrite_dns_tag_value(rules, old_tags, new_tag);
        }
    }
    if let Some(route) = object.get_mut("route").and_then(Value::as_object_mut) {
        if let Some(resolver) = route.get_mut("default_domain_resolver") {
            match resolver {
                Value::String(tag) if old_tags.contains(tag) => *resolver = json!(new_tag),
                Value::Object(map) => {
                    if let Some(server) = map.get_mut("server") {
                        if server.as_str().is_some_and(|tag| old_tags.contains(tag)) {
                            *server = json!(new_tag);
                        }
                    }
                }
                _ => {}
            }
        }
        if let Some(rules) = route.get_mut("rules") {
            rewrite_dns_tag_value(rules, old_tags, new_tag);
        }
    }
}

/// DNS upstream IPs for the desktop tunnel helper's loopback relay. This
/// mirrors what prepare_config would inject before it is rewritten to the
/// loopback relay: Custom DNS wins, then the profile's existing DNS servers,
/// then the built-in plain-TCP defaults.
pub fn desktop_dns_upstreams(
    core: CoreKind,
    config: &Value,
    settings: &AppSettings,
) -> Vec<String> {
    let custom = custom_dns_servers(settings);
    if !custom.is_empty() {
        return custom;
    }
    let mut out: Vec<String> = Vec::new();
    if let Some(servers) = config
        .get("dns")
        .and_then(|dns| dns.get("servers"))
        .and_then(Value::as_array)
    {
        for server in servers {
            let (raw, port) = match core {
                CoreKind::Xray => match server {
                    Value::String(value) => (Some(value.as_str()), None),
                    Value::Object(object) => (
                        object
                            .get("address")
                            .and_then(Value::as_str)
                            .or_else(|| object.get("server").and_then(Value::as_str)),
                        object
                            .get("port")
                            .and_then(Value::as_u64)
                            .and_then(|value| u16::try_from(value).ok())
                            .filter(|value| *value != 0),
                    ),
                    _ => (None, None),
                },
                CoreKind::SingBox => (
                    server
                        .get("server")
                        .and_then(Value::as_str)
                        .or_else(|| server.get("address").and_then(Value::as_str)),
                    server
                        .get("server_port")
                        .and_then(Value::as_u64)
                        .and_then(|value| u16::try_from(value).ok())
                        .filter(|value| *value != 0),
                ),
            };
            if let Some(endpoint) = raw.and_then(|raw| dns_server_endpoint(raw, port)) {
                if !out.contains(&endpoint) {
                    out.push(endpoint);
                }
            }
        }
    }
    if out.is_empty() {
        out = vec!["1.1.1.1".to_string(), "8.8.8.8".to_string()];
    }
    out
}

fn format_dns_endpoint(ip: std::net::IpAddr, port: Option<u16>) -> String {
    match port {
        Some(port) if port != 53 => match ip {
            std::net::IpAddr::V4(v4) => format!("{v4}:{port}"),
            std::net::IpAddr::V6(v6) => format!("[{v6}]:{port}"),
        },
        _ => ip.to_string(),
    }
}

fn dns_server_endpoint(raw: &str, port: Option<u16>) -> Option<String> {
    let trimmed = raw.trim();
    if let Ok(ip) = trimmed.parse::<std::net::IpAddr>() {
        return Some(format_dns_endpoint(ip, port));
    }
    let after_scheme = trimmed
        .split_once("://")
        .map(|(_, value)| value)
        .unwrap_or(trimmed);
    let host = after_scheme
        .split('/')
        .next()
        .unwrap_or(after_scheme)
        .trim();
    if let Ok(address) = host.parse::<std::net::SocketAddr>() {
        let port = port.or(Some(address.port())).filter(|value| *value != 0);
        return Some(format_dns_endpoint(address.ip(), port));
    }
    host.trim_matches(['[', ']'])
        .parse::<std::net::IpAddr>()
        .ok()
        .map(|ip| format_dns_endpoint(ip, port))
}

/// Parse the default-route interface from Linux `/proc/net/route`.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn linux_ipv4_default_interface(table: &str) -> Option<String> {
    let mut best: Option<(u32, String)> = None;
    for line in table.lines().skip(1) {
        let columns: Vec<&str> = line.split_whitespace().collect();
        if columns.len() < 8 {
            continue;
        }
        let iface = columns[0];
        if iface == "lo" || iface.starts_with("bamdad") {
            continue;
        }
        if columns[1] != "00000000" || columns[7] != "00000000" {
            continue;
        }
        let flags = u32::from_str_radix(columns[3], 16).unwrap_or(0);
        if flags & 0x1 == 0 {
            continue;
        }
        let metric = columns[6].parse::<u32>().unwrap_or(u32::MAX);
        if best
            .as_ref()
            .map_or(true, |(best_metric, _)| metric < *best_metric)
        {
            best = Some((metric, iface.to_string()));
        }
    }
    best.map(|(_, iface)| iface)
}

/// Parse the default-route interface from Linux `/proc/net/ipv6_route`.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn linux_ipv6_default_interface(table: &str) -> Option<String> {
    let mut best: Option<(u32, String)> = None;
    for line in table.lines() {
        let columns: Vec<&str> = line.split_whitespace().collect();
        if columns.len() < 10 {
            continue;
        }
        let iface = columns[9];
        if iface == "lo" || iface.starts_with("bamdad") {
            continue;
        }
        if columns[0].len() != 32
            || columns[0].bytes().any(|byte| byte != b'0')
            || columns[1] != "00"
        {
            continue;
        }
        let flags = u32::from_str_radix(columns[8], 16).unwrap_or(0);
        if flags & 0x1 == 0 {
            continue;
        }
        let metric = u32::from_str_radix(columns[5], 16).unwrap_or(u32::MAX);
        if best
            .as_ref()
            .map_or(true, |(best_metric, _)| metric < *best_metric)
        {
            best = Some((metric, iface.to_string()));
        }
    }
    best.map(|(_, iface)| iface)
}

#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn macos_route_interface(output: &str) -> Option<String> {
    output.lines().find_map(|line| {
        line.trim()
            .strip_prefix("interface:")
            .map(|iface| iface.trim().to_string())
            .filter(|iface| !iface.is_empty())
    })
}

#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
fn windows_default_interface(output: &str) -> Option<String> {
    output
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty() && !line.starts_with("bamdad"))
        .map(ToOwned::to_owned)
}

fn desktop_physical_interface() -> Option<String> {
    #[cfg(target_os = "linux")]
    {
        if let Some(iface) = std::fs::read_to_string("/proc/net/route")
            .ok()
            .and_then(|table| linux_ipv4_default_interface(&table))
        {
            return Some(iface);
        }
        return std::fs::read_to_string("/proc/net/ipv6_route")
            .ok()
            .and_then(|table| linux_ipv6_default_interface(&table));
    }
    #[cfg(target_os = "macos")]
    {
        for binary in ["/sbin/route", "route"] {
            if let Ok(output) = std::process::Command::new(binary)
                .args(["-n", "get", "default"])
                .output()
            {
                if let Some(iface) = macos_route_interface(&String::from_utf8_lossy(&output.stdout))
                {
                    return Some(iface);
                }
            }
        }
        return None;
    }
    #[cfg(target_os = "windows")]
    {
        let mut command = std::process::Command::new("powershell");
        crate::process::hide_console(&mut command);
        let output = command
            .args([
                "-NoProfile",
                "-NonInteractive",
                "-Command",
                "(Get-NetRoute -DestinationPrefix '0.0.0.0/0' -ErrorAction SilentlyContinue | Where-Object { $_.InterfaceAlias -notlike 'bamdad*' } | Sort-Object { $_.RouteMetric + $_.InterfaceMetric } | Select-Object -First 1 -ExpandProperty InterfaceAlias)",
            ])
            .output()
            .ok()?;
        return windows_default_interface(&String::from_utf8_lossy(&output.stdout));
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
    {
        None
    }
}

fn bind_direct_outbounds(
    core: CoreKind,
    object: &mut serde_json::Map<String, Value>,
    interface: &str,
) -> bool {
    let Some(outbounds) = object.get_mut("outbounds").and_then(Value::as_array_mut) else {
        return false;
    };
    let mut bound_direct = false;
    for outbound in outbounds {
        let Some(map) = outbound.as_object_mut() else {
            continue;
        };
        match core {
            CoreKind::Xray => {
                let protocol = map
                    .get("protocol")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_ascii_lowercase();
                if protocol != "freedom" && protocol != "direct" {
                    continue;
                }
                let stream = map
                    .entry("streamSettings".to_string())
                    .or_insert_with(|| json!({}));
                if !stream.is_object() {
                    continue;
                }
                let sockopt = stream
                    .as_object_mut()
                    .unwrap()
                    .entry("sockopt".to_string())
                    .or_insert_with(|| json!({}));
                if !sockopt.is_object() {
                    continue;
                }
                let sockopt = sockopt.as_object_mut().unwrap();
                let has_interface = sockopt
                    .get("interface")
                    .and_then(Value::as_str)
                    .is_some_and(|value| !value.trim().is_empty());
                if !has_interface {
                    sockopt.insert("interface".into(), json!(interface));
                }
                bound_direct = true;
            }
            CoreKind::SingBox => {
                let kind = map
                    .get("type")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_ascii_lowercase();
                if kind != "direct" && kind != "freedom" {
                    continue;
                }
                let has_interface = map
                    .get("bind_interface")
                    .and_then(Value::as_str)
                    .is_some_and(|value| !value.trim().is_empty());
                if !has_interface {
                    map.insert("bind_interface".into(), json!(interface));
                }
                bound_direct = true;
            }
        }
    }
    bound_direct
}

/// A bound Xray direct outbound cannot reach the helper's loopback DNS relay.
/// Add an unbound freedom outbound and route the relay endpoint to it ahead of
/// the profile's private-IP direct rule.
fn ensure_xray_loopback_relay_route(object: &mut serde_json::Map<String, Value>) {
    let existing_tags: Vec<String> = object
        .get("outbounds")
        .and_then(Value::as_array)
        .map(|outbounds| {
            outbounds
                .iter()
                .filter_map(|outbound| {
                    outbound
                        .get("tag")
                        .and_then(Value::as_str)
                        .map(ToOwned::to_owned)
                })
                .collect()
        })
        .unwrap_or_default();
    let mut tag = "bamdad-dns-relay".to_string();
    let mut suffix = 1u32;
    while existing_tags.iter().any(|existing| existing == &tag) {
        tag = format!("bamdad-dns-relay-{suffix}");
        suffix += 1;
    }
    if let Some(outbounds) = object.get_mut("outbounds").and_then(Value::as_array_mut) {
        outbounds.push(json!({
            "tag": tag,
            "protocol": "freedom",
            "settings": {}
        }));
    }
    let routing = object
        .entry("routing".to_string())
        .or_insert_with(|| json!({ "rules": [] }));
    if !routing.is_object() {
        *routing = json!({ "rules": [] });
    }
    let rules = routing
        .as_object_mut()
        .unwrap()
        .entry("rules".to_string())
        .or_insert_with(|| json!([]));
    if !rules.is_array() {
        *rules = json!([]);
    }
    if let Some(rules) = rules.as_array_mut() {
        rules.insert(
            0,
            json!({
                "type": "field",
                "ip": ["127.0.0.1/32"],
                "port": DESKTOP_DNS_RELAY_PORT,
                "outboundTag": tag
            }),
        );
    }
}

/// In desktop tunnel mode the core's own direct/freedom sockets would be
/// captured by the TUN and loop back through tun2socks. Bind them to the
/// physical interface before the helper installs the tunnel, and avoid
/// sing-box's dynamic default-interface watcher switching to the TUN.
fn prepare_desktop_tunnel_outbounds(
    core: CoreKind,
    object: &mut serde_json::Map<String, Value>,
    settings: &AppSettings,
) {
    if cfg!(target_os = "android") || !settings.tunnel_mode {
        return;
    }
    if core == CoreKind::SingBox {
        if let Some(route) = object.get_mut("route").and_then(Value::as_object_mut) {
            route.insert("auto_detect_interface".into(), json!(false));
        }
    }
    let Some(interface) = desktop_physical_interface() else {
        return;
    };
    let bound_direct = bind_direct_outbounds(core, object, &interface);
    if core == CoreKind::Xray && bound_direct {
        ensure_xray_loopback_relay_route(object);
    }
}

pub(crate) fn ensure_dns_route(
    core: CoreKind,
    object: &mut serde_json::Map<String, Value>,
    settings: &AppSettings,
) {
    let relay = !cfg!(target_os = "android") && settings.tunnel_mode;
    match core {
        CoreKind::Xray => {
            let custom = custom_dns_servers(settings);
            if relay {
                let dns = object.entry("dns".to_string()).or_insert_with(|| json!({}));
                if !dns.is_object() {
                    *dns = json!({});
                }
                if let Some(dns) = dns.as_object_mut() {
                    dns.insert(
                        "servers".into(),
                        json!([format!(
                            "tcp://{DESKTOP_DNS_RELAY_HOST}:{DESKTOP_DNS_RELAY_PORT}"
                        )]),
                    );
                }
            } else if !custom.is_empty() {
                let servers: Vec<String> = custom
                    .iter()
                    .map(|address| {
                        if address.contains(':') {
                            format!("tcp://[{address}]")
                        } else {
                            format!("tcp://{address}")
                        }
                    })
                    .collect();
                let dns = object.entry("dns".to_string()).or_insert_with(|| json!({}));
                if !dns.is_object() {
                    *dns = json!({});
                }
                if let Some(dns) = dns.as_object_mut() {
                    dns.insert("servers".into(), json!(servers));
                }
            } else if !object.contains_key("dns") {
                object.insert(
                    "dns".into(),
                    json!({
                        // Plain DNS over TCP travels as a normal proxied TCP
                        // stream. DoH uses HTTP/2, which some Shadowsocks
                        // WS/TLS servers close; when that happened every
                        // domain failed while IP probes still looked healthy.
                        "servers": ["tcp://1.1.1.1", "tcp://8.8.8.8"]
                    }),
                );
            }
            if !object.contains_key("outbounds") {
                object.insert("outbounds".into(), json!([]));
            }
            if let Some(outbounds) = object.get_mut("outbounds").and_then(Value::as_array_mut) {
                if !outbounds
                    .iter()
                    .any(|outbound| outbound.get("protocol").and_then(Value::as_str) == Some("dns"))
                {
                    outbounds.push(json!({ "tag": "dns-out", "protocol": "dns" }));
                }
            }
            if !object.contains_key("routing") {
                object.insert("routing".into(), json!({ "rules": [] }));
            }
            if let Some(routing) = object.get_mut("routing").and_then(Value::as_object_mut) {
                let rules = routing
                    .entry("rules".to_string())
                    .or_insert_with(|| json!([]));
                if let Some(rules) = rules.as_array_mut() {
                    let has_dns_rule = rules.iter().any(|rule| {
                        rule.get("port").and_then(Value::as_u64) == Some(53)
                            || rule.get("outboundTag").and_then(Value::as_str) == Some("dns-out")
                    });
                    if !has_dns_rule {
                        rules.insert(
                            0,
                            json!({
                                "type": "field",
                                "port": 53,
                                "outboundTag": "dns-out"
                            }),
                        );
                    }
                }
            }
        }
        CoreKind::SingBox => {
            let custom = custom_dns_servers(settings);
            if relay {
                let old_tags: std::collections::HashSet<String> = object
                    .get("dns")
                    .and_then(|dns| dns.get("servers"))
                    .and_then(Value::as_array)
                    .map(|servers| {
                        servers
                            .iter()
                            .filter_map(|server| {
                                server
                                    .get("tag")
                                    .and_then(Value::as_str)
                                    .map(ToOwned::to_owned)
                            })
                            .filter(|tag| !tag.is_empty())
                            .collect()
                    })
                    .unwrap_or_default();
                let new_tag = object
                    .get("dns")
                    .and_then(|dns| dns.get("servers"))
                    .and_then(Value::as_array)
                    .and_then(|servers| servers.first())
                    .and_then(|server| server.get("tag"))
                    .and_then(Value::as_str)
                    .filter(|tag| !tag.is_empty())
                    .unwrap_or("dns-1")
                    .to_string();
                let dns = object.entry("dns".to_string()).or_insert_with(|| json!({}));
                if !dns.is_object() {
                    *dns = json!({});
                }
                if let Some(dns) = dns.as_object_mut() {
                    dns.insert(
                        "servers".into(),
                        json!([{
                            "type": "tcp",
                            "tag": new_tag,
                            "server": DESKTOP_DNS_RELAY_HOST,
                            "server_port": DESKTOP_DNS_RELAY_PORT
                        }]),
                    );
                }
                if !old_tags.is_empty() {
                    rewrite_dns_tag_references(object, &old_tags, &new_tag);
                }
            } else if !custom.is_empty() {
                // Remember tags from the replaced DNS server list and migrate
                // rules/final/default resolver references to the new first
                // server. Leaving them pointed at removed tags fails startup or
                // routes lookups to a missing resolver.
                let old_tags: std::collections::HashSet<String> = object
                    .get("dns")
                    .and_then(|dns| dns.get("servers"))
                    .and_then(Value::as_array)
                    .map(|servers| {
                        servers
                            .iter()
                            .filter_map(|server| {
                                server
                                    .get("tag")
                                    .and_then(Value::as_str)
                                    .map(ToOwned::to_owned)
                            })
                            .filter(|tag| !tag.is_empty())
                            .collect()
                    })
                    .unwrap_or_default();
                let new_tag = "dns-1";
                let servers: Vec<Value> = custom
                    .iter()
                    .enumerate()
                    .map(|(index, address)| {
                        json!({
                            "type": "tcp",
                            "tag": format!("dns-{}", index + 1),
                            "server": address
                        })
                    })
                    .collect();
                let dns = object.entry("dns".to_string()).or_insert_with(|| json!({}));
                if !dns.is_object() {
                    *dns = json!({});
                }
                if let Some(dns) = dns.as_object_mut() {
                    dns.insert("servers".into(), json!(servers));
                }
                if !old_tags.is_empty() {
                    rewrite_dns_tag_references(object, &old_tags, new_tag);
                }
            } else if !object.contains_key("dns") {
                object.insert(
                    "dns".into(),
                    json!({
                        "servers": [
                            { "type": "tcp", "tag": "dns-1", "server": "1.1.1.1" },
                            { "type": "tcp", "tag": "dns-2", "server": "8.8.8.8" }
                        ]
                    }),
                );
            }

            // sing-box 1.13+ removed the DNS outbound. Use rule actions and
            // an explicit default domain resolver instead.
            let resolver_tag = object
                .get("dns")
                .and_then(|dns| dns.get("servers"))
                .and_then(Value::as_array)
                .and_then(|servers| servers.first())
                .and_then(|server| server.get("tag"))
                .and_then(Value::as_str)
                .filter(|tag| !tag.is_empty())
                .map(ToOwned::to_owned);

            if !object.contains_key("route") {
                object.insert("route".into(), json!({ "rules": [] }));
            }
            if let Some(route) = object.get_mut("route").and_then(Value::as_object_mut) {
                if !route.contains_key("default_domain_resolver") {
                    if let Some(resolver_tag) = resolver_tag {
                        route.insert("default_domain_resolver".into(), json!(resolver_tag));
                    }
                }
                let rules = route
                    .entry("rules".to_string())
                    .or_insert_with(|| json!([]));
                if let Some(rules) = rules.as_array_mut() {
                    let has_dns_rule = rules.iter().any(|rule| {
                        rule.get("action").and_then(Value::as_str) == Some("hijack-dns")
                            || rule.get("port").and_then(Value::as_u64) == Some(53)
                    });
                    if !has_dns_rule {
                        rules.insert(0, json!({ "port": 53, "action": "hijack-dns" }));
                    }
                }
            }
        }
    }
}

/// Xray 26.12 removed the legacy nested outbound shapes (`settings.vnext` for
/// VLESS/VMess and `settings.servers` for Trojan/Shadowsocks) and now rejects
/// them. Migrate stored/custom configs in memory so older profiles keep
/// working with the bundled core.
fn migrate_legacy_xray_outbounds(object: &mut serde_json::Map<String, Value>) {
    let Some(outbounds) = object.get_mut("outbounds").and_then(Value::as_array_mut) else {
        return;
    };
    for outbound in outbounds {
        let Some(outbound) = outbound.as_object_mut() else {
            continue;
        };
        let protocol = outbound
            .get("protocol")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_ascii_lowercase();
        let Some(settings) = outbound.get_mut("settings").and_then(Value::as_object_mut) else {
            continue;
        };
        match protocol.as_str() {
            "vless" | "vmess" => {
                let legacy = settings.remove("vnext");
                if let Some(server) = legacy
                    .as_ref()
                    .and_then(Value::as_array)
                    .and_then(|servers| servers.first())
                    .and_then(Value::as_object)
                {
                    if !settings.contains_key("address") {
                        if let Some(address) = server.get("address") {
                            settings.insert("address".into(), address.clone());
                        }
                    }
                    if !settings.contains_key("port") {
                        if let Some(port) = server.get("port") {
                            settings.insert("port".into(), port.clone());
                        }
                    }
                    if let Some(user) = server
                        .get("users")
                        .and_then(Value::as_array)
                        .and_then(|users| users.first())
                        .and_then(Value::as_object)
                    {
                        let copy = |settings: &mut serde_json::Map<String, Value>,
                                    key: &str,
                                    from: &str| {
                            if !settings.contains_key(key) {
                                if let Some(value) = user.get(from) {
                                    settings.insert(key.to_string(), value.clone());
                                }
                            }
                        };
                        copy(settings, "id", "id");
                        copy(settings, "flow", "flow");
                        if protocol == "vless" {
                            copy(settings, "encryption", "encryption");
                        } else {
                            copy(settings, "security", "security");
                        }
                    }
                }
                if protocol == "vless"
                    && settings
                        .get("encryption")
                        .and_then(Value::as_str)
                        .is_none_or(str::is_empty)
                {
                    settings.insert("encryption".into(), json!("none"));
                }
                if protocol == "vmess"
                    && settings
                        .get("security")
                        .and_then(Value::as_str)
                        .is_none_or(str::is_empty)
                {
                    settings.insert("security".into(), json!("auto"));
                }
            }
            "trojan" | "shadowsocks" => {
                let legacy = settings.remove("servers");
                if let Some(server) = legacy
                    .as_ref()
                    .and_then(Value::as_array)
                    .and_then(|servers| servers.first())
                    .and_then(Value::as_object)
                {
                    for key in ["address", "port", "password", "method"] {
                        if !settings.contains_key(key) {
                            if let Some(value) = server.get(key) {
                                settings.insert(key.to_string(), value.clone());
                            }
                        }
                    }
                }
                if protocol == "trojan" {
                    settings.remove("flow");
                }
            }
            _ => {}
        }
    }
}

/// Final preparation before the config is handed to the core:
/// * align inbound ports with user settings,
/// * inject the telemetry endpoint in the core's native format.
pub fn prepare_config(
    core: CoreKind,
    config: &Value,
    settings: &AppSettings,
    api_port: u16,
) -> Result<Value> {
    let mut config = config.clone();
    let object = config.as_object_mut().ok_or_else(|| {
        crate::error::CoreError::InvalidLink("config must be a JSON object".into())
    })?;

    // Core stdout/stderr is forwarded to the UI log. A custom config asking
    // for info/debug logging can emit per-connection lines faster than the
    // Android UI can process and freeze the event loop; keep diagnostics at
    // warning level unless an explicit test hook raises Xray's level later.
    let (log_key, log_level) = match core {
        CoreKind::Xray => ("loglevel", "warning"),
        CoreKind::SingBox => ("level", "warn"),
    };
    let log = object.entry("log").or_insert_with(|| json!({}));
    if !log.is_object() {
        *log = json!({});
    }
    if let Some(log) = log.as_object_mut() {
        log.insert(log_key.into(), json!(log_level));
    }

    let mut has_socks = false;
    let mut has_http = false;
    let mut has_inbounds_array = false;

    if let Some(inbounds) = object.get_mut("inbounds").and_then(Value::as_array_mut) {
        has_inbounds_array = true;
        for inbound in inbounds.iter_mut() {
            let Some(inbound) = inbound.as_object_mut() else {
                continue;
            };
            let tag = inbound
                .get("tag")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let protocol = inbound
                .get("protocol")
                .or_else(|| inbound.get("type"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let is_mixed = protocol == "mixed";
            let port_key = if core == CoreKind::Xray {
                "port"
            } else {
                "listen_port"
            };

            if is_mixed
                || tag == "socks"
                || protocol == "socks"
                || tag == "http"
                || protocol == "http"
            {
                // These managed listeners are consumed by the app itself and
                // local system proxy without credentials. Force loopback and
                // no-auth so a custom config cannot expose the local proxy on
                // all interfaces or require credentials the app never sends.
                inbound.insert("listen".into(), json!("127.0.0.1"));
                if core == CoreKind::Xray {
                    match protocol.as_str() {
                        "http" => {
                            inbound.insert("settings".into(), json!({}));
                        }
                        _ => {
                            let inbound_settings = inbound
                                .entry("settings".to_string())
                                .or_insert_with(|| json!({}));
                            if !inbound_settings.is_object() {
                                *inbound_settings = json!({});
                            }
                            if let Some(object) = inbound_settings.as_object_mut() {
                                object.insert("auth".into(), json!("noauth"));
                            }
                        }
                    }
                } else {
                    inbound.remove("users");
                }
            }
            if is_mixed {
                inbound.insert(port_key.into(), json!(settings.http_port));
                has_http = true;
            } else if tag == "socks" || protocol == "socks" {
                inbound.insert(port_key.into(), json!(settings.socks_port));
                has_socks = true;
            } else if tag == "http" || protocol == "http" {
                inbound.insert(port_key.into(), json!(settings.http_port));
                has_http = true;
            }
        }

        // The Android VPN always needs a SOCKS listener on the managed port,
        // and the desktop system proxy needs the HTTP listener too. Add them
        // when a custom/profile config does not provide them.
        if !has_socks {
            inbounds.push(managed_socks_inbound(core, settings.socks_port));
        }
        if !has_http {
            inbounds.push(managed_http_inbound(core, settings.http_port));
        }
    }

    if !has_inbounds_array {
        object.insert(
            "inbounds".into(),
            json!([
                managed_socks_inbound(core, settings.socks_port),
                managed_http_inbound(core, settings.http_port)
            ]),
        );
    }

    match core {
        CoreKind::Xray => {
            migrate_legacy_xray_outbounds(object);
            object.insert(
                "api".into(),
                json!({
                    "tag": "api",
                    "listen": format!("{}:{}", settings.api_addr, api_port),
                    "services": ["StatsService"]
                }),
            );
            object.insert("stats".into(), json!({}));
            // Preserve a custom config's policy levels/timeouts; only ensure
            // the system telemetry flags are present.
            let policy = object.entry("policy").or_insert_with(|| json!({}));
            if let Some(policy) = policy.as_object_mut() {
                let system = policy.entry("system").or_insert_with(|| json!({}));
                if let Some(system) = system.as_object_mut() {
                    system.insert("statsOutboundUplink".into(), json!(true));
                    system.insert("statsOutboundDownlink".into(), json!(true));
                }
            }
        }
        CoreKind::SingBox => {
            let experimental = object.entry("experimental").or_insert_with(|| json!({}));
            let experimental = experimental.as_object_mut().ok_or_else(|| {
                crate::error::CoreError::InvalidLink(
                    "sing-box experimental must be an object".into(),
                )
            })?;
            experimental.insert(
                "clash_api".into(),
                json!({
                    "external_controller": format!("{}:{}", settings.api_addr, api_port)
                }),
            );
        }
    }

    ensure_dns_route(core, object, settings);
    prepare_desktop_tunnel_outbounds(core, object, settings);

    // Android bans the netlink socket that sing-box's CLI network monitor
    // uses for automatic interface detection. The VPN already binds traffic
    // through the app's physical network, so disable it on Android.
    if core == CoreKind::SingBox && cfg!(target_os = "android") {
        if let Some(route) = object.get_mut("route").and_then(Value::as_object_mut) {
            route.insert("auto_detect_interface".into(), json!(false));
        }
    }

    Ok(config)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_store(ids: &[(&str, u16)]) -> Store {
        let mut store = Store::default();
        store.profiles = ids
            .iter()
            .map(|(name, port)| Profile {
                id: (*name).to_string(),
                name: (*name).to_string(),
                core: CoreKind::Xray,
                transport: Transport::Proxy,
                protocol: "vless".to_string(),
                address: "203.0.113.10".to_string(),
                port: *port,
                config: json!({}),
                raw_config: None,
                source: None,
                group_id: None,
                group_name: None,
                group_url: None,
                auth_user: None,
                auth_pass: None,
                name_customized: false,
                subscription_state: None,
                config_customized: false,
            })
            .collect();
        store.selected_id = Some(ids[0].0.to_string());
        store
    }

    fn grouped_profile(id: &str, group: &str, port: u16) -> Profile {
        Profile {
            id: id.to_string(),
            name: id.to_string(),
            core: CoreKind::Xray,
            transport: Transport::Proxy,
            protocol: "vless".to_string(),
            address: "203.0.113.10".to_string(),
            port,
            config: json!({}),
            raw_config: None,
            source: Some(format!("vless://{id}")),
            group_id: Some(group.to_string()),
            group_name: Some(group.to_string()),
            group_url: None,
            auth_user: None,
            auth_pass: None,
            name_customized: false,
            subscription_state: None,
            config_customized: false,
        }
    }

    #[test]
    fn country_cidr_lists_are_bundled_and_valid() {
        for code in BYPASS_COUNTRIES {
            let cidrs = country_cidrs(code);
            assert!(!cidrs.is_empty(), "{code} has no CIDRs");
            assert!(
                cidrs.iter().all(|cidr| cidr.contains('/')),
                "{code} has a non-CIDR entry"
            );
            assert!(
                cidrs.iter().any(|cidr| cidr.contains('.')),
                "{code} has no IPv4"
            );
            assert!(
                cidrs.iter().any(|cidr| cidr.contains(':')),
                "{code} has no IPv6"
            );
        }
        assert!(country_cidrs("ir").len() == country_cidrs("IR").len());
        assert!(country_cidrs("ZZ").is_empty());
    }

    #[test]
    fn replacing_a_group_keeps_its_position() {
        let mut store = Store::default();
        store.profiles = vec![
            grouped_profile("a", "first", 443),
            grouped_profile("b1", "second", 443),
            grouped_profile("b2", "second", 443),
            grouped_profile("c", "third", 443),
        ];

        store.replace_group(
            "second",
            vec![
                grouped_profile("b3", "second", 443),
                grouped_profile("b4", "second", 443),
            ],
        );

        let ids: Vec<&str> = store.profiles.iter().map(|p| p.id.as_str()).collect();
        assert_eq!(ids, vec!["a", "b3", "b4", "c"]);
    }

    #[test]
    fn removes_detached_subscription_edits_once_refreshed() {
        let mut store = Store::default();
        let mut subscription = grouped_profile("node", "sub", 443);
        subscription.name = "✅ DontDelete".into();
        subscription.group_url = Some("https://example.com/sub".into());

        let mut detached = grouped_profile("detached", "sub", 443);
        detached.name = "✅ DontDelete".into();
        detached.group_id = None;
        detached.group_name = None;
        detached.group_url = None;
        detached.source = None;
        detached.config_customized = true;

        store.profiles = vec![subscription, detached];
        store.selected_id = Some("detached".to_string());
        assert_eq!(store.remove_orphaned_subscription_edits(), 1);
        assert_eq!(store.profiles.len(), 1);
        assert_eq!(store.profiles[0].id, "node");
        assert_eq!(store.selected_id.as_deref(), Some("node"));
    }

    #[test]
    fn group_sequence_follows_custom_order() {
        let mut store = test_store(&[("a", 443), ("b", 443), ("c", 443)]);
        store.group_order.insert(
            "default".to_string(),
            vec!["c".to_string(), "a".to_string(), "b".to_string()],
        );
        let ids: Vec<&str> = store
            .group_sequence("a")
            .iter()
            .map(|profile| profile.id.as_str())
            .collect();
        assert_eq!(ids, vec!["c", "a", "b"]);
    }

    #[test]
    fn store_saves_atomically() {
        let dir = std::env::temp_dir().join(format!("bamdad-store-{}", new_id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("profiles.json");

        let mut store = Store::default();
        store.settings.socks_port = 1111;
        store.save(&path).unwrap();
        assert!(
            !dir.join("profiles.json.tmp").exists(),
            "temp file left behind"
        );

        store.settings.socks_port = 2222;
        store.save(&path).unwrap();
        let reloaded = Store::load_or_default(&path);
        assert_eq!(reloaded.settings.socks_port, 2222);

        std::fs::remove_dir_all(&dir).ok();
    }

    #[cfg(unix)]
    #[test]
    fn store_permissions_are_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("bamdad-perms-{}", new_id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("profiles.json");
        std::fs::write(&path, "{}").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        let store = Store::load_or_default(&path);
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        store.save(&path).unwrap();
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn concurrent_saves_never_mix_payloads() {
        let dir = std::env::temp_dir().join(format!("bamdad-concurrent-{}", new_id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("profiles.json");

        let mut handles = Vec::new();
        for port in 2000..2008u16 {
            let path = path.clone();
            handles.push(std::thread::spawn(move || {
                let mut store = Store::default();
                store.settings.socks_port = port;
                for _ in 0..5 {
                    store.save(&path).unwrap();
                }
                port
            }));
        }
        for handle in handles {
            handle.join().unwrap();
        }

        let reloaded = Store::load_or_default(&path);
        assert!(
            (2000..2008).contains(&reloaded.settings.socks_port),
            "store is a mixture: {}",
            reloaded.settings.socks_port
        );
        let leftovers: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .filter_map(|entry| entry.ok())
            .filter(|entry| entry.file_name().to_string_lossy().ends_with(".tmp"))
            .collect();
        assert!(leftovers.is_empty(), "temp files left behind");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn settings_default_bypass_cidrs_when_missing() {
        let legacy = json!({ "socks_port": 1080, "http_port": 1081 });
        let settings: AppSettings = serde_json::from_value(legacy).unwrap();
        assert!(settings.bypass_cidrs.is_empty());
        assert!(settings.bypass_countries.is_empty());
        assert_eq!(settings.split_mode, "off");
        assert_eq!(settings.reconnect_attempts, DEFAULT_RECONNECT_ATTEMPTS);
        assert_eq!(
            settings.reconnect_max_delay_secs,
            DEFAULT_RECONNECT_MAX_DELAY_SECS
        );
        assert!(settings.dns_cache_enabled);
        assert_eq!(settings.dns_cache_ttl_secs, DEFAULT_DNS_CACHE_TTL_SECS);
        assert_eq!(MIN_DNS_CACHE_TTL_SECS, 30);
        assert_eq!(MAX_DNS_CACHE_TTL_SECS, 86_400);
        assert!(MIN_DNS_CACHE_TTL_SECS < DEFAULT_DNS_CACHE_TTL_SECS);
        assert!(DEFAULT_DNS_CACHE_TTL_SECS < MAX_DNS_CACHE_TTL_SECS);
        // Missing fields use the desktop default, while an explicit opt-out
        // in an existing store is preserved.
        assert_eq!(settings.system_proxy, !cfg!(target_os = "android"));
        let explicit: AppSettings =
            serde_json::from_value(json!({ "system_proxy": false })).unwrap();
        assert!(!explicit.system_proxy);

        let stored = serde_json::to_value(AppSettings {
            bypass_cidrs: "192.168.0.0/16, 10.0.0.0/8".to_string(),
            ..AppSettings::default()
        })
        .unwrap();
        assert_eq!(stored["bypass_cidrs"], "192.168.0.0/16, 10.0.0.0/8");
    }

    #[test]
    fn preserves_custom_xray_policy_levels() {
        let mut config = default_profile().config;
        config["policy"] = json!({
            "levels": { "8": { "connIdle": 300, "handshake": 4 } },
            "system": {}
        });
        let prepared =
            prepare_config(CoreKind::Xray, &config, &AppSettings::default(), 12345).unwrap();
        assert_eq!(prepared["policy"]["levels"]["8"]["connIdle"], json!(300));
        assert_eq!(prepared["policy"]["levels"]["8"]["handshake"], json!(4));
        assert_eq!(
            prepared["policy"]["system"]["statsOutboundUplink"],
            json!(true)
        );
    }

    #[test]
    fn custom_config_log_levels_are_kept_at_warning() {
        let mut xray = default_profile().config;
        xray["log"] = json!({ "loglevel": "debug", "access": "/tmp/a.log" });
        let prepared =
            prepare_config(CoreKind::Xray, &xray, &AppSettings::default(), 12345).unwrap();
        assert_eq!(prepared["log"]["loglevel"], json!("warning"));
        assert_eq!(prepared["log"]["access"], json!("/tmp/a.log"));

        let mut singbox = default_profiles().remove(1).config;
        singbox["log"] = json!({ "level": "trace", "timestamp": true });
        let prepared =
            prepare_config(CoreKind::SingBox, &singbox, &AppSettings::default(), 23456).unwrap();
        assert_eq!(prepared["log"]["level"], json!("warn"));
        assert_eq!(prepared["log"]["timestamp"], json!(true));
    }

    #[test]
    fn injects_xray_telemetry() {
        let settings = AppSettings::default();
        let config =
            prepare_config(CoreKind::Xray, &default_profile().config, &settings, 12345).unwrap();
        assert_eq!(config["api"]["listen"], "127.0.0.1:12345");
        assert_eq!(config["stats"], json!({}));
        assert_eq!(
            config["policy"]["system"]["statsOutboundUplink"],
            json!(true)
        );
        assert!(config["dns"]["servers"].is_array());
        assert!(config["outbounds"]
            .as_array()
            .unwrap()
            .iter()
            .any(|outbound| outbound["protocol"] == "dns"));
    }

    #[test]
    fn migrates_legacy_nested_xray_outbound_settings() {
        let input = json!({
            "outbounds": [
                {
                    "tag": "vless",
                    "protocol": "vless",
                    "settings": {
                        "vnext": [{
                            "address": "v.example.com",
                            "port": 443,
                            "users": [{
                                "id": "11111111-2222-3333-4444-555555555555",
                                "encryption": "none",
                                "flow": "xtls-rprx-vision"
                            }]
                        }]
                    }
                },
                {
                    "tag": "vmess",
                    "protocol": "vmess",
                    "settings": {
                        "vnext": [{
                            "address": "m.example.com",
                            "port": 8443,
                            "users": [{
                                "id": "11111111-2222-3333-4444-555555555555",
                                "security": "aes-128-gcm",
                                "alterId": 0
                            }]
                        }]
                    }
                },
                {
                    "tag": "trojan",
                    "protocol": "trojan",
                    "settings": {
                        "servers": [{
                            "address": "t.example.com",
                            "port": 443,
                            "password": "p:a:ss"
                        }]
                    }
                },
                {
                    "tag": "ss",
                    "protocol": "shadowsocks",
                    "settings": {
                        "servers": [{
                            "address": "s.example.com",
                            "port": 8388,
                            "method": "aes-256-gcm",
                            "password": "secret"
                        }]
                    }
                },
                { "tag": "direct", "protocol": "freedom" }
            ]
        });
        let prepared =
            prepare_config(CoreKind::Xray, &input, &AppSettings::default(), 12345).unwrap();
        let outbounds = prepared["outbounds"].as_array().unwrap();
        assert_eq!(
            outbounds[0]["settings"],
            json!({
                "address": "v.example.com",
                "port": 443,
                "id": "11111111-2222-3333-4444-555555555555",
                "encryption": "none",
                "flow": "xtls-rprx-vision"
            })
        );
        assert!(outbounds[0]["settings"].get("vnext").is_none());
        assert_eq!(
            outbounds[1]["settings"],
            json!({
                "address": "m.example.com",
                "port": 8443,
                "id": "11111111-2222-3333-4444-555555555555",
                "security": "aes-128-gcm"
            })
        );
        assert_eq!(
            outbounds[2]["settings"],
            json!({"address": "t.example.com", "port": 443, "password": "p:a:ss"})
        );
        assert_eq!(
            outbounds[3]["settings"],
            json!({
                "address": "s.example.com",
                "port": 8388,
                "method": "aes-256-gcm",
                "password": "secret"
            })
        );
        assert!(outbounds[2]["settings"].get("servers").is_none());
        assert!(outbounds[3]["settings"].get("servers").is_none());
        assert_eq!(outbounds[4]["protocol"], "freedom");
    }

    #[test]
    fn generated_xray_routing_does_not_resolve_every_domain() {
        let settings = AppSettings::default();
        let spec = crate::link::parse(
            None,
            "vless://11111111-2222-3333-4444-555555555555@example.com:443?security=tls#test",
        )
        .unwrap();
        let generated = config_from_spec(CoreKind::Xray, &spec);
        let prepared =
            prepare_config(CoreKind::Xray, &generated, &settings, 12345).unwrap();
        assert_eq!(prepared["routing"]["domainStrategy"], json!("AsIs"));
    }

    #[test]
    fn custom_dns_replaces_proxy_defaults() {
        let mut settings = AppSettings::default();
        settings.custom_dns = "9.9.9.9, 149.112.112.112\n2620:fe::fe".to_string();

        let xray =
            prepare_config(CoreKind::Xray, &default_profile().config, &settings, 12345).unwrap();
        assert_eq!(
            xray["dns"]["servers"],
            json!([
                "tcp://9.9.9.9",
                "tcp://149.112.112.112",
                "tcp://[2620:fe::fe]"
            ])
        );

        let profile = default_profiles().remove(1);
        let singbox = prepare_config(CoreKind::SingBox, &profile.config, &settings, 23456).unwrap();
        assert_eq!(singbox["dns"]["servers"][0]["type"], "tcp");
        assert_eq!(singbox["dns"]["servers"][0]["server"], "9.9.9.9");
        assert_eq!(singbox["dns"]["servers"][2]["server"], "2620:fe::fe");
    }

    #[test]
    fn custom_dns_migrates_singbox_rule_tags() {
        let mut settings = AppSettings::default();
        settings.custom_dns = "9.9.9.9, 149.112.112.112".to_string();
        let config = json!({
            "dns": {
                "servers": [
                    { "type": "udp", "tag": "google", "server": "8.8.8.8" },
                    { "type": "udp", "tag": "cloudflare", "server": "1.1.1.1" }
                ],
                "final": "google",
                "rules": [
                    { "domain": ["example.com"], "server": "cloudflare" },
                    { "action": "route", "server": "google", "outbound": "any" }
                ]
            },
            "route": {
                "default_domain_resolver": "google",
                "rules": [
                    { "action": "resolve", "server": "cloudflare" },
                    { "domain": ["test.invalid"], "server": "google" }
                ]
            },
            "outbounds": [{ "type": "direct", "tag": "direct" }]
        });
        let prepared = prepare_config(CoreKind::SingBox, &config, &settings, 23456).unwrap();
        assert_eq!(prepared["dns"]["servers"][0]["tag"], "dns-1");
        assert_eq!(prepared["dns"]["servers"][1]["server"], "149.112.112.112");
        assert_eq!(prepared["dns"]["final"], "dns-1");
        assert_eq!(prepared["dns"]["rules"][0]["server"], "dns-1");
        assert_eq!(prepared["dns"]["rules"][1]["server"], "dns-1");
        assert_eq!(prepared["route"]["default_domain_resolver"], "dns-1");
        // ensure_dns_route prepends the hijack-dns rule at index 0.
        assert_eq!(prepared["route"]["rules"][0]["action"], "hijack-dns");
        assert_eq!(prepared["route"]["rules"][1]["server"], "dns-1");
        assert_eq!(prepared["route"]["rules"][2]["server"], "dns-1");
    }

    #[test]
    fn tunnel_mode_routes_proxy_dns_through_desktop_relay() {
        let settings = AppSettings {
            tunnel_mode: true,
            ..AppSettings::default()
        };
        let xray =
            prepare_config(CoreKind::Xray, &default_profile().config, &settings, 12345).unwrap();
        assert_eq!(xray["dns"]["servers"], json!(["tcp://127.0.0.1:15353"]));
        assert!(xray["routing"]["rules"]
            .as_array()
            .unwrap()
            .iter()
            .any(|rule| rule["outboundTag"] == "dns-out" && rule["port"] == 53));

        let profile = default_profiles().remove(1);
        let singbox = prepare_config(CoreKind::SingBox, &profile.config, &settings, 23456).unwrap();
        assert_eq!(singbox["dns"]["servers"][0]["type"], "tcp");
        assert_eq!(singbox["dns"]["servers"][0]["server"], "127.0.0.1");
        assert_eq!(singbox["dns"]["servers"][0]["server_port"], 15353);
        assert_eq!(singbox["route"]["rules"][0]["action"], "hijack-dns");
        assert_eq!(singbox["route"]["auto_detect_interface"], false);

        let custom_before = AppSettings {
            tunnel_mode: true,
            custom_dns: "9.9.9.9".to_string(),
            ..AppSettings::default()
        };
        let custom = prepare_config(
            CoreKind::SingBox,
            &json!({
                "dns": {
                    "servers": [
                        { "type": "udp", "tag": "google", "server": "8.8.8.8" },
                        { "type": "udp", "tag": "cloudflare", "server": "1.1.1.1" }
                    ],
                    "final": "google",
                    "rules": [{ "domain": ["example.com"], "server": "cloudflare" }]
                },
                "route": {
                    "default_domain_resolver": "google",
                    "rules": [{ "action": "resolve", "server": "cloudflare" }]
                },
                "outbounds": [{ "type": "direct", "tag": "direct" }]
            }),
            &custom_before,
            23456,
        )
        .unwrap();
        assert_eq!(custom["dns"]["servers"].as_array().unwrap().len(), 1);
        assert_eq!(custom["dns"]["final"], "google");
        assert_eq!(custom["dns"]["rules"][0]["server"], "google");
        assert_eq!(custom["route"]["default_domain_resolver"], "google");
        // ensure_dns_route prepends the port-53 hijack rule at index 0.
        assert_eq!(custom["route"]["rules"][0]["action"], "hijack-dns");
        assert_eq!(custom["route"]["rules"][1]["server"], "google");
    }

    #[test]
    fn desktop_dns_upstreams_mirror_profile_dns() {
        let mut settings = AppSettings::default();
        let singbox = default_profiles().remove(1);
        assert_eq!(
            desktop_dns_upstreams(CoreKind::SingBox, &singbox.config, &settings),
            vec!["1.1.1.1".to_string(), "8.8.8.8".to_string()]
        );
        settings.custom_dns = "9.9.9.9, 149.112.112.112".to_string();
        assert_eq!(
            desktop_dns_upstreams(CoreKind::SingBox, &singbox.config, &settings),
            vec!["9.9.9.9".to_string(), "149.112.112.112".to_string()]
        );
        settings.custom_dns.clear();
        let custom = json!({
            "dns": {
                "servers": [
                    { "type": "tcp", "tag": "a", "server": "1.1.1.1" },
                    { "type": "https", "tag": "b", "server": "dns.google" }
                ]
            }
        });
        assert_eq!(
            desktop_dns_upstreams(CoreKind::SingBox, &custom, &settings),
            vec!["1.1.1.1".to_string()]
        );
        let xray = json!({
            "dns": { "servers": ["tcp://9.9.9.9", "https://1.1.1.1/dns-query"] }
        });
        assert_eq!(
            desktop_dns_upstreams(CoreKind::Xray, &xray, &settings),
            vec!["9.9.9.9".to_string(), "1.1.1.1".to_string()]
        );
        let custom_ports = json!({
            "dns": {
                "servers": [
                    { "type": "tcp", "tag": "a", "server": "1.1.1.1", "server_port": 5353 },
                    { "type": "tcp", "tag": "b", "server": "2001:db8::53", "server_port": 5353 }
                ]
            }
        });
        assert_eq!(
            desktop_dns_upstreams(CoreKind::SingBox, &custom_ports, &settings),
            vec![
                "1.1.1.1:5353".to_string(),
                "[2001:db8::53]:5353".to_string()
            ]
        );
        let xray_ports = json!({
            "dns": {
                "servers": [
                    "tcp://9.9.9.9:5353",
                    "tcp://[2001:db8::9]:5353",
                    { "address": "1.1.1.1", "port": 5354 }
                ]
            }
        });
        assert_eq!(
            desktop_dns_upstreams(CoreKind::Xray, &xray_ports, &settings),
            vec![
                "9.9.9.9:5353".to_string(),
                "[2001:db8::9]:5353".to_string(),
                "1.1.1.1:5354".to_string()
            ]
        );
    }

    #[test]
    fn physical_interface_parsers_pick_physical_default() {
        let v4 = "Iface\tDestination\tGateway\tFlags\tRefCnt\tUse\tMetric\tMask\n\
                  lo\t00000000\t00000000\t0001\t0\t0\t0\t00000000\n\
                  bamdad0\t00000000\t00000000\t0003\t0\t0\t0\t00000000\n\
                  eth0\t00000000\t0101A8C0\t0003\t0\t0\t100\t00000000\n";
        assert_eq!(linux_ipv4_default_interface(v4), Some("eth0".to_string()));
        let v6 = "00000000000000000000000000000000 00 00000000000000000000000000000000 00 00000000000000000000000000000000 00000400 00000000 00000000 00000001 eth0\n";
        assert_eq!(linux_ipv6_default_interface(v6), Some("eth0".to_string()));
        assert_eq!(
            macos_route_interface("route to: default\ninterface: en0\n"),
            Some("en0".to_string())
        );
        assert_eq!(
            windows_default_interface("Wi-Fi\r\n"),
            Some("Wi-Fi".to_string())
        );
    }

    #[test]
    fn tunnel_mode_binds_core_direct_outbounds_to_physical_interface() {
        let mut xray = json!({
            "outbounds": [
                { "tag": "proxy", "protocol": "vless" },
                { "tag": "direct", "protocol": "freedom" },
                { "tag": "block", "protocol": "blackhole" }
            ]
        });
        assert!(bind_direct_outbounds(
            CoreKind::Xray,
            xray.as_object_mut().unwrap(),
            "eth0",
        ));
        assert_eq!(
            xray["outbounds"][1]["streamSettings"]["sockopt"]["interface"],
            json!("eth0")
        );
        assert!(xray["outbounds"][0].get("streamSettings").is_none());
        assert!(xray["outbounds"][2].get("streamSettings").is_none());
        ensure_xray_loopback_relay_route(xray.as_object_mut().unwrap());
        assert_eq!(xray["outbounds"].as_array().unwrap().len(), 4);
        assert_eq!(xray["outbounds"][3]["tag"], json!("bamdad-dns-relay"));
        assert!(xray["outbounds"][3].get("streamSettings").is_none());
        assert_eq!(
            xray["routing"]["rules"][0]["outboundTag"],
            json!("bamdad-dns-relay")
        );
        assert_eq!(
            xray["routing"]["rules"][0]["port"],
            json!(DESKTOP_DNS_RELAY_PORT)
        );

        let mut singbox = json!({
            "outbounds": [
                { "type": "vless", "tag": "proxy" },
                { "type": "direct", "tag": "direct" },
                { "type": "block", "tag": "block" }
            ]
        });
        assert!(bind_direct_outbounds(
            CoreKind::SingBox,
            singbox.as_object_mut().unwrap(),
            "en0",
        ));
        assert_eq!(singbox["outbounds"][1]["bind_interface"], json!("en0"));
        assert!(singbox["outbounds"][0].get("bind_interface").is_none());
        assert!(singbox["outbounds"][2].get("bind_interface").is_none());
    }

    #[test]
    fn default_dns_uses_plain_tcp_not_doh() {
        let settings = AppSettings::default();
        let xray =
            prepare_config(CoreKind::Xray, &default_profile().config, &settings, 12345).unwrap();
        assert_eq!(
            xray["dns"]["servers"],
            json!(["tcp://1.1.1.1", "tcp://8.8.8.8"])
        );

        let profile = default_profiles().remove(1);
        let singbox = prepare_config(CoreKind::SingBox, &profile.config, &settings, 23456).unwrap();
        assert_eq!(singbox["dns"]["servers"][0]["type"], "tcp");
        assert_eq!(singbox["dns"]["servers"][1]["type"], "tcp");
    }

    #[test]
    fn injects_singbox_clash_api() {
        let settings = AppSettings::default();
        let profile = default_profiles().remove(1);
        let config = prepare_config(CoreKind::SingBox, &profile.config, &settings, 23456).unwrap();
        assert_eq!(
            config["experimental"]["clash_api"]["external_controller"],
            "127.0.0.1:23456"
        );
        assert_eq!(config["inbounds"][0]["listen_port"], json!(10808));
    }

    #[test]
    fn renders_the_same_spec_for_both_cores() {
        let spec = link::parse(
            None,
            "vless://11111111-2222-3333-4444-555555555555@example.com:443?security=tls&sni=example.com&type=ws&path=/ws#Node",
        )
        .unwrap();

        let xray = config_from_spec(CoreKind::Xray, &spec);
        assert_eq!(xray["outbounds"][0]["protocol"], "vless");
        assert_eq!(xray["outbounds"][0]["streamSettings"]["network"], "ws");

        let singbox = config_from_spec(CoreKind::SingBox, &spec);
        assert_eq!(singbox["outbounds"][0]["type"], "vless");
        assert_eq!(singbox["outbounds"][0]["transport"]["type"], "ws");
        assert_eq!(singbox["route"]["final"], "proxy");
    }

    #[test]
    fn adds_managed_inbounds_when_missing() {
        let settings = AppSettings::default();
        let input = json!({
            "inbounds": [],
            "outbounds": [{ "tag": "proxy", "protocol": "freedom" }]
        });
        let prepared = prepare_config(CoreKind::Xray, &input, &settings, 12345).unwrap();
        let inbounds = prepared["inbounds"].as_array().unwrap();
        assert!(inbounds
            .iter()
            .any(|inbound| inbound["protocol"] == "socks"));
        assert!(inbounds
            .iter()
            .any(|inbound| inbound["protocol"] == "mixed"));
        let socks = inbounds
            .iter()
            .find(|inbound| inbound["protocol"] == "socks")
            .unwrap();
        assert_eq!(socks["port"], json!(settings.socks_port));
        let mixed = inbounds
            .iter()
            .find(|inbound| inbound["protocol"] == "mixed")
            .unwrap();
        assert_eq!(mixed["port"], json!(settings.http_port));
    }

    #[test]
    fn migrations_fill_profile_ids_and_cores() {
        let mut store = Store {
            profiles: vec![Profile {
                id: String::new(),
                name: "Legacy".to_string(),
                core: CoreKind::default(),
                transport: Transport::Proxy,
                raw_config: None,
                protocol: String::new(),
                address: String::new(),
                port: 0,
                config: default_profile().config,
                source: None,
                group_id: None,
                group_name: None,
                group_url: None,
                auth_user: None,
                auth_pass: None,
                name_customized: false,
                subscription_state: None,
                config_customized: false,
            }],
            ..Default::default()
        };
        store.ensure_defaults();
        assert!(!store.profiles[0].id.is_empty());
        assert_eq!(store.profiles[0].core, CoreKind::Xray);
        assert_eq!(store.profiles[0].protocol, "custom");
    }

    #[test]
    fn regenerates_xhttp_profiles_on_load() {
        let source = "vless://11111111-2222-3333-4444-555555555555@example.com:443?type=xhttp&security=tls&sni=example.com&path=%2Fxhttp&host=example.com&mode=auto#XHTTP";
        let mut store = Store {
            profiles: vec![Profile {
                id: "p1".to_string(),
                name: "XHTTP".to_string(),
                core: CoreKind::SingBox,
                transport: Transport::Proxy,
                raw_config: None,
                protocol: "vless".to_string(),
                address: "example.com".to_string(),
                port: 443,
                config: json!({ "outbounds": [] }),
                source: Some(source.to_string()),
                group_id: None,
                group_name: None,
                group_url: None,
                auth_user: None,
                auth_pass: None,
                name_customized: false,
                subscription_state: None,
                config_customized: false,
            }],
            ..Default::default()
        };
        store.ensure_defaults();
        let profile = &store.profiles[0];
        assert_eq!(profile.core, CoreKind::Xray);
        assert_eq!(
            profile.config["outbounds"][0]["streamSettings"]["network"],
            json!("xhttp")
        );
        assert_eq!(
            profile.config["outbounds"][0]["streamSettings"]["xhttpSettings"]["mode"],
            json!("auto")
        );
    }

    #[test]
    fn migrates_legacy_store_selection() {
        let mut store = Store {
            selected: Some("Direct · Xray".to_string()),
            profiles: default_profiles(),
            ..Default::default()
        };
        store.ensure_defaults();
        assert!(store.selected_id.is_some());
        assert_eq!(store.selected, Some("Direct · Xray".to_string()));
    }
}
