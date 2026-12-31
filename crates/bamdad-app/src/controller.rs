use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::net::{IpAddr, ToSocketAddrs};
use std::sync::atomic::{AtomicBool, AtomicU16, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::Receiver;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use base64::Engine as _;
use serde::{Deserialize, Serialize};
use slint::{ComponentHandle, Model, ModelRc, SharedString, VecModel, Weak};

use bamdad_core::config::{self, load_store, Store};
use bamdad_core::engine::{
    EngineEvent, EngineHandle, EngineState, LaunchMode, LaunchSpec, LogStream, SidecarSpec,
};
use bamdad_core::error::CoreError;
use bamdad_core::httpprobe;
use bamdad_core::system_proxy::{self, ProxySettings};
use bamdad_core::{binary, link, paths, probe, CoreKind};

use crate::connection::{ConnectionMachine, ConnectionPhase, HealthChange, HealthHysteresis};
use crate::{
    AppWindow, GroupRow, HighlightLine, HighlightRun, LanguageOption, LintLine, NameLine, NamePart,
    ProfileRow,
};

/// Bounded raw log ring plus a redacted cache maintained in lockstep with it.
/// Redaction parses URLs, so only the new line is redacted instead of all 600
/// rows on every visible refresh. Revisions also let repeated syncs skip
/// rebuilding an unchanged Slint model.
#[derive(Default)]
pub(crate) struct LogState {
    lines: Vec<String>,
    redacted: Vec<String>,
    revision: u64,
    published_revision: u64,
}

impl std::ops::Deref for LogState {
    type Target = Vec<String>;

    fn deref(&self) -> &Self::Target {
        &self.lines
    }
}

impl LogState {
    fn push_line(&mut self, line: String) {
        let cache_valid = self.redacted.len() == self.lines.len();
        if cache_valid {
            self.redacted.push(redact_log_line(&line));
        }
        self.lines.push(line);
        if self.lines.len() > 600 {
            let excess = self.lines.len() - 600;
            self.lines.drain(0..excess);
            if cache_valid {
                self.redacted.drain(0..excess);
            }
        }
        self.revision = self.revision.wrapping_add(1);
    }

    fn clear_lines(&mut self) {
        self.lines.clear();
        self.redacted.clear();
        self.revision = self.revision.wrapping_add(1);
    }

    fn ensure_redacted(&mut self) {
        if self.redacted.len() != self.lines.len() {
            self.redacted = self.lines.iter().map(|line| redact_log_line(line)).collect();
        }
    }

    fn redacted_items(&mut self) -> Vec<SharedString> {
        self.ensure_redacted();
        self.redacted
            .iter()
            .map(|line| SharedString::from(line.as_str()))
            .collect()
    }
}

pub(crate) type LogBuffer = Arc<Mutex<LogState>>;
type PingState = Arc<Mutex<HashMap<String, (String, i32)>>>;

static VPN_SOCKS_PORT: AtomicU16 = AtomicU16::new(10808);
/// Local HTTP proxy port of the live proxy/SOCKS connection, or 0 when no
/// local proxy inbound is available. Update checks/downloads try this first
/// and fall back to a direct connection.
static ACTIVE_HTTP_PROXY_PORT: AtomicU16 = AtomicU16::new(0);
/// Latest resolved profile-endpoint bypass routes for Android VpnService
/// builders. DNS resolution happens off the UI thread; this cache keeps the
/// synchronous configure path limited to JSON serialization.
#[cfg(target_os = "android")]
static ANDROID_ENDPOINT_BYPASSES: Mutex<Vec<String>> = Mutex::new(Vec::new());
#[cfg(target_os = "android")]
static ANDROID_ENDPOINT_BYPASS_GENERATION: AtomicU64 = AtomicU64::new(0);
#[cfg(target_os = "android")]
static ANDROID_ENDPOINT_BYPASS_REQUESTED: AtomicU64 = AtomicU64::new(0);
#[cfg(target_os = "android")]
static ANDROID_ENDPOINT_BYPASS_READY: Mutex<u64> = Mutex::new(0);
#[cfg(target_os = "android")]
static ANDROID_ENDPOINT_BYPASS_READY_CV: std::sync::Condvar = std::sync::Condvar::new();
static NATIVE_RUNTIME: Mutex<Option<tokio::runtime::Handle>> = Mutex::new(None);
static NATIVE_GENERATION: AtomicU64 = AtomicU64::new(0);
static NATIVE_TUNNEL_ACTIVE: AtomicBool = AtomicBool::new(false);
/// Whether the host currently reports a usable default internet network.
static NETWORK_ONLINE: AtomicBool = AtomicBool::new(true);
/// Identifies the newest native exit-IP lookup so older in-flight responses
/// cannot overwrite a reconnect or route transition.
static EXIT_IP_LOOKUP: AtomicU64 = AtomicU64::new(0);
/// Identifies the newest periodic health/supervisor monitor. Reattaching an
/// Activity starts a fresh monitor; stale copies exit on their next wake.
static HEALTH_MONITOR_GENERATION: AtomicU64 = AtomicU64::new(0);
/// Non-zero after proxy verification failed and asked the engine to stop. The
/// next engine Stopping/Stopped pair is the teardown of that failed core and
/// must not overwrite the failure state or a reconnect already in flight.
static IGNORE_ENGINE_STOP_SESSION: AtomicU64 = AtomicU64::new(0);
/// Proxy session whose core reached Running and is still being verified by a
/// through-SOCKS probe. The start watchdog defers to the probe's own timeout.
static PROXY_VERIFY_SESSION: AtomicU64 = AtomicU64::new(0);
/// Proxy session whose through-SOCKS HTTPS verification succeeded. The core
/// works, but the platform forwarding layer may still be starting.
static PROXY_VERIFIED_SESSION: AtomicU64 = AtomicU64::new(0);
/// Proxy session whose platform path is also live (desktop tunnel/system
/// proxy configured, or Android VpnService TUN and forwarder started). Only
/// this session may paint Connected.
static PROXY_READY_SESSION: AtomicU64 = AtomicU64::new(0);
/// Proxy session whose platform handoff (VpnService start/desktop setup) was
/// already launched, so a UI resync cannot spawn duplicate handoffs.
static PROXY_HANDOFF_SESSION: AtomicU64 = AtomicU64::new(0);
/// Set when Android's tun2socks process exits unexpectedly so the error
/// handler tears down the stale VpnService before reconnecting.
static PROXY_FORWARDER_FAILURE: AtomicBool = AtomicBool::new(false);
/// The session that first reached Running for the current native tunnel.
/// Watchdogs only fail starts that have never connected; a connected tunnel
/// whose transport is reconnecting must not be torn down at the 20 s mark.
static NATIVE_CONNECTED_SESSION: AtomicU64 = AtomicU64::new(0);
/// The live native tunnel is OpenVPN. Its JNI core is process-global and
/// shared with OpenVpnProbe, so probing OpenVPN profiles while it is live
/// would stop the user's connection instead of measuring a profile.
static ACTIVE_NATIVE_OPENVPN: AtomicBool = AtomicBool::new(false);
static LAST_IPV4: Mutex<String> = Mutex::new(String::new());
static LAST_IPV6: Mutex<String> = Mutex::new(String::new());
static LAST_COUNTRY: Mutex<String> = Mutex::new(String::new());
static LAST_USER_IPV4: Mutex<String> = Mutex::new(String::new());
static LAST_USER_IPV6: Mutex<String> = Mutex::new(String::new());
static LAST_USER_COUNTRY_CODE: Mutex<String> = Mutex::new(String::new());
static USER_IP_FETCHING: AtomicBool = AtomicBool::new(false);
struct SparkAnimInner {
    weak: Option<Weak<AppWindow>>,
    visible: bool,
    active: bool,
}
struct SparkAnimState {
    inner: Mutex<SparkAnimInner>,
    wake: std::sync::Condvar,
}
static SPARK_ANIM_STATE: std::sync::OnceLock<SparkAnimState> = std::sync::OnceLock::new();
static SPARK_ANIM_THREAD: AtomicBool = AtomicBool::new(false);
const DNS_CACHE_VERSION: u32 = 1;
const MAX_ENDPOINT_DNS_ENTRIES: usize = 256;

#[derive(Clone, Debug, Serialize, Deserialize)]
struct EndpointDnsEntry {
    host: String,
    port: u16,
    addresses: Vec<String>,
    resolved_at: u64,
}

#[derive(Serialize, Deserialize)]
struct EndpointDnsFile {
    version: u32,
    entries: BTreeMap<String, EndpointDnsEntry>,
}

#[derive(Default)]
struct EndpointDnsState {
    entries: BTreeMap<String, EndpointDnsEntry>,
}

static ENDPOINT_DNS_STATE: Mutex<Option<EndpointDnsState>> = Mutex::new(None);
static ENDPOINT_DNS_CACHE_EPOCH: AtomicU64 = AtomicU64::new(0);
static DNS_CACHE_ENABLED: AtomicBool = AtomicBool::new(true);
static DNS_CACHE_TTL_SECS: AtomicU32 = AtomicU32::new(config::DEFAULT_DNS_CACHE_TTL_SECS);
static LAST_ROUTE_KEY: Mutex<Option<(bool, Vec<(i32, i32)>)>> = Mutex::new(None);
static EDITOR_CONTEXT: Mutex<(String, String)> = Mutex::new((String::new(), String::new()));
/// Last UI attached. Android debug broadcasts use it to drive the real
/// select/connect callbacks during e2e tests.
static CURRENT_UI: Mutex<Option<Weak<AppWindow>>> = Mutex::new(None);
static TRAFFIC_HISTORY: Mutex<Option<TrafficHistory>> = Mutex::new(None);
/// Canonical English connection status; translated on every paint and when the
/// locale changes, so OS/UI language switches update it without a reconnect.
static STATUS_TEXT: Mutex<String> = Mutex::new(String::new());
/// Live model handles so an OS locale change can rebuild translated row text.
static CURRENT_STORE: Mutex<Option<Arc<Mutex<Store>>>> = Mutex::new(None);
static CURRENT_PINGS: Mutex<Option<PingState>> = Mutex::new(None);
/// Last Android session snapshot attached to a UI. Used to reconcile the
/// visible bar after Activity resume or a stalled/stale Connecting frame.
static ACTIVE_SNAPSHOT: Mutex<Option<Arc<Mutex<SessionSnapshot>>>> = Mutex::new(None);
/// Engine events that arrived while the Android Slint event loop was parked.
/// They are replayed on resume instead of being lost with the failed
/// invoke_from_event_loop call.
static PENDING_UI_EVENTS: Mutex<VecDeque<EngineEvent>> = Mutex::new(VecDeque::new());

#[derive(Default)]
struct TrafficHistory {
    last: Option<Instant>,
    last_append: Option<Instant>,
    interval: f64,
    max: f64,
    down: u64,
    up: u64,
    down_samples: VecDeque<f64>,
    up_samples: VecDeque<f64>,
}
static LOG_LAST_PUBLISH: Mutex<Option<Instant>> = Mutex::new(None);
static LOG_FLUSH_PENDING: AtomicBool = AtomicBool::new(false);
struct NativeLogWindow {
    started: Instant,
    forwarded: u32,
    suppressed: u32,
}
static NATIVE_LOG_WINDOW: Mutex<Option<NativeLogWindow>> = Mutex::new(None);
const NATIVE_LOG_LIMIT: u32 = 30;
static ACTIVE_PROFILE: Mutex<String> = Mutex::new(String::new());
/// Id of the profile the current/last attempt is for, so a deferred switch can
/// tell "picked a different row" from "picked the same row".
static ACTIVE_PROFILE_ID: Mutex<String> = Mutex::new(String::new());
static ACTIVE_ACCENT: Mutex<String> = Mutex::new(String::new());
static CREDENTIALS_TARGET: Mutex<String> = Mutex::new(String::new());
static KILL_SWITCH: AtomicBool = AtomicBool::new(false);
#[cfg(target_os = "android")]
static KILL_SWITCH_RETRY: AtomicU32 = AtomicU32::new(0);
static PENDING_CONNECT: Mutex<Option<String>> = Mutex::new(None);
/// Bumped for every connection attempt. Async work (proxied probes, exit-IP
/// lookups, busy timers, watchdogs) captures it and drops its result when it
/// no longer matches, so a previous session can never paint over the current
/// one while switching.
static SESSION: AtomicU64 = AtomicU64::new(0);

#[derive(Clone)]
struct StartSnapshot {
    session: u64,
    phase: ConnectionPhase,
    active_profile_name: String,
    active_profile_id: String,
    proxy_verify_session: u64,
    proxy_verified_session: u64,
    proxy_ready_session: u64,
}

/// Captured before a connection attempt changes the session/phase/profile, so
/// an aborted preflight can restore the still-running tunnel's monitoring state.
static START_SNAPSHOT: Mutex<Option<StartSnapshot>> = Mutex::new(None);
/// When the current busy phase started, for double-click protection.
static BUSY_SINCE: Mutex<Option<Instant>> = Mutex::new(None);
struct ReconnectState {
    want_connected: AtomicBool,
    active: AtomicBool,
    waiting: AtomicBool,
    attempts: AtomicU32,
    epoch: AtomicU64,
}

impl ReconnectState {
    const fn new() -> Self {
        Self {
            want_connected: AtomicBool::new(false),
            active: AtomicBool::new(false),
            waiting: AtomicBool::new(false),
            attempts: AtomicU32::new(0),
            epoch: AtomicU64::new(0),
        }
    }

    fn wants_connection(&self) -> bool {
        self.want_connected.load(Ordering::SeqCst)
    }

    fn is_active(&self) -> bool {
        self.active.load(Ordering::SeqCst)
    }

    fn is_waiting(&self) -> bool {
        self.waiting.load(Ordering::SeqCst)
    }

    fn attempts(&self) -> u32 {
        self.attempts.load(Ordering::SeqCst)
    }

    fn epoch(&self) -> u64 {
        self.epoch.load(Ordering::SeqCst)
    }

    fn mark_wanted(&self) {
        self.want_connected.store(true, Ordering::SeqCst);
    }

    fn begin_user_attempt(&self) {
        self.mark_wanted();
        self.reset();
    }

    fn on_connected(&self) -> bool {
        self.want_connected.store(true, Ordering::SeqCst);
        self.waiting.store(false, Ordering::SeqCst);
        self.epoch.fetch_add(1, Ordering::SeqCst);
        self.active.swap(false, Ordering::SeqCst)
    }

    fn is_stable_epoch(&self, epoch: u64) -> bool {
        self.epoch() == epoch && self.wants_connection() && !self.is_active() && !self.is_waiting()
    }

    fn mark_stable(&self) {
        self.attempts.store(0, Ordering::SeqCst);
    }

    fn begin_waiting(&self) -> bool {
        if self.waiting.swap(true, Ordering::SeqCst) {
            return false;
        }
        self.active.store(false, Ordering::SeqCst);
        self.epoch.fetch_add(1, Ordering::SeqCst);
        true
    }

    fn defer_attempt(&self, epoch: u64) -> bool {
        if !self.is_current_attempt(epoch) {
            return false;
        }
        let _ = self
            .attempts
            .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |value| {
                Some(value.saturating_sub(1))
            });
        self.active.store(false, Ordering::SeqCst);
        self.waiting.store(true, Ordering::SeqCst);
        self.epoch.fetch_add(1, Ordering::SeqCst);
        true
    }

    fn defer_current_attempt(&self) -> bool {
        if !self.is_active() || self.is_waiting() {
            return false;
        }
        let _ = self
            .attempts
            .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |value| {
                Some(value.saturating_sub(1))
            });
        self.active.store(false, Ordering::SeqCst);
        self.waiting.store(true, Ordering::SeqCst);
        self.epoch.fetch_add(1, Ordering::SeqCst);
        true
    }

    fn reset(&self) {
        self.epoch.fetch_add(1, Ordering::SeqCst);
        self.active.store(false, Ordering::SeqCst);
        self.waiting.store(false, Ordering::SeqCst);
        self.attempts.store(0, Ordering::SeqCst);
    }

    fn cancel(&self) {
        self.want_connected.store(false, Ordering::SeqCst);
        self.reset();
    }

    fn start_next(
        &self,
        was_connected: bool,
        external_takeover: bool,
        max_attempts: u32,
    ) -> Option<(u32, u64)> {
        if !should_schedule_reconnect(
            was_connected,
            self.wants_connection(),
            external_takeover,
            self.attempts(),
            max_attempts,
        ) {
            return None;
        }
        let attempt = self.attempts.fetch_add(1, Ordering::SeqCst) + 1;
        self.waiting.store(false, Ordering::SeqCst);
        self.active.store(true, Ordering::SeqCst);
        let epoch = self.epoch.fetch_add(1, Ordering::SeqCst) + 1;
        Some((attempt, epoch))
    }

    fn is_current_attempt(&self, epoch: u64) -> bool {
        self.epoch() == epoch && self.wants_connection() && self.is_active() && !self.is_waiting()
    }
}

static RECONNECT: ReconnectState = ReconnectState::new();

fn connection_machine() -> &'static Mutex<ConnectionMachine> {
    static MACHINE: std::sync::OnceLock<Mutex<ConnectionMachine>> = std::sync::OnceLock::new();
    MACHINE.get_or_init(|| Mutex::new(ConnectionMachine::new()))
}

fn connection_phase() -> ConnectionPhase {
    connection_machine()
        .lock()
        .map(|machine| machine.phase())
        .unwrap_or(ConnectionPhase::Disconnected)
}

fn connection_is_starting() -> bool {
    connection_phase().is_starting()
}

fn connection_is_switching() -> bool {
    connection_phase().is_switching()
}

/// Records one serialized lifecycle transition and emits a structured log
/// line. Repeating the current phase is a no-op so UI redraws do not flood
/// either the log or the diagnostics history.
fn record_connection_transition(
    ui: &AppWindow,
    logs: &LogBuffer,
    phase: ConnectionPhase,
    reason: impl Into<String>,
    detail: impl Into<String>,
) -> bool {
    let entry = connection_machine()
        .lock()
        .ok()
        .and_then(|mut machine| machine.transition(phase, reason, detail));
    if let Some(entry) = entry {
        let line = entry.log_line();
        push_log(ui, logs, line.clone());
        #[cfg(target_os = "android")]
        crate::logcat(&line);
        true
    } else {
        false
    }
}

fn update_connection_phase(phase: ConnectionPhase, reason: &str, detail: &str) {
    if let Ok(mut machine) = connection_machine().lock() {
        machine.transition(phase, reason, detail);
    }
}

fn reset_connection_machine(phase: ConnectionPhase, reason: &str, detail: &str) {
    if let Ok(mut machine) = connection_machine().lock() {
        *machine = ConnectionMachine::new();
        machine.transition(phase, reason, detail);
    }
}
/// Ping results arrive one by one; rebuilding the whole row model for each of
/// them is O(n²) on ping-all. Coalesce into at most one rebuild per 120 ms,
/// with a trailing refresh so the last result is never lost.
static GROUP_REFRESH_AT: Mutex<Option<Instant>> = Mutex::new(None);
static GROUP_REFRESH_PENDING: AtomicBool = AtomicBool::new(false);
/// Profile ids whose latency changed since the last row update.
static PING_DIRTY: Mutex<Vec<String>> = Mutex::new(Vec::new());
/// Set by the Kotlin proxy VpnService when it cannot take the VPN slot. With
/// the kill switch on this must arm the sinkhole, because this TUN never
/// existed.
static PROXY_FAILURE: AtomicBool = AtomicBool::new(false);
/// Another VPN app just took the slot. Suppress the one kill-switch re-arm
/// that would otherwise immediately steal it back.
static EXTERNAL_TAKEOVER: AtomicBool = AtomicBool::new(false);
/// Per-subscription refresh state shown as a line under the group name.
/// 0 idle, 1 updating, 2 success, 3 error. The generation makes overlapping
/// refreshes unable to paint over each other or clear a newer line.
#[derive(Clone)]
struct GroupUpdateState {
    state: i32,
    message: String,
    generation: u64,
}
static GROUP_UPDATE_SEQ: AtomicU64 = AtomicU64::new(1);
/// The first group publication centers the selected config in the list.
static INITIAL_FOCUS_PENDING: AtomicBool = AtomicBool::new(true);
#[derive(Clone)]
enum PendingWarning {
    RawLogs,
    HttpSubscription(String),
    BackupExport,
    BackupImport(config::Store),
}
static WARNING_ACTION: Mutex<Option<PendingWarning>> = Mutex::new(None);
static HTTP_WARNING_BYPASS: Mutex<Option<String>> = Mutex::new(None);
static SESSION_START: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();

static TOAST_SEQ: AtomicU64 = AtomicU64::new(1);
static GROUP_UPDATES: std::sync::OnceLock<Mutex<HashMap<String, GroupUpdateState>>> =
    std::sync::OnceLock::new();

fn group_updates() -> &'static Mutex<HashMap<String, GroupUpdateState>> {
    GROUP_UPDATES.get_or_init(|| Mutex::new(HashMap::new()))
}
/// UI-side engine handle, so a system VPN revoke (another VPN app taking the
/// slot) can stop the child core even when the service callback is on a JNI
/// thread.
static ENGINE_HANDLE: Mutex<Option<EngineHandle>> = Mutex::new(None);
/// Last measured width of the split-apps summary field, used to rebuild the
/// icon strip without waiting for another resize.
static SPLIT_ICONS_WIDTH: AtomicU32 = AtomicU32::new(0);

struct ImportContext {
    ui: Weak<AppWindow>,
    store: Arc<Mutex<Store>>,
    pings: PingState,
    logs: LogBuffer,
}

static IMPORT_CONTEXT: Mutex<Option<ImportContext>> = Mutex::new(None);
/// A backup can arrive from Android's picker while the Slint UI is still
/// starting (or while an activity is being recreated). Keep it until the next
/// UI attaches instead of silently dropping the result.
static PENDING_BACKUP_IMPORT: Mutex<Option<String>> = Mutex::new(None);

fn set_import_context(
    ui: Weak<AppWindow>,
    store: Arc<Mutex<Store>>,
    pings: PingState,
    logs: LogBuffer,
) {
    if let Ok(mut slot) = IMPORT_CONTEXT.lock() {
        *slot = Some(ImportContext {
            ui,
            store,
            pings,
            logs,
        });
    }
}

/// Desktop file/ZIP picker. The file is read off the UI thread and handed to
/// the same importer the Android picker uses.
#[cfg(not(target_os = "android"))]
pub(crate) fn pick_import_file() {
    // Native file dialogs expect the UI thread on macOS (and behave best
    // there elsewhere). Only the file parsing and import run off-thread.
    let Some(path) = rfd::FileDialog::new()
        .add_filter(
            "VPN profiles",
            &["conf", "ovpn", "sswan", "json", "txt", "zip"],
        )
        .set_title("Add from file or zip")
        .pick_file()
    else {
        return;
    };
    std::thread::spawn(move || {
        let (group, files) = match read_import_entries(&path) {
            Ok(value) => value,
            Err(error) => {
                post_import_log(format!("import failed: {error}"));
                return;
            }
        };
        if files.is_empty() {
            post_import_log("import found no readable configs".to_string());
            return;
        }
        let json = serde_json::to_string(&files).unwrap_or_default();
        import_native_files(&group, &json);
    });
}

#[cfg(not(target_os = "android"))]
fn post_import_log(line: String) {
    let context = IMPORT_CONTEXT.lock().ok().and_then(|guard| {
        guard
            .as_ref()
            .map(|context| (context.ui.clone(), context.logs.clone()))
    });
    let Some((ui, logs)) = context else { return };
    let _ = slint::invoke_from_event_loop(move || {
        if let Some(ui) = ui.upgrade() {
            push_log(&ui, &logs, line);
        }
    });
}

#[cfg(not(target_os = "android"))]
fn read_import_entries(path: &std::path::Path) -> Result<(String, Vec<serde_json::Value>), String> {
    use std::io::Read as _;

    const MAX_FILE_BYTES: usize = 2 * 1024 * 1024;
    const MAX_TOTAL_BYTES: usize = 32 * 1024 * 1024;
    const MAX_ENTRIES: usize = 40;

    let bytes = std::fs::read(path).map_err(|error| error.to_string())?;
    let file_name = path
        .file_name()
        .and_then(|value| value.to_str())
        .unwrap_or("imported")
        .to_string();
    let is_zip = bytes.len() >= 4
        && bytes[0] == b'P'
        && bytes[1] == b'K'
        && (bytes[2] == 3 || bytes[2] == 5);
    if !is_zip {
        if bytes.len() > MAX_FILE_BYTES {
            return Err("file is larger than 2 MB".into());
        }
        let text = String::from_utf8(bytes).map_err(|_| "file is not UTF-8 text".to_string())?;
        return Ok((
            String::new(),
            vec![serde_json::json!({ "name": file_name, "text": text })],
        ));
    }

    let group = file_name
        .trim_end_matches(".zip")
        .trim_end_matches(".ZIP")
        .to_string();
    let reader = std::io::Cursor::new(bytes);
    let mut archive = zip::ZipArchive::new(reader).map_err(|error| error.to_string())?;
    let mut files = Vec::new();
    let mut total = 0usize;
    for index in 0..archive.len() {
        if files.len() >= MAX_ENTRIES {
            break;
        }
        let mut entry = archive.by_index(index).map_err(|error| error.to_string())?;
        if entry.is_dir() {
            continue;
        }
        let name = entry
            .name()
            .map_err(|error| error.to_string())?
            .replace('\\', "/");
        if name.starts_with("__MACOSX/")
            || name
                .rsplit('/')
                .next()
                .is_some_and(|part| part.starts_with('.'))
        {
            continue;
        }
        let size = entry.size() as usize;
        if size > MAX_FILE_BYTES || total + size > MAX_TOTAL_BYTES {
            continue;
        }
        total += size;
        let mut text = String::new();
        if entry.read_to_string(&mut text).is_err() || text.trim().is_empty() {
            continue;
        }
        let short = name.rsplit('/').next().unwrap_or(&name).to_string();
        files.push(serde_json::json!({ "name": short, "text": text }));
    }
    Ok((group, files))
}

/// Called when Android takes the VPN slot away for another VPN app. Stop the
/// core and reset the bar so Bamdad does not keep a tunnel/notification alive
/// after the system moved on.
pub(crate) fn vpn_revoked(reason: &str) {
    cancel_reconnect();
    EXTERNAL_TAKEOVER.store(true, Ordering::SeqCst);
    if let Some(engine) = ENGINE_HANDLE.lock().unwrap().clone() {
        engine.stop();
    }
    if let Ok(mut machine) = connection_machine().lock() {
        machine.transition(
            ConnectionPhase::Failed,
            "external_takeover",
            reason.to_string(),
        );
    }
    let native = NATIVE_TUNNEL_ACTIVE.swap(false, Ordering::SeqCst);
    ACTIVE_NATIVE_OPENVPN.store(false, Ordering::SeqCst);
    NATIVE_CONNECTED_SESSION.store(0, Ordering::SeqCst);
    *BUSY_SINCE.lock().unwrap() = None;
    crate::stop_kill_switch();
    crate::stop_android_vpn();
    if native {
        crate::stop_native_tunnel();
    }
    let context = IMPORT_CONTEXT.lock().ok().and_then(|guard| {
        guard
            .as_ref()
            .map(|context| (context.ui.clone(), context.logs.clone()))
    });
    let Some((ui, logs)) = context else { return };
    let reason = reason.to_string();
    let _ = slint::invoke_from_event_loop(move || {
        let Some(ui) = ui.upgrade() else { return };
        ui.set_connected(false);
        ui.set_busy(false);
        set_status(&ui, "VPN taken over");
        set_network_text(&ui, "", "");
        set_outbound_location(&ui, None);
        push_log(
            &ui,
            &logs,
            format!("VPN released: Android revoked it for another VPN app ({reason})"),
        );
    });
}

/// Whether the kill-switch sinkhole should own the slot when no tunnel is live.
#[cfg(target_os = "android")]
pub(crate) fn kill_switch_requested() -> bool {
    KILL_SWITCH.load(Ordering::SeqCst)
}

#[cfg(target_os = "android")]
pub(crate) fn reset_kill_switch_retry() {
    KILL_SWITCH_RETRY.store(0, Ordering::SeqCst);
}

/// Android kill-switch start success/failure callback. Failures are logged and
/// retried with bounded backoff while the sinkhole is still wanted.
#[cfg(target_os = "android")]
pub(crate) fn kill_switch_event(generation: u64, ok: bool, message: String, retryable: bool) {
    if generation == 0 || generation != crate::kill_switch_generation() {
        return;
    }
    if ok {
        KILL_SWITCH_RETRY.store(0, Ordering::SeqCst);
        crate::logcat("kill switch: armed");
        return;
    }
    let attempts = KILL_SWITCH_RETRY.fetch_add(1, Ordering::SeqCst) + 1;
    let text = format!(
        "kill switch could not start (attempt {attempts}): {}",
        message.trim()
    );
    crate::logcat(&text);
    if let Ok(guard) = IMPORT_CONTEXT.lock() {
        if let Some(context) = guard.as_ref() {
            push_log_via_current(&context.logs, text.clone());
        }
    }
    if retryable && attempts <= 4 && KILL_SWITCH.load(Ordering::SeqCst) {
        let delay = Duration::from_millis(500 * u64::from(attempts.min(4)));
        let expected = generation;
        std::thread::spawn(move || {
            std::thread::sleep(delay);
            if crate::kill_switch_generation() == expected
                && KILL_SWITCH.load(Ordering::SeqCst)
                && !crate::vpn_slot_busy()
            {
                crate::start_kill_switch();
            }
        });
    }
}

/// Import one or more config bodies from the Android file/ZIP picker.
/// Returns the number of profiles added.
/// File imports use the picked name as the profile name; keep the extension
/// out of the UI while preserving the original text.
fn import_display_name(name: &str) -> &str {
    let lower = name.to_ascii_lowercase();
    for extension in [".ovpn", ".conf", ".sswan"] {
        if lower.ends_with(extension) {
            let end = name.len() - extension.len();
            if name.is_char_boundary(end) {
                return &name[..end];
            }
        }
    }
    name
}

/// Replace hostname `remote` directives with the addresses resolved before the
/// tunnel is up. Native OpenVPN resolves its server during the handshake,
/// before it reads from the helper-owned TUN; leaving a hostname there would
/// send DNS into a TUN that cannot answer yet when the resolver routes through
/// the tunnel. Returns the rewritten config and the endpoint bypass CIDRs.
#[cfg(not(target_os = "android"))]
fn rewrite_openvpn_remote_hosts<F>(raw: &str, resolve: &F) -> (String, Vec<String>)
where
    F: Fn(&str, u16) -> Vec<IpAddr> + ?Sized,
{
    let mut out = String::with_capacity(raw.len());
    let mut bypasses = Vec::new();
    for line in raw.lines() {
        let leading = line.len() - line.trim_start().len();
        let indent = &line[..leading];
        let trimmed = line.trim_start();
        let tokens: Vec<&str> = trimmed.split_whitespace().collect();
        if tokens.first().copied() != Some("remote") || tokens.len() < 2 {
            out.push_str(line);
            out.push('\n');
            continue;
        }
        let host = tokens[1].trim_matches('"');
        if host.parse::<IpAddr>().is_ok() {
            out.push_str(line);
            out.push('\n');
            continue;
        }
        let explicit_port = tokens.get(2).and_then(|token| token.parse::<u16>().ok());
        let port = explicit_port.unwrap_or(1194);
        let tail = if explicit_port.is_some() {
            &tokens[3..]
        } else {
            &tokens[2..]
        };
        let mut addresses = resolve(host, port);
        if addresses.is_empty() {
            out.push_str(line);
            out.push('\n');
            continue;
        }
        addresses.sort_by_key(|address| address.is_ipv6());
        for address in addresses {
            out.push_str(indent);
            out.push_str("remote ");
            out.push_str(&address.to_string());
            out.push(' ');
            out.push_str(&port.to_string());
            for extra in tail {
                out.push(' ');
                out.push_str(extra);
            }
            out.push('\n');
            if let Some(cidr) = endpoint_bypass_cidr(address) {
                if !bypasses.contains(&cidr) {
                    bypasses.push(cidr);
                }
            }
        }
    }
    (out, bypasses)
}

#[cfg(not(target_os = "android"))]
fn resolve_native_openvpn_remote(host: &str, port: u16) -> Vec<IpAddr> {
    if let Some(cached) = cached_endpoint_addresses(host) {
        if !cached.is_empty() {
            return cached;
        }
    }
    resolve_endpoint_addresses(host, port, None, true)
}

/// Inline `auth-user-pass <file>` references that point at another entry in
/// the same import (for example a ZIP containing the .ovpn and its
/// credentials file). The core then sees a normal inline block.
fn inline_openvpn_auth_refs(text: &str, entries: &[(String, String)]) -> String {
    if !text
        .lines()
        .any(|line| line.trim_start().starts_with("auth-user-pass"))
    {
        return text.to_string();
    }
    let mut out = String::new();
    for line in text.lines() {
        let trimmed = line.trim_start();
        let key = trimmed.split_whitespace().next().unwrap_or("");
        let rest = trimmed[key.len()..].trim();
        if key.eq_ignore_ascii_case("auth-user-pass") && !rest.is_empty() && !rest.starts_with('<')
        {
            let reference = rest.trim_matches('"').replace('\\', "/");
            let base = reference.rsplit('/').next().unwrap_or(&reference);
            let found = entries.iter().find(|(name, _)| {
                let name = name.replace('\\', "/");
                name == reference || name.rsplit('/').next() == Some(base)
            });
            if let Some((_, content)) = found {
                let mut lines = content.lines().map(str::trim_end).filter(|l| !l.is_empty());
                if let (Some(user), Some(pass)) = (lines.next(), lines.next()) {
                    out.push_str("<auth-user-pass>\n");
                    out.push_str(user);
                    out.push('\n');
                    out.push_str(pass);
                    out.push('\n');
                    out.push_str("</auth-user-pass>\n");
                    continue;
                }
            }
        }
        out.push_str(line);
        out.push('\n');
    }
    out
}

pub(crate) fn import_native_files(group: &str, files_json: &str) -> usize {
    let Ok(files) = serde_json::from_str::<Vec<serde_json::Value>>(files_json) else {
        return 0;
    };
    let Some(context) = IMPORT_CONTEXT.lock().ok().and_then(|slot| {
        slot.as_ref().map(|context| ImportContext {
            ui: context.ui.clone(),
            store: context.store.clone(),
            pings: context.pings.clone(),
            logs: context.logs.clone(),
        })
    }) else {
        return 0;
    };

    let mut added = Vec::new();
    let mut entries: Vec<(String, String)> = Vec::new();
    for file in &files {
        let name = import_display_name(
            file.get("name")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("imported"),
        )
        .to_string();
        let text = file
            .get("text")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("")
            .to_string();
        entries.push((name, text));
    }
    for (name, text) in &entries {
        let inlined = inline_openvpn_auth_refs(text, &entries);
        for mut profile in profiles_from_text(name, &inlined) {
            if !group.trim().is_empty() {
                profile.group_id = Some(format!("import:{}", group.trim()));
                profile.group_name = Some(group.trim().to_string());
            }
            added.push(profile);
        }
    }

    let count = added.len();
    let group = group.trim().to_string();
    if count == 0 {
        let ui = context.ui.clone();
        let logs = context.logs.clone();
        let _ = slint::invoke_from_event_loop(move || {
            if let Some(ui) = ui.upgrade() {
                push_log(&ui, &logs, "import found no supported configs".to_string());
                set_status(&ui, "Import failed");
            }
        });
        return 0;
    }

    {
        let mut store = context.store.lock().unwrap();
        for profile in added {
            store.add_profile(profile);
        }
        crate::persist::save(&store);
    }

    let ui = context.ui.clone();
    let store = context.store.clone();
    let pings = context.pings.clone();
    let logs = context.logs.clone();
    let _ = slint::invoke_from_event_loop(move || {
        if let Some(ui) = ui.upgrade() {
            let store = store.lock().unwrap();
            publish_groups(&ui, &store, &pings);
            ui.set_selected_id(store.selected_id.clone().unwrap_or_default().into());
            drop(store);
            let suffix = if group.is_empty() {
                String::new()
            } else {
                format!(" from {group}")
            };
            push_log(
                &ui,
                &logs,
                format!(
                    "imported {count} config{}{suffix}",
                    if count == 1 { "" } else { "s" }
                ),
            );
            set_status(&ui, "Imported");
        }
    });
    count
}

/// Builds a share link or native config from the manual profile form.
/// Returns `(text, suggested name, is_native_config)`.
fn manual_profile_text(draft: &crate::ManualDraft) -> Result<(String, String, bool), String> {
    let protocol = draft.protocol.trim().to_ascii_lowercase();
    let name = draft.name.trim();
    let address = draft.address.trim();
    let secret = draft.secret.trim();
    let method = draft.method.trim();
    let sni = draft.sni.trim();
    let host = draft.host.trim();
    let path = draft.path.trim();
    let fingerprint = draft.fingerprint.trim();
    let alpn = draft.alpn.trim();
    let flow = draft.flow.trim();
    let header_type = match draft.header_type.trim() {
        "http" => "http",
        _ => "none",
    };
    let spider_x = draft.spider_x.trim();
    let ws_early_data = draft.ws_early_data.trim();
    let ws_early_data_header = draft.ws_early_data_header.trim();
    let security = match draft.security.trim() {
        "reality" => "reality",
        "tls" => "tls",
        _ => "none",
    };
    let network = match draft.network.trim() {
        "ws" | "grpc" | "h2" | "xhttp" => draft.network.trim(),
        _ => "tcp",
    };

    if protocol == "wg" || protocol == "amneziawg" {
        let private = draft.wg_private_key.trim();
        let peer = draft.wg_peer_key.trim();
        let endpoint = draft.wg_endpoint.trim();
        let iface = draft.wg_address.trim();
        if private.is_empty() || peer.is_empty() || endpoint.is_empty() || iface.is_empty() {
            return Err("private key, address, peer key and endpoint are required".into());
        }
        let allowed = if draft.wg_allowed_ips.trim().is_empty() {
            "0.0.0.0/0, ::/0"
        } else {
            draft.wg_allowed_ips.trim()
        };
        let mtu: u16 = if draft.wg_mtu.trim().is_empty() {
            1420
        } else {
            draft
                .wg_mtu
                .trim()
                .parse()
                .map_err(|_| "MTU must be a number between 576 and 9000".to_string())?
        };
        if !(576..=9000).contains(&mtu) {
            return Err("MTU must be a number between 576 and 9000".into());
        }
        let keepalive: u16 = if draft.wg_keepalive.trim().is_empty() {
            25
        } else {
            draft
                .wg_keepalive
                .trim()
                .parse()
                .map_err(|_| "keepalive must be a number".to_string())?
        };
        let suggestion = if name.is_empty() {
            format!(
                "{} · {endpoint}",
                if protocol == "amneziawg" {
                    "AmneziaWG"
                } else {
                    "WireGuard"
                }
            )
        } else {
            name.to_string()
        };
        let mut config =
            format!("[Interface]\nPrivateKey = {private}\nAddress = {iface}\nMTU = {mtu}\n");
        if !draft.wg_dns.trim().is_empty() {
            config.push_str(&format!("DNS = {}\n", draft.wg_dns.trim()));
        }
        if protocol == "amneziawg" {
            for (key, value) in [
                ("Jc", draft.awg_jc.trim()),
                ("Jmin", draft.awg_jmin.trim()),
                ("Jmax", draft.awg_jmax.trim()),
                ("S1", draft.awg_s1.trim()),
                ("S2", draft.awg_s2.trim()),
                ("H1", draft.awg_h1.trim()),
                ("H2", draft.awg_h2.trim()),
                ("H3", draft.awg_h3.trim()),
                ("H4", draft.awg_h4.trim()),
            ] {
                if !value.is_empty() {
                    config.push_str(&format!("{key} = {value}\n"));
                }
            }
        }
        config.push_str(&format!(
            "\n[Peer]\nPublicKey = {peer}\nEndpoint = {endpoint}\nAllowedIPs = {allowed}\n"
        ));
        if !draft.wg_preshared_key.trim().is_empty() {
            config.push_str(&format!(
                "PresharedKey = {}\n",
                draft.wg_preshared_key.trim()
            ));
        }
        if keepalive > 0 {
            config.push_str(&format!("PersistentKeepalive = {keepalive}\n"));
        }
        return Ok((config, suggestion, true));
    }

    if address.is_empty() {
        return Err("server address is required".into());
    }
    let port: u16 = draft
        .port
        .trim()
        .parse()
        .map_err(|_| "port must be a number between 1 and 65535".to_string())?;
    if port == 0 {
        return Err("port must be a number between 1 and 65535".into());
    }
    if secret.is_empty() {
        return Err("UUID or password is required".into());
    }
    let suggestion = if name.is_empty() {
        format!("{} · {address}:{port}", protocol.to_ascii_uppercase())
    } else {
        name.to_string()
    };
    let host_for_url = if address.contains(':') && !address.starts_with('[') {
        format!("[{address}]")
    } else {
        address.to_string()
    };
    let encode = |value: &str| -> String {
        url::form_urlencoded::byte_serialize(value.as_bytes()).collect()
    };

    match protocol.as_str() {
        "vless" | "trojan" => {
            let scheme = protocol.as_str();
            let mut url = url::Url::parse(&format!(
                "{scheme}://{}@{host_for_url}:{port}",
                encode(secret)
            ))
            .map_err(|error| format!("invalid address: {error}"))?;
            {
                let mut query = url.query_pairs_mut();
                if scheme == "vless" {
                    query.append_pair("encryption", "none");
                    if !flow.is_empty() {
                        query.append_pair("flow", flow);
                    }
                }
                query.append_pair("security", security);
                if !sni.is_empty() {
                    query.append_pair("sni", sni);
                }
                if security != "none" {
                    if !fingerprint.is_empty() {
                        query.append_pair("fp", fingerprint);
                    }
                    if !alpn.is_empty() {
                        query.append_pair("alpn", alpn);
                    }
                    if draft.allow_insecure {
                        query.append_pair("allowInsecure", "1");
                    }
                }
                if security == "reality" {
                    if !draft.reality_public_key.trim().is_empty() {
                        query.append_pair("pbk", draft.reality_public_key.trim());
                    }
                    if !draft.reality_short_id.trim().is_empty() {
                        query.append_pair("sid", draft.reality_short_id.trim());
                    }
                    if !spider_x.is_empty() {
                        query.append_pair("spx", spider_x);
                    }
                }
                query.append_pair("type", network);
                if network == "tcp" && header_type == "http" {
                    query.append_pair("headerType", "http");
                }
                if network == "grpc" && draft.grpc_multi {
                    query.append_pair("mode", "multi");
                }
                if network == "ws" {
                    if !ws_early_data.is_empty() {
                        if let Ok(value) = ws_early_data.parse::<u32>() {
                            query.append_pair("ed", &value.to_string());
                        }
                    }
                    if !ws_early_data_header.is_empty() {
                        query.append_pair("eh", ws_early_data_header);
                    }
                }
                if !host.is_empty() {
                    query.append_pair("host", host);
                }
                if !path.is_empty() {
                    if network == "grpc" {
                        query.append_pair("serviceName", path);
                    } else if matches!(network, "ws" | "h2" | "xhttp") {
                        query.append_pair("path", path);
                    }
                }
                if network == "xhttp" {
                    let mode = match draft.xhttp_mode.trim() {
                        "packet-up" | "stream-up" => draft.xhttp_mode.trim(),
                        _ => "auto",
                    };
                    query.append_pair("mode", mode);
                }
            }
            url.set_fragment(Some(&suggestion));
            Ok((url.into(), suggestion, false))
        }
        "vmess" => {
            let alter_id: u32 = if draft.vmess_alter_id.trim().is_empty() {
                0
            } else {
                draft
                    .vmess_alter_id
                    .trim()
                    .parse()
                    .map_err(|_| "alter ID must be a number".to_string())?
            };
            let cipher = match draft.vmess_encryption.trim() {
                "aes-128-gcm" | "chacha20-poly1305" | "none" => draft.vmess_encryption.trim(),
                _ => "auto",
            };
            let payload = serde_json::json!({
                "v": "2",
                "ps": suggestion,
                "add": address,
                "port": port.to_string(),
                "id": secret,
                "aid": alter_id.to_string(),
                "scy": cipher,
                "net": network,
                "type": if header_type == "http" { "http" } else { "none" },
                "host": if host.is_empty() { sni } else { host },
                "path": path,
                "tls": if security == "none" { "" } else { "tls" },
                "sni": sni,
                "alpn": alpn,
                "fp": fingerprint,
            });
            let encoded = base64::engine::general_purpose::STANDARD.encode(payload.to_string());
            Ok((format!("vmess://{encoded}"), suggestion, false))
        }
        "ss" => {
            let method = if method.is_empty() {
                "aes-256-gcm"
            } else {
                method
            };
            let credentials = base64::engine::general_purpose::URL_SAFE_NO_PAD
                .encode(format!("{method}:{secret}"));
            let mut url = url::Url::parse(&format!("ss://{credentials}@{host_for_url}:{port}"))
                .map_err(|error| format!("invalid address: {error}"))?;
            url.set_fragment(Some(&suggestion));
            Ok((url.into(), suggestion, false))
        }
        other => Err(format!("unsupported protocol: {other}")),
    }
}

/// Text shown in the config editor: native bodies verbatim, JSON pretty,
/// and a share link as a last-resort fallback.
fn profile_config_text(profile: &config::Profile) -> String {
    if let Some(raw) = profile.raw_config.as_ref() {
        return raw.clone();
    }
    if !profile.config.is_null() {
        return serde_json::to_string_pretty(&profile.config).unwrap_or_default();
    }
    profile.source.clone().unwrap_or_default()
}

/// Subject and body for the Share action.
fn profile_share(profile: &config::Profile) -> (String, String) {
    (profile.name.clone(), profile_config_text(profile))
}

/// Render share text as a scannable QR code on a white background.
fn qr_image(text: &str) -> Option<slint::Image> {
    let code = qrcodegen::QrCode::encode_text(text, qrcodegen::QrCodeEcc::Low).ok()?;
    let border = 4i32;
    let scale = 4i32;
    let modules = code.size();
    let dimension = (modules + border * 2) * scale;
    let dimension = dimension.max(1) as u32;
    let mut buffer = slint::SharedPixelBuffer::<slint::Rgba8Pixel>::new(dimension, dimension);
    {
        let pixels = buffer.make_mut_slice();
        for pixel in pixels.iter_mut() {
            *pixel = slint::Rgba8Pixel {
                r: 255,
                g: 255,
                b: 255,
                a: 255,
            };
        }
    }
    {
        let pixels = buffer.make_mut_slice();
        for y in 0..modules {
            for x in 0..modules {
                if !code.get_module(x, y) {
                    continue;
                }
                for dy in 0..scale {
                    for dx in 0..scale {
                        let px = ((x + border) * scale + dx) as u32;
                        let py = ((y + border) * scale + dy) as u32;
                        let index = (py * dimension + px) as usize;
                        pixels[index] = slint::Rgba8Pixel {
                            r: 8,
                            g: 17,
                            b: 27,
                            a: 255,
                        };
                    }
                }
            }
        }
    }
    Some(slint::Image::from_rgba8(buffer))
}

/// Validate an edited config and apply it to a copy of the existing profile.
///
/// A subscription profile keeps its group and stable node identity. The edit is
/// local until the next refresh; refreshing the subscription replaces it with
/// the provider's config and name.
fn profile_from_edited_text(
    existing: &config::Profile,
    text: &str,
) -> Result<config::Profile, String> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Err("config is empty".into());
    }

    let mut updated = existing.clone();
    updated.config_customized = true;

    if trimmed.starts_with('{') {
        let value: serde_json::Value =
            serde_json::from_str(trimmed).map_err(|error| format!("invalid JSON: {error}"))?;
        let has_outbounds = value
            .get("outbounds")
            .is_some_and(serde_json::Value::is_array);
        let has_endpoints = value
            .get("endpoints")
            .is_some_and(serde_json::Value::is_array);
        if !value.is_object() || (!has_outbounds && !has_endpoints) {
            return Err("JSON config needs an \"outbounds\" or \"endpoints\" array".into());
        }
        updated.core = if has_endpoints {
            CoreKind::SingBox
        } else {
            detect_json_core(&value)
        };
        updated.transport = bamdad_core::Transport::Proxy;
        updated.protocol = "custom".to_string();
        updated.address.clear();
        updated.port = 0;
        updated.config = value;
        updated.raw_config = None;
        return Ok(updated);
    }

    if let Some(native) = bamdad_core::native::from_uri(Some(&existing.name), trimmed) {
        updated.core = native.core;
        updated.transport = native.transport;
        updated.protocol = native.protocol;
        updated.address = native.address;
        updated.port = native.port;
        updated.config = native.config;
        updated.raw_config = native.raw_config;
        updated.auth_user = native.auth_user;
        updated.auth_pass = native.auth_pass;
        return Ok(updated);
    }

    if let Some(native) = bamdad_core::native::profile_from_config(Some(&existing.name), trimmed) {
        updated.core = native.core;
        updated.transport = native.transport;
        updated.protocol = native.protocol;
        updated.address = native.address;
        updated.port = native.port;
        updated.config = native.config;
        updated.raw_config = native.raw_config;
        return Ok(updated);
    }

    if let Ok(spec) = link::parse(None, trimmed) {
        // SIP003 plugins are rendered by sing-box; plain links stay Xray.
        let core = if spec.plugin.is_empty() {
            CoreKind::Xray
        } else {
            CoreKind::SingBox
        };
        updated.core = core;
        updated.transport = bamdad_core::Transport::Proxy;
        updated.protocol = spec.protocol.as_str().to_string();
        updated.address = spec.address.clone();
        updated.port = spec.port;
        updated.config = config::config_from_spec(core, &spec);
        updated.raw_config = None;
        return Ok(updated);
    }

    Err("config is not a supported share link, native config, or JSON object".into())
}

// Token kinds shared with the Highlight view in components.slint.
const HL_TEXT: i32 = 0;
const HL_KEYWORD: i32 = 1;
const HL_STRING: i32 = 2;
const HL_NUMBER: i32 = 3;
const HL_COMMENT: i32 = 4;
const HL_PUNCT: i32 = 5;
const HL_KEY: i32 = 6;

fn push_highlight(runs: &mut Vec<HighlightRun>, text: &str, kind: i32, italic: bool) {
    if text.is_empty() {
        return;
    }
    if let Some(last) = runs.last_mut() {
        if last.kind == kind && last.italic == italic {
            last.text = format!("{}{}", last.text, text).into();
            return;
        }
    }
    runs.push(HighlightRun {
        text: text.into(),
        kind,
        italic,
    });
}

fn flush_highlight_line(lines: &mut Vec<HighlightLine>, runs: &mut Vec<HighlightRun>) {
    if runs.is_empty() {
        runs.push(HighlightRun {
            text: " ".into(),
            kind: HL_TEXT,
            italic: false,
        });
    }
    lines.push(HighlightLine {
        number: "".into(),
        runs: ModelRc::new(VecModel::from(std::mem::take(runs))),
    });
}

fn highlight_json(text: &str) -> Vec<HighlightLine> {
    let characters: Vec<char> = text.chars().collect();
    let mut lines = Vec::new();
    let mut runs = Vec::new();
    let mut index = 0;
    while index < characters.len() {
        let character = characters[index];
        match character {
            '\n' => {
                flush_highlight_line(&mut lines, &mut runs);
                index += 1;
            }
            '\r' => index += 1,
            '"' => {
                let start = index;
                index += 1;
                while index < characters.len() {
                    if characters[index] == '\\' {
                        index = (index + 2).min(characters.len());
                    } else if characters[index] == '"' {
                        index += 1;
                        break;
                    } else if characters[index] == '\n' {
                        break;
                    } else {
                        index += 1;
                    }
                }
                let token: String = characters[start..index].iter().collect();
                let mut look = index;
                while look < characters.len()
                    && characters[look].is_whitespace()
                    && characters[look] != '\n'
                {
                    look += 1;
                }
                let kind = if look < characters.len() && characters[look] == ':' {
                    HL_KEY
                } else {
                    HL_STRING
                };
                push_highlight(&mut runs, &token, kind, false);
            }
            '-' | '0'..='9' => {
                let start = index;
                while index < characters.len()
                    && (characters[index].is_ascii_digit()
                        || matches!(characters[index], '-' | '+' | '.' | 'e' | 'E'))
                {
                    index += 1;
                }
                let token: String = characters[start..index].iter().collect();
                push_highlight(&mut runs, &token, HL_NUMBER, false);
            }
            character if character.is_ascii_alphabetic() || character == '_' => {
                let start = index;
                while index < characters.len()
                    && (characters[index].is_ascii_alphanumeric() || characters[index] == '_')
                {
                    index += 1;
                }
                let token: String = characters[start..index].iter().collect();
                let kind = if matches!(token.as_str(), "true" | "false" | "null") {
                    HL_KEYWORD
                } else {
                    HL_TEXT
                };
                push_highlight(&mut runs, &token, kind, false);
            }
            '/' if index + 1 < characters.len() && characters[index + 1] == '/' => {
                let start = index;
                while index < characters.len() && characters[index] != '\n' {
                    index += 1;
                }
                let token: String = characters[start..index].iter().collect();
                push_highlight(&mut runs, &token, HL_COMMENT, true);
            }
            '#' => {
                let start = index;
                while index < characters.len() && characters[index] != '\n' {
                    index += 1;
                }
                let token: String = characters[start..index].iter().collect();
                push_highlight(&mut runs, &token, HL_COMMENT, true);
            }
            character if character.is_whitespace() => {
                let start = index;
                while index < characters.len()
                    && characters[index].is_whitespace()
                    && characters[index] != '\n'
                {
                    index += 1;
                }
                let token: String = characters[start..index].iter().collect();
                push_highlight(&mut runs, &token, HL_TEXT, false);
            }
            other => {
                push_highlight(&mut runs, &other.to_string(), HL_PUNCT, false);
                index += 1;
            }
        }
    }
    flush_highlight_line(&mut lines, &mut runs);
    lines
}

fn highlight_ini_line(line: &str) -> HighlightLine {
    let mut runs = Vec::new();
    let trimmed_start = line.trim_start();
    let leading = &line[..line.len() - trimmed_start.len()];
    push_highlight(&mut runs, leading, HL_TEXT, false);
    if trimmed_start.is_empty() {
        push_highlight(&mut runs, " ", HL_TEXT, false);
        return HighlightLine {
            number: "".into(),
            runs: ModelRc::new(VecModel::from(runs)),
        };
    }
    if trimmed_start.starts_with('#') || trimmed_start.starts_with(';') {
        push_highlight(&mut runs, trimmed_start, HL_COMMENT, true);
        return HighlightLine {
            number: "".into(),
            runs: ModelRc::new(VecModel::from(runs)),
        };
    }
    if trimmed_start.starts_with("-----") {
        push_highlight(&mut runs, trimmed_start, HL_COMMENT, true);
        return HighlightLine {
            number: "".into(),
            runs: ModelRc::new(VecModel::from(runs)),
        };
    }
    if trimmed_start.starts_with('[') && trimmed_start.contains(']') {
        let end = trimmed_start.find(']').unwrap_or(trimmed_start.len() - 1) + 1;
        push_highlight(&mut runs, &trimmed_start[..end], HL_KEYWORD, false);
        push_highlight(&mut runs, &trimmed_start[end..], HL_TEXT, false);
        return HighlightLine {
            number: "".into(),
            runs: ModelRc::new(VecModel::from(runs)),
        };
    }
    let (body, comment) = if let Some(index) = trimmed_start
        .find(" #")
        .or_else(|| trimmed_start.find(" ;"))
    {
        (&trimmed_start[..index], Some(&trimmed_start[index..]))
    } else {
        (trimmed_start, None)
    };
    if let Some(equal) = body.find('=') {
        let key = body[..equal].trim_end();
        push_highlight(&mut runs, key, HL_KEY, false);
        push_highlight(&mut runs, &body[key.len()..equal], HL_TEXT, false);
        push_highlight(&mut runs, "=", HL_PUNCT, false);
        let value = &body[equal + 1..];
        let value_trimmed = value.trim_start();
        push_highlight(
            &mut runs,
            &value[..value.len() - value_trimmed.len()],
            HL_TEXT,
            false,
        );
        if value_trimmed.starts_with('"') || value_trimmed.starts_with('\'') {
            push_highlight(&mut runs, value_trimmed, HL_STRING, false);
        } else if value_trimmed.parse::<f64>().is_ok() {
            push_highlight(&mut runs, value_trimmed, HL_NUMBER, false);
        } else if matches!(value_trimmed, "true" | "false" | "yes" | "no") {
            push_highlight(&mut runs, value_trimmed, HL_KEYWORD, false);
        } else {
            push_highlight(&mut runs, value_trimmed, HL_TEXT, false);
        }
    } else if body
        .chars()
        .all(|character| character.is_ascii_alphanumeric() || matches!(character, '+' | '/' | '='))
    {
        push_highlight(&mut runs, body, HL_STRING, false);
    } else {
        let directive = body.split_whitespace().next().unwrap_or(body);
        push_highlight(&mut runs, directive, HL_KEYWORD, false);
        push_highlight(&mut runs, &body[directive.len()..], HL_TEXT, false);
    }
    if let Some(comment) = comment {
        push_highlight(&mut runs, comment, HL_COMMENT, true);
    }
    HighlightLine {
        number: "".into(),
        runs: ModelRc::new(VecModel::from(runs)),
    }
}

fn highlight_url(text: &str) -> Vec<HighlightLine> {
    let mut lines = Vec::new();
    for line in text.split('\n') {
        let line = line.strip_suffix('\r').unwrap_or(line);
        let mut runs = Vec::new();
        if line.trim().is_empty() {
            push_highlight(&mut runs, " ", HL_TEXT, false);
            lines.push(HighlightLine {
                number: "".into(),
                runs: ModelRc::new(VecModel::from(runs)),
            });
            continue;
        }
        let Some(scheme_end) = line.find("://") else {
            push_highlight(&mut runs, line, HL_TEXT, false);
            lines.push(HighlightLine {
                number: "".into(),
                runs: ModelRc::new(VecModel::from(runs)),
            });
            continue;
        };
        push_highlight(&mut runs, &line[..scheme_end], HL_KEYWORD, false);
        push_highlight(&mut runs, "://", HL_PUNCT, false);
        let rest = &line[scheme_end + 3..];
        let (body, fragment) = match rest.split_once('#') {
            Some((body, fragment)) => (body, Some(fragment)),
            None => (rest, None),
        };
        let (path, query) = match body.split_once('?') {
            Some((path, query)) => (path, Some(query)),
            None => (body, None),
        };
        push_highlight(&mut runs, path, HL_TEXT, false);
        if let Some(query) = query {
            push_highlight(&mut runs, "?", HL_PUNCT, false);
            for (index, pair) in query.split('&').enumerate() {
                if index > 0 {
                    push_highlight(&mut runs, "&", HL_PUNCT, false);
                }
                let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
                push_highlight(&mut runs, key, HL_KEY, false);
                if !value.is_empty() {
                    push_highlight(&mut runs, "=", HL_PUNCT, false);
                    push_highlight(&mut runs, value, HL_STRING, false);
                }
            }
        }
        if let Some(fragment) = fragment {
            push_highlight(&mut runs, "#", HL_PUNCT, false);
            push_highlight(&mut runs, fragment, HL_STRING, false);
        }
        lines.push(HighlightLine {
            number: "".into(),
            runs: ModelRc::new(VecModel::from(runs)),
        });
    }
    lines
}

fn highlight_lines(text: &str) -> Vec<HighlightLine> {
    let trimmed = text.trim_start();
    if trimmed.starts_with('{') {
        return highlight_json(text);
    }
    if text
        .lines()
        .find(|line| !line.trim().is_empty())
        .and_then(|line| line.split_once("://"))
        .is_some_and(|(scheme, _)| {
            !scheme.is_empty()
                && scheme.chars().all(|character| {
                    character.is_ascii_alphanumeric() || matches!(character, '+' | '-' | '.')
                })
        })
    {
        return highlight_url(text);
    }
    text.split('\n')
        .map(|line| highlight_ini_line(line.strip_suffix('\r').unwrap_or(line)))
        .collect()
}

/// The desktop preview is a fixed-width monospace pane. Soft-wrap the
/// highlighted runs here so every visual row has a stable line number; Slint
/// cannot wrap a HorizontalLayout of colored runs by itself.
const EDITOR_WRAP_COLUMNS: usize = 52;

fn wrap_highlight_lines(lines: Vec<HighlightLine>, columns: usize) -> Vec<HighlightLine> {
    let columns = columns.max(8);
    let mut wrapped = Vec::new();
    for (line_index, line) in lines.into_iter().enumerate() {
        let mut characters: Vec<(char, i32, bool)> = Vec::new();
        for run in line.runs.iter() {
            for character in run.text.chars() {
                characters.push((character, run.kind, run.italic));
            }
        }
        if characters.is_empty() {
            characters.push((' ', HL_TEXT, false));
        }
        let mut start = 0;
        let mut first = true;
        while start < characters.len() {
            let mut end = (start + columns).min(characters.len());
            if end < characters.len() {
                if let Some(position) = characters[start..end]
                    .iter()
                    .rposition(|(character, _, _)| character.is_whitespace())
                {
                    if position > 0 {
                        end = start + position + 1;
                    }
                }
            }
            let mut runs = Vec::new();
            for (character, kind, italic) in &characters[start..end] {
                push_highlight(&mut runs, &character.to_string(), *kind, *italic);
            }
            if runs.is_empty() {
                runs.push(HighlightRun {
                    text: " ".into(),
                    kind: HL_TEXT,
                    italic: false,
                });
            }
            wrapped.push(HighlightLine {
                number: if first {
                    (line_index + 1).to_string().into()
                } else {
                    "".into()
                },
                runs: ModelRc::new(VecModel::from(runs)),
            });
            first = false;
            start = end;
        }
    }
    wrapped
}

fn highlight_model(text: &str) -> ModelRc<HighlightLine> {
    ModelRc::new(VecModel::from(wrap_highlight_lines(
        highlight_lines(text),
        EDITOR_WRAP_COLUMNS,
    )))
}

const LINT_ERROR: i32 = 2;
const LINT_WARNING: i32 = 1;

fn lint_line(line: Option<usize>, message: impl Into<String>, severity: i32) -> LintLine {
    LintLine {
        line: line.map(|line| line.to_string()).unwrap_or_default().into(),
        message: message.into().into(),
        severity,
    }
}

fn lint_json_config(text: &str, core: &str) -> Vec<LintLine> {
    let mut out = Vec::new();
    let value: serde_json::Value = match serde_json::from_str(text) {
        Ok(value) => value,
        Err(error) => {
            out.push(lint_line(
                Some(error.line()),
                format!("Invalid JSON at column {}: {error}", error.column()),
                LINT_ERROR,
            ));
            return out;
        }
    };
    let Some(object) = value.as_object() else {
        out.push(lint_line(
            None,
            "The document must be a JSON object",
            LINT_ERROR,
        ));
        return out;
    };
    if object.is_empty() {
        out.push(lint_line(
            None,
            "The document is an empty object",
            LINT_WARNING,
        ));
    }
    let is_singbox = core.to_ascii_lowercase().contains("sing")
        || object
            .get("outbounds")
            .and_then(serde_json::Value::as_array)
            .and_then(|outbounds| outbounds.first())
            .and_then(|outbound| outbound.get("type"))
            .is_some();
    match object.get("outbounds") {
        None => out.push(lint_line(
            None,
            "Client configs need an `outbounds` array",
            LINT_ERROR,
        )),
        Some(serde_json::Value::Array(outbounds)) if outbounds.is_empty() => out.push(lint_line(
            None,
            "`outbounds` is empty, so the core has no route",
            LINT_ERROR,
        )),
        Some(serde_json::Value::Array(outbounds)) => {
            for (index, outbound) in outbounds.iter().enumerate() {
                let number = index + 1;
                let Some(outbound) = outbound.as_object() else {
                    out.push(lint_line(
                        None,
                        format!("Outbound {number} is not an object"),
                        LINT_ERROR,
                    ));
                    continue;
                };
                if is_singbox {
                    let Some(kind) = outbound.get("type").and_then(serde_json::Value::as_str)
                    else {
                        out.push(lint_line(
                            None,
                            format!("Outbound {number} has no `type` string"),
                            LINT_ERROR,
                        ));
                        continue;
                    };
                    let known = [
                        "direct",
                        "block",
                        "dns",
                        "socks",
                        "http",
                        "shadowsocks",
                        "vmess",
                        "vless",
                        "trojan",
                        "wireguard",
                        "hysteria",
                        "hysteria2",
                        "tuic",
                        "shadowtls",
                        "anytls",
                        "tor",
                        "ssh",
                        "selector",
                        "urltest",
                    ];
                    if !known.contains(&kind) {
                        out.push(lint_line(
                            None,
                            format!("Outbound {number} uses unknown sing-box type `{kind}`"),
                            LINT_WARNING,
                        ));
                    }
                    let remote =
                        !matches!(kind, "direct" | "block" | "dns" | "selector" | "urltest");
                    if remote {
                        if outbound
                            .get("server")
                            .and_then(serde_json::Value::as_str)
                            .map(str::trim)
                            .unwrap_or_default()
                            .is_empty()
                        {
                            out.push(lint_line(
                                None,
                                format!("Outbound {number} (`{kind}`) is missing `server`"),
                                LINT_ERROR,
                            ));
                        }
                        if outbound
                            .get("server_port")
                            .and_then(serde_json::Value::as_u64)
                            .is_none()
                        {
                            out.push(lint_line(
                                None,
                                format!("Outbound {number} (`{kind}`) is missing `server_port`"),
                                LINT_ERROR,
                            ));
                        }
                    }
                } else {
                    let Some(kind) = outbound.get("protocol").and_then(serde_json::Value::as_str)
                    else {
                        let hint = if outbound.get("type").is_some() {
                            " (found `type`; Xray expects `protocol` keyed outbounds)"
                        } else {
                            ""
                        };
                        out.push(lint_line(
                            None,
                            format!("Outbound {number} has no `protocol` string{hint}"),
                            LINT_ERROR,
                        ));
                        continue;
                    };
                    let known = [
                        "vless",
                        "vmess",
                        "trojan",
                        "shadowsocks",
                        "socks",
                        "http",
                        "freedom",
                        "blackhole",
                        "dns",
                        "wireguard",
                        "loopback",
                    ];
                    if !known.contains(&kind) {
                        out.push(lint_line(
                            None,
                            format!("Outbound {number} uses unknown Xray protocol `{kind}`"),
                            LINT_WARNING,
                        ));
                    }
                    let remote = matches!(
                        kind,
                        "vless"
                            | "vmess"
                            | "trojan"
                            | "shadowsocks"
                            | "socks"
                            | "http"
                            | "wireguard"
                    );
                    if remote {
                        match outbound.get("settings") {
                            None => out.push(lint_line(
                                None,
                                format!("Outbound {number} (`{kind}`) has no `settings` object"),
                                LINT_ERROR,
                            )),
                            Some(serde_json::Value::Object(settings)) => {
                                if matches!(
                                    kind,
                                    "vless" | "vmess" | "trojan" | "shadowsocks"
                                ) {
                                    let legacy_key = if matches!(kind, "vless" | "vmess") {
                                        "vnext"
                                    } else {
                                        "servers"
                                    };
                                    let has_legacy = settings
                                        .get(legacy_key)
                                        .and_then(serde_json::Value::as_array)
                                        .is_some_and(|servers| !servers.is_empty());
                                    let has_flat_endpoint = settings
                                        .get("address")
                                        .and_then(serde_json::Value::as_str)
                                        .is_some_and(|address| !address.trim().is_empty())
                                        && settings
                                            .get("port")
                                            .and_then(serde_json::Value::as_u64)
                                            .is_some_and(|port| port > 0);
                                    let missing_field = match kind {
                                        "vless" => {
                                            settings.get("id").and_then(serde_json::Value::as_str).is_none_or(str::is_empty)
                                                || settings
                                                    .get("encryption")
                                                    .and_then(serde_json::Value::as_str)
                                                    .is_none_or(str::is_empty)
                                        }
                                        "vmess" => settings
                                            .get("id")
                                            .and_then(serde_json::Value::as_str)
                                            .is_none_or(str::is_empty),
                                        "trojan" => settings
                                            .get("password")
                                            .and_then(serde_json::Value::as_str)
                                            .is_none_or(str::is_empty),
                                        "shadowsocks" => {
                                            settings.get("method").and_then(serde_json::Value::as_str).is_none_or(str::is_empty)
                                                || settings
                                                    .get("password")
                                                    .and_then(serde_json::Value::as_str)
                                                    .is_none_or(str::is_empty)
                                        }
                                        _ => false,
                                    };
                                    if (!has_flat_endpoint || missing_field) && !has_legacy {
                                        out.push(lint_line(
                                            None,
                                            format!(
                                                "Outbound {number} (`{kind}`) needs flat `settings.address`, `settings.port` and protocol credentials"
                                            ),
                                            LINT_ERROR,
                                        ));
                                    }
                                }
                            }
                            Some(_) => out.push(lint_line(
                                None,
                                format!("Outbound {number} `settings` must be an object"),
                                LINT_ERROR,
                            )),
                        }
                    }
                }
            }
        }
        Some(_) => out.push(lint_line(None, "`outbounds` must be an array", LINT_ERROR)),
    }
    if let Some(inbounds) = object.get("inbounds") {
        if !inbounds.is_array() {
            out.push(lint_line(None, "`inbounds` must be an array", LINT_ERROR));
        }
    }
    if let Some(routing) = object.get("routing") {
        if !routing.is_object() {
            out.push(lint_line(None, "`routing` must be an object", LINT_ERROR));
        }
    }
    out
}

fn lint_openvpn(text: &str) -> Vec<LintLine> {
    let mut out = Vec::new();
    let mut stack: Vec<(String, usize)> = Vec::new();
    let mut has_client = false;
    let mut has_remote = false;
    let mut has_proto = false;
    let mut has_dev = false;
    for (index, raw) in text.lines().enumerate() {
        let line = raw.trim();
        let number = index + 1;
        if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
            continue;
        }
        if line.starts_with('<') {
            if let Some(tag) = line.strip_prefix("</") {
                let tag = tag.trim_end_matches('>').trim();
                match stack.pop() {
                    Some((open, opened_at)) if open == tag => {}
                    Some((open, opened_at)) => out.push(lint_line(
                        Some(number),
                        format!("`</{tag}>` does not match `<{open}>` from line {opened_at}"),
                        LINT_ERROR,
                    )),
                    None => out.push(lint_line(
                        Some(number),
                        format!("Unexpected closing tag `</{tag}>`"),
                        LINT_ERROR,
                    )),
                }
            } else if let Some(tag) = line.strip_prefix('<') {
                let tag = tag.split('>').next().unwrap_or("").trim();
                if !tag.is_empty() {
                    stack.push((tag.to_string(), number));
                }
            }
            continue;
        }
        if !stack.is_empty() {
            continue;
        }
        let mut parts = line.split_whitespace();
        let keyword = parts.next().unwrap_or("");
        match keyword {
            "client" | "tls-client" => has_client = true,
            "remote" => {
                has_remote = true;
                let args: Vec<&str> = parts.collect();
                if args.is_empty() {
                    out.push(lint_line(
                        Some(number),
                        "`remote` needs a host name",
                        LINT_ERROR,
                    ));
                } else if args.len() > 3 {
                    out.push(lint_line(
                        Some(number),
                        "`remote` takes at most host, port, and protocol",
                        LINT_WARNING,
                    ));
                } else if args.len() == 2 && args[1].parse::<u16>().is_err() {
                    out.push(lint_line(
                        Some(number),
                        format!("`remote` port `{}` is not a number", args[1]),
                        LINT_WARNING,
                    ));
                }
            }
            "proto" => has_proto = true,
            "dev" | "dev-type" => has_dev = true,
            _ => {}
        }
    }
    for (tag, opened_at) in stack {
        out.push(lint_line(
            Some(opened_at),
            format!("Inline `<{tag}>` block is never closed"),
            LINT_ERROR,
        ));
    }
    if !has_client {
        out.push(lint_line(
            None,
            "No `client` or `tls-client` directive; this may not be a client profile",
            LINT_WARNING,
        ));
    }
    if !has_remote {
        out.push(lint_line(
            None,
            "No `remote` directive; the server address is missing",
            LINT_ERROR,
        ));
    }
    if !has_proto {
        out.push(lint_line(
            None,
            "No `proto` directive; OpenVPN falls back to udp",
            LINT_WARNING,
        ));
    }
    if !has_dev {
        out.push(lint_line(
            None,
            "No `dev` directive; OpenVPN uses the default tun device",
            LINT_WARNING,
        ));
    }
    out
}

fn valid_wireguard_key(value: &str) -> bool {
    base64::engine::general_purpose::STANDARD
        .decode(value.trim())
        .map(|bytes| bytes.len() == 32)
        .unwrap_or(false)
}

fn valid_wireguard_cidr(value: &str) -> bool {
    let body = value.trim().trim_end_matches(',');
    body.rsplit_once('/')
        .map(|(_, prefix)| prefix.parse::<u8>().is_ok())
        .unwrap_or(false)
}

fn lint_wireguard(text: &str) -> Vec<LintLine> {
    let mut out = Vec::new();
    let mut section = String::new();
    let mut sections: Vec<(String, usize)> = Vec::new();
    let mut entries: Vec<(String, String, String, usize)> = Vec::new();
    for (index, raw) in text.lines().enumerate() {
        let line = raw.trim();
        let number = index + 1;
        if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
            continue;
        }
        if line.starts_with('[') {
            let Some(end) = line.find(']') else {
                out.push(lint_line(
                    Some(number),
                    "Section header is missing `]`",
                    LINT_ERROR,
                ));
                continue;
            };
            let name = line[1..end].trim().to_ascii_lowercase();
            if !matches!(name.as_str(), "interface" | "peer") {
                out.push(lint_line(
                    Some(number),
                    format!("Unknown section `[{name}]`"),
                    LINT_WARNING,
                ));
            }
            if !section.is_empty() && name == "interface" {
                out.push(lint_line(
                    Some(number),
                    "Duplicate `[Interface]` section",
                    LINT_WARNING,
                ));
            }
            section = name.clone();
            sections.push((name, number));
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            out.push(lint_line(
                Some(number),
                "Expected `Key = value` inside a section",
                LINT_ERROR,
            ));
            continue;
        };
        if section.is_empty() {
            out.push(lint_line(
                Some(number),
                "`Key = value` appears before any section header",
                LINT_ERROR,
            ));
            continue;
        }
        entries.push((
            section.clone(),
            key.trim().to_ascii_lowercase(),
            value.trim().to_string(),
            number,
        ));
    }
    let interface_count = sections
        .iter()
        .filter(|(name, _)| name == "interface")
        .count();
    let peer_count = sections.iter().filter(|(name, _)| name == "peer").count();
    if interface_count == 0 {
        out.push(lint_line(
            None,
            "No `[Interface]` section found",
            LINT_ERROR,
        ));
    }
    if peer_count == 0 {
        out.push(lint_line(None, "No `[Peer]` section found", LINT_ERROR));
    }
    for (section, key, value, number) in &entries {
        let is_key = matches!(key.as_str(), "privatekey" | "publickey" | "presharedkey");
        if is_key && !valid_wireguard_key(value) {
            out.push(lint_line(
                Some(*number),
                format!("`{key}` must be a base64 32-byte key"),
                LINT_ERROR,
            ));
        }
        if key == "address" && !valid_wireguard_cidr(value) {
            out.push(lint_line(
                Some(*number),
                "`Address` should include a prefix, for example `10.0.0.2/32`",
                LINT_WARNING,
            ));
        }
        if key == "allowedips" {
            for cidr in value.split(',') {
                if !cidr.trim().is_empty() && !valid_wireguard_cidr(cidr) {
                    out.push(lint_line(
                        Some(*number),
                        format!("`AllowedIPs` entry `{}` has no valid prefix", cidr.trim()),
                        LINT_WARNING,
                    ));
                }
            }
        }
        if key == "endpoint" {
            let endpoint = value.trim();
            let port = endpoint
                .rsplit_once(':')
                .map(|(_, port)| port.trim().trim_end_matches(']'))
                .filter(|port| port.parse::<u16>().is_ok());
            if port.is_none() {
                out.push(lint_line(
                    Some(*number),
                    "`Endpoint` should be `host:port`",
                    LINT_WARNING,
                ));
            }
        }
        if section.as_str() == "interface"
            && matches!(key.as_str(), "privatekey" | "address")
            && value.is_empty()
        {
            out.push(lint_line(
                Some(*number),
                format!("`{key}` is empty"),
                LINT_ERROR,
            ));
        }
        if section.as_str() == "peer"
            && matches!(key.as_str(), "publickey" | "allowedips")
            && value.is_empty()
        {
            out.push(lint_line(
                Some(*number),
                format!("`{key}` is empty"),
                LINT_ERROR,
            ));
        }
    }
    out
}

fn lint_share_link(text: &str) -> Vec<LintLine> {
    let mut out = Vec::new();
    let mut found = false;
    for (index, raw) in text.lines().enumerate() {
        let line = raw.trim();
        if line.is_empty() {
            continue;
        }
        found = true;
        if !line.contains("://") {
            out.push(lint_line(
                Some(index + 1),
                "Expected a share link such as `vless://…`",
                LINT_ERROR,
            ));
            continue;
        }
        if bamdad_core::native::from_uri(None, line).is_none() {
            if let Err(error) = bamdad_core::link::parse(None, line) {
                out.push(lint_line(Some(index + 1), error.to_string(), LINT_ERROR));
            }
        }
    }
    if !found {
        out.push(lint_line(None, "No share link found", LINT_WARNING));
    }
    out
}

fn lint_edited_config(text: &str, core: &str, protocol: &str) -> Vec<LintLine> {
    let trimmed = text.trim_start();
    if trimmed.starts_with('{') || trimmed.starts_with('[') {
        return lint_json_config(text, core);
    }
    let lower = text.to_ascii_lowercase();
    if lower.contains("[interface]") || lower.contains("[peer]") {
        return lint_wireguard(text);
    }
    if lower.contains("<ca>")
        || lower.contains("<cert>")
        || lower.contains("tls-client")
        || lower
            .lines()
            .any(|line| line.trim_start().starts_with("remote "))
        || protocol.eq_ignore_ascii_case("openvpn")
        || core.eq_ignore_ascii_case("openvpn")
    {
        return lint_openvpn(text);
    }
    if text
        .lines()
        .find(|line| !line.trim().is_empty())
        .map(|line| line.contains("://"))
        .unwrap_or(false)
    {
        return lint_share_link(text);
    }
    Vec::new()
}

fn apply_editor_preview(ui: &AppWindow, text: &str, core: &str, protocol: &str) {
    let problems = lint_edited_config(text, core, protocol);
    let errors = problems
        .iter()
        .filter(|problem| problem.severity == LINT_ERROR)
        .count();
    let warnings = problems
        .iter()
        .filter(|problem| problem.severity == LINT_WARNING)
        .count();
    ui.set_edit_lint_lines(ModelRc::new(VecModel::from(problems)));
    ui.set_edit_lint_errors(errors as i32);
    ui.set_edit_lint_warnings(warnings as i32);
    ui.set_edit_lint_summary(
        match (errors, warnings) {
            (0, 0) => "No syntax problems".to_string(),
            (0, 1) => "1 warning".to_string(),
            (0, warnings) => format!("{warnings} warnings"),
            (1, 0) => "1 error".to_string(),
            (errors, 0) => format!("{errors} errors"),
            (1, 1) => "1 error · 1 warning".to_string(),
            (1, warnings) => format!("1 error · {warnings} warnings"),
            (errors, 1) => format!("{errors} errors · 1 warning"),
            (errors, warnings) => format!("{errors} errors · {warnings} warnings"),
        }
        .into(),
    );
    ui.set_highlight_lines(highlight_model(text));
}

/// Apply an edited config body to the stored profile. Returns false and logs
/// when the text is not a supported link/native/JSON config.
fn apply_edited_config(
    id: &str,
    text: &str,
    ui: &AppWindow,
    store: &Arc<Mutex<Store>>,
    pings: &PingState,
    logs: &LogBuffer,
) -> bool {
    let mut guard = store.lock().unwrap();
    let Some(position) = guard.profiles.iter().position(|profile| profile.id == id) else {
        return false;
    };
    let existing = guard.profiles[position].clone();
    let reconnect = ui.get_connected() && active_profile_id() == id;
    let updated = match profile_from_edited_text(&existing, text) {
        Ok(profile) => profile,
        Err(error) => {
            drop(guard);
            push_log(ui, logs, format!("config update failed: {error}"));
            set_status(&ui, "Invalid config");
            return false;
        }
    };
    guard.profiles[position] = updated;
    guard.selected = guard
        .selected_id
        .as_ref()
        .and_then(|selected| guard.profile_by_id(selected))
        .map(|profile| profile.name.clone());
    crate::persist::save(&guard);
    publish_groups(ui, &guard, pings);
    drop(guard);
    push_log(ui, logs, "config updated".to_string());
    notify_probe_bypass_change(ui, logs);
    if reconnect {
        push_log(ui, logs, "reconnect to apply the edited config".to_string());
    }
    set_status(&ui, "Config updated");
    true
}

/// Validate and persist an edited config without touching the UI. This runs on
/// the Java main thread so the native Save button never waits on Slint (which
/// may itself be calling into Java for the live notification).
fn store_edited_config(id: &str, text: &str, store: &Arc<Mutex<Store>>) -> Result<(), String> {
    let mut guard = store
        .lock()
        .map_err(|_| "profile store is busy".to_string())?;
    let Some(position) = guard.profiles.iter().position(|profile| profile.id == id) else {
        return Err("config no longer exists".to_string());
    };
    let existing = guard.profiles[position].clone();
    let updated = profile_from_edited_text(&existing, text)?;
    guard.profiles[position] = updated;
    guard.selected = guard
        .selected_id
        .as_ref()
        .and_then(|selected| guard.profile_by_id(selected))
        .map(|profile| profile.name.clone());
    crate::persist::save(&guard);
    Ok(())
}

/// Called from the native Android editor when the user presses Save. The
/// dialog runs on the Java main thread, while Slint's event loop has its own
/// `android_main` thread. Validate/persist synchronously, then refresh the
/// Slint model asynchronously and return without blocking on the UI thread.
pub(crate) fn native_config_edited(id: String, text: String) -> bool {
    let context = IMPORT_CONTEXT.lock().ok().and_then(|guard| {
        guard.as_ref().map(|context| {
            (
                context.ui.clone(),
                context.store.clone(),
                context.pings.clone(),
                context.logs.clone(),
            )
        })
    });
    let Some((ui, store, pings, logs)) = context else {
        return false;
    };
    if let Err(error) = store_edited_config(&id, &text, &store) {
        let weak = ui.clone();
        let logs = logs.clone();
        let _ = slint::invoke_from_event_loop(move || {
            let Some(ui) = weak.upgrade() else { return };
            push_log(&ui, &logs, format!("config update failed: {error}"));
            set_status(&ui, "Invalid config");
        });
        return false;
    }
    let weak = ui;
    let store = store.clone();
    let pings = pings.clone();
    let logs = logs.clone();
    let id = id.clone();
    let _ = slint::invoke_from_event_loop(move || {
        let Some(ui) = weak.upgrade() else { return };
        {
            let guard = store.lock().unwrap();
            publish_groups(&ui, &guard, &pings);
        }
        push_log(&ui, &logs, "config updated".to_string());
        notify_probe_bypass_change(&ui, &logs);
        if ui.get_connected() && active_profile_id() == id {
            push_log(
                &ui,
                &logs,
                "reconnect to apply the edited config".to_string(),
            );
        }
        set_status(&ui, "Config updated");
    });
    true
}

/// Prefer a native config's `remarks` name over a generic "Custom · core".
fn json_profile_name(config: &serde_json::Value, fallback: &str) -> String {
    config
        .get("remarks")
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .unwrap_or(fallback)
        .to_string()
}

fn profiles_from_text(name: &str, text: &str) -> Vec<config::Profile> {
    if let Some(profile) = bamdad_core::native::profile_from_config(Some(name), text) {
        return vec![profile];
    }

    let trimmed = text.trim();
    if trimmed.starts_with('{') {
        if let Ok(value) = serde_json::from_str::<serde_json::Value>(trimmed) {
            if value.is_object()
                && (value.get("outbounds").is_some_and(|v| v.is_array())
                    || value.get("endpoints").is_some_and(|v| v.is_array()))
            {
                let core = if value.get("endpoints").is_some() {
                    CoreKind::SingBox
                } else {
                    detect_json_core(&value)
                };
                let profile_name = json_profile_name(&value, name);
                return vec![config::Profile {
                    id: config::new_id(),
                    name: profile_name,
                    core,
                    transport: bamdad_core::Transport::Proxy,
                    protocol: "custom".to_string(),
                    address: String::new(),
                    port: 0,
                    config: value,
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
                }];
            }
        }
        return Vec::new();
    }

    let mut profiles = Vec::new();
    for line in trimmed
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
    {
        if let Some(profile) = bamdad_core::native::profile_from_link(Some(name), line) {
            profiles.push(profile);
        }
    }
    profiles
}

pub(crate) fn set_active_accent(name: &str) {
    *ACTIVE_ACCENT.lock().unwrap() = name.to_string();
}

pub(crate) fn active_accent_name() -> String {
    ACTIVE_ACCENT.lock().unwrap().clone()
}

pub(crate) fn set_active_profile_name(name: &str) {
    *ACTIVE_PROFILE.lock().unwrap() = name.to_string();
}

pub(crate) fn active_profile_name() -> String {
    ACTIVE_PROFILE.lock().unwrap().clone()
}

pub(crate) fn set_active_profile_id(id: &str) {
    *ACTIVE_PROFILE_ID.lock().unwrap() = id.to_string();
}

pub(crate) fn active_profile_id() -> String {
    ACTIVE_PROFILE_ID.lock().unwrap().clone()
}

/// Whether a native backend is supposed to be reporting right now. Backends
/// from a previous session can deliver one last DOWN/ERROR after a switch or
/// disconnect; those events must not touch the UI.
pub(crate) fn native_events_expected() -> bool {
    NATIVE_TUNNEL_ACTIVE.load(Ordering::SeqCst)
}

/// Records a proxy VpnService failure so the error event that follows arms
/// the kill switch (no tunnel exists to hold the slot).
pub(crate) fn proxy_vpn_failed() {
    PROXY_FAILURE.store(true, Ordering::SeqCst);
}

pub(crate) fn session_id() -> u64 {
    session()
}

pub(crate) fn proxy_generation_current(generation: u64) -> bool {
    let current = session();
    generation != 0
        && generation == current
        && PROXY_VERIFIED_SESSION.load(Ordering::SeqCst) == current
        && !NATIVE_TUNNEL_ACTIVE.load(Ordering::SeqCst)
}

pub(crate) fn native_session_current(generation: u64) -> bool {
    let current = session();
    generation != 0
        && generation == current
        && NATIVE_TUNNEL_ACTIVE.load(Ordering::SeqCst)
        && !matches!(
            connection_phase(),
            ConnectionPhase::Disconnected
                | ConnectionPhase::Failed
                | ConnectionPhase::Stopping
                | ConnectionPhase::Disconnecting
        )
}

/// Handles an Android proxy failure while no activity is attached: stop the
/// core and stale VpnService directly instead of relying on UI callbacks.
pub(crate) fn background_proxy_failure(generation: u64) {
    let current = session();
    if generation == 0
        || generation != current
        || NATIVE_TUNNEL_ACTIVE.load(Ordering::SeqCst)
        || PROXY_VERIFIED_SESSION.load(Ordering::SeqCst) != current
    {
        return;
    }
    ACTIVE_HTTP_PROXY_PORT.store(0, Ordering::Relaxed);
    PROXY_VERIFY_SESSION.store(0, Ordering::SeqCst);
    PROXY_VERIFIED_SESSION.store(0, Ordering::SeqCst);
    PROXY_READY_SESSION.store(0, Ordering::SeqCst);
    PROXY_HANDOFF_SESSION.store(0, Ordering::SeqCst);
    PROXY_FAILURE.store(false, Ordering::SeqCst);
    PROXY_FORWARDER_FAILURE.store(false, Ordering::SeqCst);
    IGNORE_ENGINE_STOP_SESSION.store(current, Ordering::SeqCst);
    if let Some(engine) = ENGINE_HANDLE.lock().unwrap().clone() {
        engine.stop();
    }
    crate::stop_android_vpn();
    #[cfg(not(target_os = "android"))]
    if !(KILL_SWITCH.load(Ordering::SeqCst) && crate::desktop_tun::active()) {
        stop_desktop_tunnel_async();
    }
    if let Ok(mut machine) = connection_machine().lock() {
        machine.set_session(current);
        machine.transition(ConnectionPhase::Failed, "background_proxy_failure", "");
    }
    if KILL_SWITCH.load(Ordering::SeqCst) {
        crate::start_kill_switch();
    }
}

/// Handles any terminal session failure while no activity is attached: stops
/// the platform services, clears ownership flags, and preserves the user's
/// kill-switch policy without relying on Slint callbacks.
pub(crate) fn background_session_failure() {
    let current = session();
    if current == 0
        || matches!(
            connection_phase(),
            ConnectionPhase::Failed | ConnectionPhase::Disconnected
        )
    {
        return;
    }
    NATIVE_TUNNEL_ACTIVE.store(false, Ordering::SeqCst);
    ACTIVE_NATIVE_OPENVPN.store(false, Ordering::SeqCst);
    NATIVE_CONNECTED_SESSION.store(0, Ordering::SeqCst);
    ACTIVE_HTTP_PROXY_PORT.store(0, Ordering::Relaxed);
    PROXY_VERIFY_SESSION.store(0, Ordering::SeqCst);
    PROXY_VERIFIED_SESSION.store(0, Ordering::SeqCst);
    PROXY_READY_SESSION.store(0, Ordering::SeqCst);
    PROXY_FAILURE.store(false, Ordering::SeqCst);
    PROXY_FORWARDER_FAILURE.store(false, Ordering::SeqCst);
    crate::reset_native_event_state();
    IGNORE_ENGINE_STOP_SESSION.store(current, Ordering::SeqCst);
    crate::stop_native_tunnel();
    crate::stop_android_vpn();
    #[cfg(not(target_os = "android"))]
    if !(KILL_SWITCH.load(Ordering::SeqCst) && crate::desktop_tun::active()) {
        stop_desktop_tunnel_async();
    }
    if let Some(engine) = ENGINE_HANDLE.lock().unwrap().clone() {
        engine.stop();
    }
    if let Ok(mut machine) = connection_machine().lock() {
        machine.set_session(current);
        machine.transition(ConnectionPhase::Failed, "background_session_failure", "");
    }
    if KILL_SWITCH.load(Ordering::SeqCst) {
        crate::start_kill_switch();
    }
}

pub(crate) fn ignore_engine_stop_pending(current: u64) -> bool {
    current != 0 && IGNORE_ENGINE_STOP_SESSION.load(Ordering::SeqCst) == current
}

pub(crate) fn clear_ignore_engine_stop(current: u64) {
    let _ =
        IGNORE_ENGINE_STOP_SESSION.compare_exchange(current, 0, Ordering::SeqCst, Ordering::SeqCst);
}

pub fn init(
    ui: &AppWindow,
    engine: EngineHandle,
    runtime: tokio::runtime::Handle,
    events: Receiver<EngineEvent>,
) {
    NETWORK_ONLINE.store(crate::network_available(), Ordering::SeqCst);
    reset_connection_machine(ConnectionPhase::Disconnected, "startup", "");
    SESSION_START.get_or_init(Instant::now);
    let store = Arc::new(Mutex::new(load_store()));
    apply_font_scale(ui, &store.lock().unwrap().settings.text_scale);
    let logs: LogBuffer = Arc::new(Mutex::new(LogState::default()));
    let pings: PingState = Arc::new(Mutex::new(HashMap::new()));
    *CURRENT_UI.lock().unwrap() = Some(ui.as_weak());
    *CURRENT_STORE.lock().unwrap() = Some(store.clone());
    *CURRENT_PINGS.lock().unwrap() = Some(pings.clone());
    start_update_check(logs.clone());
    restore_update_download(ui, logs.clone());
    report_update_result(ui, &logs);

    set_import_context(ui.as_weak(), store.clone(), pings.clone(), logs.clone());
    *ENGINE_HANDLE.lock().unwrap() = Some(engine.clone());
    let language = store.lock().unwrap().settings.language.clone();
    crate::i18n::apply_preference(ui, &language);
    seed(ui, &store, &pings);
    sync_status_language(ui);
    start_locale_watch(ui.as_weak(), store.clone());
    start_user_ip_watch(ui);
    prefetch_dns(&store, &runtime);
    // A native tunnel outlives the activity. Reset the event dedupe so the
    // backend's next status poll repaints this fresh UI as Connected instead
    // of leaving it on "Disconnected".
    #[cfg(target_os = "android")]
    {
        crate::reset_native_event_state();
        crate::logcat(&format!(
            "UI attached (Bamdad {})",
            env!("CARGO_PKG_VERSION")
        ));
    }
    {
        // Window-manager close (title-bar button, Alt+F4, compositor shortcut)
        // follows the same rule as the in-app control: an idle app closes
        // immediately, a live/pending tunnel gets the confirmation dialog.
        let weak = ui.as_weak();
        ui.window().on_close_requested(move || {
            let Some(ui) = weak.upgrade() else {
                return slint::CloseRequestResponse::HideWindow;
            };
            if !ui.get_connected() && !ui.get_busy() {
                slint::quit_event_loop().ok();
                return slint::CloseRequestResponse::HideWindow;
            }
            ui.set_close_open(true);
            slint::CloseRequestResponse::KeepWindowShown
        });
    }
    setup_callbacks(
        ui,
        engine.clone(),
        runtime,
        store.clone(),
        logs.clone(),
        pings.clone(),
    );
    start_bridge(
        ui.as_weak(),
        engine.clone(),
        events,
        logs.clone(),
        store.clone(),
    );
    schedule_subscription_refresh(ui, &store, &pings, &logs);
    if KILL_SWITCH.load(Ordering::SeqCst) {
        crate::start_kill_switch();
    }

    if let Ok(path) = std::env::var("BAMDAD_E2E_STATUS") {
        let weak = ui.as_weak();
        let pings_status = pings.clone();
        std::thread::spawn(move || loop {
            std::thread::sleep(Duration::from_millis(250));
            let weak = weak.clone();
            let path = path.clone();
            let pings_status = pings_status.clone();
            let sent = slint::invoke_from_event_loop(move || {
                if let Some(ui) = weak.upgrade() {
                    let mut text = format!(
                        "connected={}\nstatus={}\ndown={}\nup={}\n",
                        ui.get_connected(),
                        ui.get_status_text(),
                        ui.get_total_down_text(),
                        ui.get_total_up_text()
                    );
                    let logs = ui.get_logs();
                    let count = logs.row_count();
                    for index in count.saturating_sub(200)..count {
                        if let Some(line) = logs.row_data(index) {
                            text.push_str(&format!("log={line}\n"));
                        }
                    }
                    if let Ok(map) = pings_status.lock() {
                        let mut entries: Vec<(&String, &(String, i32))> = map.iter().collect();
                        entries.sort_by_key(|(id, _)| *id);
                        for (id, (value, state)) in entries {
                            text.push_str(&format!("ping={id}={value}:{state}\n"));
                        }
                    }
                    let _ = std::fs::write(&path, text);
                }
            });
            if sent.is_err() {
                break;
            }
        });
    }

    // Headless visual-test hooks (used by caged Wayland previews).
    if std::env::var("BAMDAD_PREVIEW_MOBILE").is_ok() {
        ui.set_mobile(true);
    }
    if let Ok(page) = std::env::var("BAMDAD_PREVIEW_PAGE") {
        if let Ok(page) = page.parse::<i32>() {
            ui.set_page(page);
        }
    }
    if std::env::var("BAMDAD_PREVIEW_SEED_LOGS").is_ok() {
        push_log(&ui, &logs, "preview: connection event".to_string());
        push_log(&ui, &logs, "preview: tunnel traffic started".to_string());
    }
    if let Ok(apps) = std::env::var("BAMDAD_PREVIEW_SPLIT_APPS") {
        split_apps_selected(apps, String::new());
    }
    if let Ok(id) = std::env::var("BAMDAD_PREVIEW_EXPAND") {
        GROUP_STATE.with(|state| {
            let mut state = state.borrow_mut();
            for part in id.split(',') {
                let part = part.trim();
                if !part.is_empty() {
                    state.insert(part.to_string(), true);
                }
            }
        });
    }
    if let Ok(id) = std::env::var("BAMDAD_PREVIEW_SELECT") {
        let id = id.trim().to_string();
        let mut guard = store.lock().unwrap();
        let name = guard.profile_by_id(&id).map(|profile| profile.name.clone());
        if let Some(name) = name {
            guard.selected_id = Some(id);
            guard.selected = Some(name);
            publish_groups(&ui, &guard, &pings);
        }
    }
    if let Ok(id) = std::env::var("BAMDAD_PREVIEW_CONFIG_MENU") {
        let profile = store.lock().unwrap().profile_by_id(id.trim()).cloned();
        if let Some(profile) = profile {
            ui.set_config_menu_id(profile.id.clone().into());
            ui.set_config_menu_name(profile.name.clone().into());
            ui.set_config_menu_credentials(profile.transport == bamdad_core::Transport::OpenVpn);
            ui.set_config_menu_x(220.0);
            ui.set_config_menu_y(180.0);
            ui.set_config_menu_open(true);
        }
    }
    if let Ok(id) = std::env::var("BAMDAD_PREVIEW_EDIT_CONFIG") {
        let profile = store.lock().unwrap().profile_by_id(id.trim()).cloned();
        if let Some(profile) = profile {
            let text = profile_config_text(&profile);
            ui.set_highlight_lines(highlight_model(&text));
            ui.set_edit_config_id(profile.id.clone().into());
            ui.set_edit_config_name(profile.name.clone().into());
            ui.set_edit_config_text(text.into());
            ui.set_edit_config_open(true);
        }
    }
    if let Ok(state) = std::env::var("BAMDAD_PREVIEW_SUBSCRIPTION") {
        let id = config::new_id();
        let mut profile = subscription_placeholder(&id, "example.com", "https://example.com/sub");
        if state == "failed" {
            profile.name = "Subscription failed".to_string();
            profile.subscription_state = Some("failed:could not reach the server".to_string());
        }
        let profile_id = profile.id.clone();
        let mut guard = store.lock().unwrap();
        guard.profiles.push(profile);
        guard.group_order.insert(id.clone(), vec![profile_id]);
        GROUP_STATE.with(|groups| {
            groups.borrow_mut().insert(id.clone(), true);
        });
        publish_groups(&ui, &guard, &pings);
    }
    if let Ok(toast) = std::env::var("BAMDAD_PREVIEW_TOAST") {
        let (tone, text) = toast.split_once(':').unwrap_or(("success", toast.as_str()));
        let tone = if tone == "error" { 3 } else { 2 };
        ui.set_toast_text(text.into());
        ui.set_toast_tone(tone);
        ui.set_toast_progress(1.0);
        ui.set_toast_open(true);
    }
    if let Ok(kind) = std::env::var("BAMDAD_PREVIEW_WARNING") {
        if kind == "backup" {
            open_warning_with(
                &ui,
                PendingWarning::BackupExport,
                "Export backup?",
                "The backup includes subscription URLs, server credentials and all preferences in plain text. Store it somewhere safe.".to_string(),
                "Export backup",
                false,
            );
        } else {
            open_warning(
                &ui,
                PendingWarning::RawLogs,
                "Share raw logs?",
                "This log contains sensitive information about your connections and subscriptions since about 5 minutes ago. Anyone with the file can read provider URLs, server addresses, and errors. Share the raw log?".to_string(),
                "Share raw log",
            );
        }
    }
    if let Ok(open) = std::env::var("BAMDAD_PREVIEW_OPEN") {
        match open.as_str() {
            "menu" => ui.set_menu_open(true),
            "manual" => ui.set_manual_open(true),
            "import" | "url" => ui.set_import_open(true),
            "subscription" => ui.set_subscription_open(true),
            _ => {}
        }
    }
    if let Ok(state) = std::env::var("BAMDAD_PREVIEW_UPDATE_STATE") {
        if let Ok(state) = state.trim().parse::<i32>() {
            ui.set_update_available(true);
            ui.set_update_version("2.3.0".into());
            ui.set_update_url("https://github.com/mehrnet/bamdad/releases/tag/v2.3.0".into());
            ui.set_update_download_state(state);
            let mut progress = if state == 0 {
                0.0
            } else if state == 4 {
                1.0
            } else {
                0.4
            };
            if let Ok(value) = std::env::var("BAMDAD_PREVIEW_UPDATE_PROGRESS") {
                if let Ok(value) = value.trim().parse::<f32>() {
                    progress = value.clamp(0.0, 1.0);
                }
            }
            ui.set_update_download_progress(progress);
            ui.set_update_download_text(
                match state {
                    1 if progress <= 0.0 => "Starting download…",
                    1 => "32.0 MB / 80.0 MB · 40%",
                    2 if progress <= 0.0 => "Paused",
                    2 => "Paused · 32.0 MB / 80.0 MB · 40%",
                    3 => "Verifying update…",
                    4 => "Ready to install",
                    5 => "Connection dropped. Retry or cancel.",
                    _ => "",
                }
                .into(),
            );
        }
    }
    if let Ok(scale) = std::env::var("BAMDAD_PREVIEW_FONT_SCALE") {
        if let Ok(scale) = scale.trim().parse::<f32>() {
            ui.set_font_scale(scale.clamp(0.85, 1.5));
        }
    }
    if let Ok(offset) = std::env::var("BAMDAD_PREVIEW_SETTINGS_SCROLL") {
        if let Ok(offset) = offset.trim().parse::<f32>() {
            // The settings layout has not been measured yet; setting content-y
            // here would be clamped to zero.
            let weak = ui.as_weak();
            let timer = slint::Timer::default();
            timer.start(
                slint::TimerMode::SingleShot,
                Duration::from_millis(400),
                move || {
                    if let Some(ui) = weak.upgrade() {
                        ui.set_settings_scroll_y(offset);
                    }
                },
            );
            std::mem::forget(timer);
        }
    }
    if std::env::var("BAMDAD_PREVIEW_LOGS").is_ok() {
        ui.set_logs_full(true);
    }
    if std::env::var("BAMDAD_PREVIEW_LICENSES").is_ok() {
        ui.set_licenses_open(true);
    }
    if std::env::var("BAMDAD_PREVIEW_PING").is_ok() {
        ui.invoke_ping_all();
    }
    if std::env::var("BAMDAD_E2E_PING_AFTER_CONNECT").is_ok() {
        let weak = ui.as_weak();
        let done = Arc::new(AtomicBool::new(false));
        std::thread::spawn(move || loop {
            std::thread::sleep(Duration::from_millis(250));
            let weak = weak.clone();
            let done_inner = done.clone();
            let sent = slint::invoke_from_event_loop(move || {
                if let Some(ui) = weak.upgrade() {
                    let tunnel_ready =
                        cfg!(target_os = "android") || paths::run_dir().join("tun.state").is_file();
                    if ui.get_connected() && tunnel_ready {
                        ui.invoke_ping_all();
                        done_inner.store(true, Ordering::SeqCst);
                    }
                } else {
                    done_inner.store(true, Ordering::SeqCst);
                }
            });
            if sent.is_err() || done.load(Ordering::SeqCst) {
                break;
            }
        });
    }
    if std::env::var("BAMDAD_PREVIEW_CONNECT").is_ok() {
        let weak = ui.as_weak();
        let timer = slint::Timer::default();
        timer.start(
            slint::TimerMode::SingleShot,
            Duration::from_millis(350),
            move || {
                if let Some(ui) = weak.upgrade() {
                    ui.invoke_toggle_connect();
                }
            },
        );
        std::mem::forget(timer);
    }
    if std::env::var("BAMDAD_PREVIEW_SHEET").is_ok() {
        ui.set_inspector_sheet(true);
    }
    if std::env::var("BAMDAD_PREVIEW_CLOSE").is_ok() {
        ui.set_close_open(true);
    }
    if std::env::var("BAMDAD_PREVIEW_GITHUB").is_ok() {
        ui.set_github_open(true);
    }
    if std::env::var("BAMDAD_PREVIEW_RENAME").is_ok() {
        ui.set_rename_target("config:preview-ss".into());
        ui.set_rename_title("Rename profile".into());
        ui.set_rename_name("lab-ss · Germany · Frankfurt".into());
        ui.set_rename_open(true);
    }
    if std::env::var("BAMDAD_PREVIEW_HOP").is_ok() {
        ui.set_hop_dialog_role(1);
        ui.set_hop_dialog_open(true);
    }
    if std::env::var("BAMDAD_PREVIEW_EDITOR").is_ok() {
        let core = "Xray";
        let protocol = "vless";
        let body =
            "{\n  \"outbounds\": [\n    { \"protocol\": \"vless\", \"settings\": {} }\n  ]\n";
        ui.set_edit_config_name("lab-ss · Germany · Frankfurt".into());
        ui.set_edit_config_core(core.into());
        ui.set_edit_config_protocol(protocol.into());
        ui.set_edit_config_text(body.into());
        apply_editor_preview(&ui, body, core, protocol);
        ui.set_edit_config_open(true);
    }
    if let Ok(tunnel) = std::env::var("BAMDAD_PREVIEW_TUNNEL") {
        ui.set_connected(true);
        ui.set_busy(false);
        set_status(&ui, "Connected");
        ui.set_tunnel_ip(tunnel.into());
        set_network_text(&ui, "203.0.113.7", "");
        ui.set_total_down_text("11.0 MB".into());
        ui.set_total_up_text("1.5 MB".into());
        ui.set_sparkline_down_path(
            "M 0 30 L 30 28 L 60 30 L 90 22 L 120 25 L 150 16 L 180 24 L 210 12 L 240 20 L 270 8 L 300 14"
                .into(),
        );
        ui.set_sparkline_up_path(
            "M 0 34 L 30 32 L 60 33 L 90 30 L 120 31 L 150 27 L 180 30 L 210 25 L 240 28 L 270 22 L 300 26"
                .into(),
        );
        ui.set_sparkline_down_fill(
            "M 0 40 L 0 30 L 30 28 L 60 30 L 90 22 L 120 25 L 150 16 L 180 24 L 210 12 L 240 20 L 270 8 L 300 14 L 300 40 Z"
                .into(),
        );
        ui.set_sparkline_up_fill(
            "M 0 40 L 0 34 L 30 32 L 60 33 L 90 30 L 120 31 L 150 27 L 180 30 L 210 25 L 240 28 L 270 22 L 300 26 L 300 40 Z"
                .into(),
        );
    }
    if let Ok(code) = std::env::var("BAMDAD_PREVIEW_COUNTRY") {
        set_outbound_location(ui, Some(&code));
    }
    if let Ok(group) = std::env::var("BAMDAD_PREVIEW_UPDATING") {
        group_updates().lock().unwrap().insert(
            group.trim().to_string(),
            GroupUpdateState {
                state: 1,
                message: "Updating…".to_string(),
                generation: 0,
            },
        );
        let guard = store.lock().unwrap();
        publish_groups(&ui, &guard, &pings);
    }
    if std::env::var("BAMDAD_PREVIEW_CONNECTING").is_ok() {
        ui.set_connected(false);
        ui.set_busy(true);
        set_status(&ui, "Connecting…");
        ui.set_total_down_text("0 B".into());
        ui.set_total_up_text("0 B".into());
    }
    if let Ok(id) = std::env::var("BAMDAD_PREVIEW_QR") {
        let profile = store.lock().unwrap().profile_by_id(id.trim()).cloned();
        if let Some(profile) = profile {
            if let Some(image) = qr_image(&profile_config_text(&profile)) {
                ui.set_qr_name(profile.name.clone().into());
                ui.set_qr_id(profile.id.clone().into());
                ui.set_qr_image(image);
                ui.set_qr_open(true);
            }
        }
    }
}

/// Shared state that survives activity destruction on Android.
#[derive(Clone)]
pub(crate) struct SessionSnapshot {
    pub state: EngineState,
    pub total_up: u64,
    pub total_down: u64,
    /// Android proxy mode: VpnService + forwarder reported ready. Kept in the
    /// snapshot so an activity recreated after readiness still attaches green.
    pub data_path_ready: bool,
    /// Session that produced this snapshot, so a resumed/new UI never applies
    /// a stale state from an earlier attempt.
    pub session: u64,
}

impl Default for SessionSnapshot {
    fn default() -> Self {
        Self {
            state: EngineState::Stopped,
            total_up: 0,
            total_down: 0,
            data_path_ready: false,
            session: 0,
        }
    }
}

fn queue_pending_ui_event(event: EngineEvent) {
    if let Ok(mut pending) = PENDING_UI_EVENTS.lock() {
        // Bound memory if the event loop is parked for a long time. State
        // transitions, readiness and errors are tiny; log/traffic spam is
        // coalesced with the ordinary bounded buffers.
        if pending.len() >= 2048 {
            pending.pop_front();
        }
        pending.push_back(event);
    }
}

fn current_logs_buffer() -> Option<LogBuffer> {
    IMPORT_CONTEXT
        .lock()
        .ok()
        .and_then(|guard| guard.as_ref().map(|context| context.logs.clone()))
}

fn current_store_handle() -> Option<Arc<Mutex<Store>>> {
    CURRENT_STORE.lock().ok().and_then(|slot| slot.clone())
}

fn current_engine_handle() -> Option<EngineHandle> {
    ENGINE_HANDLE.lock().ok().and_then(|slot| slot.clone())
}

/// Reconcile the visible connection bar with the authoritative Android session
/// snapshot. Running is persisted by the relay even if the Slint event loop was
/// paused/dropped the callback while the tunnel finished establishing.
fn resync_attached_ui(ui: &AppWindow) {
    let Some(snapshot) = ACTIVE_SNAPSHOT.lock().ok().and_then(|slot| slot.clone()) else {
        return;
    };
    let (state, data_path_ready, snapshot_session) = {
        let guard = snapshot.lock().unwrap();
        (guard.state.clone(), guard.data_path_ready, guard.session)
    };
    let current = session();
    if current == 0 || snapshot_session != current {
        return;
    }
    if !matches!(state, EngineState::Running) {
        return;
    }
    let Some(store) = current_store_handle() else {
        return;
    };
    let Some(engine) = current_engine_handle() else {
        return;
    };
    let Some(logs) = current_logs_buffer() else {
        return;
    };
    if NATIVE_TUNNEL_ACTIVE.load(Ordering::SeqCst) {
        if ui.get_connected() {
            if ui.get_busy() {
                clear_busy_after_click_floor(ui);
            }
            return;
        }
        if let Ok(mut machine) = connection_machine().lock() {
            machine.set_session(current);
        }
        let newly_connected = record_connection_transition(
            ui,
            &logs,
            ConnectionPhase::Connected,
            "ui_resync_running",
            "",
        );
        if newly_connected && RECONNECT.on_connected() {
            push_log(ui, &logs, "reconnected".to_string());
        }
        if newly_connected {
            spawn_stable_budget_reset(ui);
        }
        ui.set_connected(true);
        set_status(ui, "Connected");
        if newly_connected {
            set_traffic_totals(ui, 0, 0);
            start_spark_animation(ui.as_weak());
        }
        clear_busy_after_click_floor(ui);
        NATIVE_CONNECTED_SESSION.store(current, Ordering::SeqCst);
        refresh_native_exit_ips(ui);
        #[cfg(target_os = "android")]
        spawn_native_health_check(ui, &store, &engine, &logs, current);
        return;
    }
    if ui.get_connected() {
        if ui.get_busy() {
            clear_busy_after_click_floor(ui);
        }
        return;
    }
    if PROXY_VERIFIED_SESSION.load(Ordering::SeqCst) == current {
        if data_path_ready || PROXY_READY_SESSION.load(Ordering::SeqCst) == current {
            mark_proxy_connected(ui, &store, &engine, &logs, current);
        } else if PROXY_HANDOFF_SESSION.load(Ordering::SeqCst) != current {
            let port = VPN_SOCKS_PORT.load(Ordering::Relaxed);
            spawn_proxy_post_connect(ui, &store, &engine, &logs, port, current, None);
        }
        return;
    }
    if PROXY_VERIFY_SESSION.load(Ordering::SeqCst) != current
        && !matches!(
            connection_phase(),
            ConnectionPhase::Disconnected | ConnectionPhase::Failed
        )
    {
        spawn_proxy_verification(ui, &store, &engine, &logs);
    }
}

#[cfg(target_os = "android")]
pub(crate) fn android_ui_resumed() {
    crate::reset_native_event_state();
    let weak = CURRENT_UI.lock().ok().and_then(|slot| slot.clone());
    let Some(weak) = weak else { return };
    let _ = slint::invoke_from_event_loop(move || {
        let Some(ui) = weak.upgrade() else { return };
        let pending: Vec<EngineEvent> = PENDING_UI_EVENTS
            .lock()
            .map(|mut queue| queue.drain(..).collect())
            .unwrap_or_default();
        if !pending.is_empty() {
            if let (Some(engine), Some(store), Some(logs)) = (
                current_engine_handle(),
                current_store_handle(),
                current_logs_buffer(),
            ) {
                for event in pending {
                    apply_event(&ui, &engine, &logs, &store, event);
                }
            }
        }
        resync_attached_ui(&ui);
        if logs_view_visible(&ui) {
            if let Some(logs) = current_logs_buffer() {
                publish_logs(&ui, &logs);
            }
        }
    });
}

/// Attach a (new) UI to an already running Android engine session.
pub(crate) fn init_attached(
    ui: &AppWindow,
    engine: EngineHandle,
    runtime: tokio::runtime::Handle,
    logs: LogBuffer,
    snapshot: Arc<Mutex<SessionSnapshot>>,
    events: Receiver<EngineEvent>,
) {
    NETWORK_ONLINE.store(crate::network_available(), Ordering::SeqCst);
    *NATIVE_RUNTIME.lock().unwrap() = Some(runtime.clone());
    *ACTIVE_SNAPSHOT.lock().unwrap() = Some(snapshot.clone());
    let store = Arc::new(Mutex::new(load_store()));
    apply_font_scale(ui, &store.lock().unwrap().settings.text_scale);
    let pings: PingState = Arc::new(Mutex::new(HashMap::new()));
    *CURRENT_UI.lock().unwrap() = Some(ui.as_weak());
    *CURRENT_STORE.lock().unwrap() = Some(store.clone());
    *CURRENT_PINGS.lock().unwrap() = Some(pings.clone());
    start_update_check(logs.clone());
    restore_update_download(ui, logs.clone());
    report_update_result(ui, &logs);

    set_import_context(ui.as_weak(), store.clone(), pings.clone(), logs.clone());
    *ENGINE_HANDLE.lock().unwrap() = Some(engine.clone());
    let language = store.lock().unwrap().settings.language.clone();
    crate::i18n::apply_preference(ui, &language);
    seed(ui, &store, &pings);
    sync_status_language(ui);
    seed_last_user_ip(ui);
    prefetch_dns(&store, &runtime);
    {
        let mut state = logs.lock().unwrap();
        let items = state.redacted_items();
        state.published_revision = state.revision;
        drop(state);
        ui.set_logs(ModelRc::new(VecModel::from(items)));
    }
    let (
        idle,
        verify_proxy,
        attach_proxy_ready,
        attach_proxy_post_connect,
        attach_native_health,
        attach_error_cleanup,
    ) = {
        let snapshot = snapshot.lock().unwrap();
        ui.set_total_up_text(format_bytes(snapshot.total_up).into());
        ui.set_total_down_text(format_bytes(snapshot.total_down).into());
        let mut idle = false;
        let mut verify_proxy = false;
        let mut attach_proxy_ready = false;
        let mut attach_proxy_post_connect = false;
        let mut attach_native_health = false;
        let mut attach_error_cleanup = false;
        let current_session = session();
        let snapshot_matches = snapshot.session == current_session
            || (snapshot.session == 0 && current_session == 0);
        let snapshot_state = if snapshot_matches {
            snapshot.state.clone()
        } else if connection_is_starting()
            || matches!(
                connection_phase(),
                ConnectionPhase::Starting
                    | ConnectionPhase::Reconnecting
                    | ConnectionPhase::Switching
            )
        {
            EngineState::Starting
        } else {
            snapshot.state.clone()
        };
        match &snapshot_state {
            EngineState::Running => {
                if NATIVE_TUNNEL_ACTIVE.load(Ordering::SeqCst) {
                    record_connection_transition(
                        ui,
                        &logs,
                        ConnectionPhase::Connected,
                        "attached_running",
                        "",
                    );
                    RECONNECT.begin_user_attempt();
                    ui.set_connected(true);
                    ui.set_busy(false);
                    set_status(&ui, "Connected");
                    // Only a running session has a public exit to show. Seeding
                    // this unconditionally would show the previous session's exit
                    // IP and flag after a disconnect happened while the activity
                    // was gone.
                    seed_last_network(ui);
                    attach_native_health = true;
                } else if PROXY_VERIFIED_SESSION.load(Ordering::SeqCst) == current_session {
                    if snapshot.data_path_ready
                        || PROXY_READY_SESSION.load(Ordering::SeqCst) == current_session
                    {
                        attach_proxy_ready = true;
                    } else {
                        // The core is verified, but the VpnService/forwarder
                        // has not reported ready yet (for example the old
                        // Activity was destroyed while VPN consent was open).
                        // Resume the platform handoff with the new Activity.
                        attach_proxy_post_connect = true;
                        RECONNECT.mark_wanted();
                        record_connection_transition(
                            ui,
                            &logs,
                            if RECONNECT.is_active() {
                                ConnectionPhase::Reconnecting
                            } else {
                                ConnectionPhase::Connecting
                            },
                            "attached_waiting_vpn",
                            "",
                        );
                        ui.set_connected(false);
                        ui.set_busy(true);
                        set_status(
                            &ui,
                            if RECONNECT.is_active() {
                                "Reconnecting…"
                            } else {
                                "Starting VPN…"
                            },
                        );
                    }
                } else {
                    // The core reached Running, but the through-SOCKS probe has
                    // not verified the proxy for this session yet (or the
                    // activity was recreated mid-probe). Stay connecting and
                    // run verification again rather than painting Connected.
                    RECONNECT.mark_wanted();
                    record_connection_transition(
                        ui,
                        &logs,
                        if RECONNECT.is_active() {
                            ConnectionPhase::Reconnecting
                        } else {
                            ConnectionPhase::Connecting
                        },
                        "attached_verifying_proxy",
                        "",
                    );
                    clear_last_network();
                    ui.set_connected(false);
                    ui.set_busy(true);
                    set_status(
                        &ui,
                        if RECONNECT.is_active() {
                            "Reconnecting…"
                        } else {
                            "Connecting…"
                        },
                    );
                    verify_proxy = true;
                }
            }
            EngineState::Starting => {
                RECONNECT.mark_wanted();
                record_connection_transition(
                    ui,
                    &logs,
                    if RECONNECT.is_active() {
                        ConnectionPhase::Reconnecting
                    } else {
                        ConnectionPhase::Connecting
                    },
                    "attached_starting",
                    "",
                );
                clear_last_network();
                ui.set_connected(false);
                ui.set_busy(true);
                set_status(
                    &ui,
                    if RECONNECT.is_active() {
                        "Reconnecting…"
                    } else {
                        "Connecting…"
                    },
                );
            }
            EngineState::Reconnecting => {
                RECONNECT.mark_wanted();
                record_connection_transition(
                    ui,
                    &logs,
                    ConnectionPhase::Reconnecting,
                    "attached_reconnecting",
                    "",
                );
                clear_last_network();
                ui.set_connected(false);
                ui.set_busy(true);
                ui.set_tunnel_ip("".into());
                set_network_text(ui, "", "");
                set_outbound_location(ui, None);
                set_status(&ui, "Reconnecting…");
            }
            EngineState::Stopping => {
                // `stop_connection` paints the disconnected bar immediately.
                // Re-raising the busy state here made disconnect look stuck
                // while the child was being reaped.
                clear_last_network();
            }
            EngineState::Error(_) => {
                cancel_reconnect();
                record_connection_transition(
                    ui,
                    &logs,
                    ConnectionPhase::Failed,
                    "attached_error",
                    "",
                );
                clear_last_network();
                ui.set_connected(false);
                ui.set_busy(false);
                ui.set_tunnel_ip("".into());
                set_network_text(ui, "", "");
                set_outbound_location(ui, None);
                set_status(&ui, "Core error");
                idle = true;
                attach_error_cleanup = true;
            }
            EngineState::Stopped => {
                if connection_is_starting() {
                    // A new attempt is already coming up (the snapshot still
                    // says Stopped because the proxy core is between runs).
                    // Paint the transition, but never return early: the
                    // callbacks and event bridge below are what revive this
                    // UI.
                    ui.set_connected(false);
                    ui.set_busy(true);
                    RECONNECT.mark_wanted();
                    set_status(
                        &ui,
                        if connection_is_switching() {
                            "Switching…"
                        } else if RECONNECT.is_active() {
                            "Reconnecting…"
                        } else {
                            "Connecting…"
                        },
                    );
                } else {
                    cancel_reconnect();
                    record_connection_transition(
                        ui,
                        &logs,
                        ConnectionPhase::Disconnected,
                        "attached_stopped",
                        "",
                    );
                    NATIVE_TUNNEL_ACTIVE.store(false, Ordering::SeqCst);
                    clear_last_network();
                    ui.set_connected(false);
                    ui.set_busy(false);
                    set_status(&ui, "Disconnected");
                    set_network_text(ui, "", "");
                    set_outbound_location(ui, None);
                    idle = true;
                }
            }
        }
        (
            idle,
            verify_proxy,
            attach_proxy_ready,
            attach_proxy_post_connect,
            attach_native_health,
            attach_error_cleanup,
        )
    };
    if verify_proxy {
        spawn_proxy_verification(ui, &store, &engine, &logs);
    }
    if attach_proxy_ready {
        mark_proxy_connected(ui, &store, &engine, &logs, session());
    }
    if attach_proxy_post_connect {
        let port = VPN_SOCKS_PORT.load(Ordering::Relaxed);
        spawn_proxy_post_connect(ui, &store, &engine, &logs, port, session(), None);
    }
    if attach_error_cleanup {
        NATIVE_TUNNEL_ACTIVE.store(false, Ordering::SeqCst);
        ACTIVE_NATIVE_OPENVPN.store(false, Ordering::SeqCst);
        NATIVE_CONNECTED_SESSION.store(0, Ordering::SeqCst);
        ACTIVE_HTTP_PROXY_PORT.store(0, Ordering::Relaxed);
        PROXY_FAILURE.store(false, Ordering::SeqCst);
        PROXY_FORWARDER_FAILURE.store(false, Ordering::SeqCst);
        PROXY_VERIFY_SESSION.store(0, Ordering::SeqCst);
        PROXY_VERIFIED_SESSION.store(0, Ordering::SeqCst);
        PROXY_READY_SESSION.store(0, Ordering::SeqCst);
        PROXY_HANDOFF_SESSION.store(0, Ordering::SeqCst);
        crate::stop_native_tunnel();
        crate::stop_android_vpn();
        IGNORE_ENGINE_STOP_SESSION.store(session(), Ordering::SeqCst);
        engine.stop();
    }
    #[cfg(target_os = "android")]
    if attach_native_health {
        spawn_native_health_check(ui, &store, &engine, &logs, session());
    }
    #[cfg(not(target_os = "android"))]
    let _ = attach_native_health;
    if idle {
        refresh_user_ip_async(ui.as_weak());
    }
    if idle && KILL_SWITCH.load(Ordering::SeqCst) {
        // No tunnel owns the VPN slot; hold it with the blackhole so apps
        // cannot fall back to the physical network.
        #[cfg(target_os = "android")]
        reset_kill_switch_retry();
        crate::start_kill_switch();
    }

    setup_callbacks(
        ui,
        engine.clone(),
        runtime,
        store.clone(),
        logs.clone(),
        pings.clone(),
    );
    start_bridge(ui.as_weak(), engine, events, logs.clone(), store.clone());
    #[cfg(target_os = "android")]
    crate::logcat(&format!(
        "UI attached (Bamdad {})",
        env!("CARGO_PKG_VERSION")
    ));
    if let Some(text) = take_pending_backup_import() {
        log_backup_event("backup import: applying queued picker result");
        request_backup_import(ui, &store, &pings, &logs, text);
    }
}

fn set_last_network(ipv4: Option<&str>, ipv6: Option<&str>, country: Option<&str>) {
    *LAST_IPV4.lock().unwrap() = ipv4.unwrap_or("").to_string();
    *LAST_IPV6.lock().unwrap() = ipv6.unwrap_or("").to_string();
    *LAST_COUNTRY.lock().unwrap() = country.unwrap_or("").to_string();
}

fn clear_last_network() {
    LAST_IPV4.lock().unwrap().clear();
    LAST_IPV6.lock().unwrap().clear();
    LAST_COUNTRY.lock().unwrap().clear();
}

fn set_outbound_location(ui: &AppWindow, code: Option<&str>) {
    let flag = code.map(country_flag).unwrap_or_default();
    let (flag_x, flag_y) = flag_atlas(code);
    ui.set_country_flag(flag.clone());
    ui.set_outbound_flag(flag);
    ui.set_outbound_flag_x(flag_x);
    ui.set_outbound_flag_y(flag_y);
    ui.set_outbound_country(
        code.and_then(crate::country_names::short_name)
            .map(slint::SharedString::from)
            .unwrap_or_default(),
    );
    ui.set_outbound_country_code(code.unwrap_or_default().into());
    let (lat, lon) = code
        .and_then(crate::country_coords::capital)
        .unwrap_or((0.0, 0.0));
    ui.set_outbound_lat(lat);
    ui.set_outbound_lon(lon);
    recompute_route(ui);
}

fn set_user_location(ui: &AppWindow, code: Option<&str>) {
    let (flag_x, flag_y) = flag_atlas(code);
    ui.set_user_flag(code.map(country_flag).unwrap_or_default());
    ui.set_user_flag_x(flag_x);
    ui.set_user_flag_y(flag_y);
    ui.set_user_country_code(code.unwrap_or_default().into());
    ui.set_user_country(
        code.and_then(crate::country_names::short_name)
            .map(slint::SharedString::from)
            .unwrap_or_default(),
    );
    let (lat, lon) = code
        .and_then(crate::country_coords::capital)
        .unwrap_or((0.0, 0.0));
    ui.set_user_lat(lat);
    ui.set_user_lon(lon);
    recompute_route(ui);
}

fn route_key_point((lat, lon): (f32, f32)) -> (i32, i32) {
    ((lat * 100.0).round() as i32, (lon * 100.0).round() as i32)
}

fn route_layer_data(layer: &crate::globe::RouteLayer) -> crate::RouteLayerData {
    crate::RouteLayerData {
        ocean: layer.ocean.as_str().into(),
        land: layer.land.as_str().into(),
        coast: layer.coast.as_str().into(),
        grid: layer.grid.as_str().into(),
        route: layer.route.as_str().into(),
        vb_x: layer.view.x,
        vb_y: layer.view.y,
        vb_width: layer.view.width,
        vb_height: layer.view.height,
        user_x: layer.user.0,
        user_y: layer.user.1,
        endpoint_x: layer.endpoint.0,
        endpoint_y: layer.endpoint.1,
        outbound_x: layer.outbound.map(|point| point.0).unwrap_or(0.5),
        outbound_y: layer.outbound.map(|point| point.1).unwrap_or(0.5),
    }
}

fn apply_route_layers(ui: &AppWindow, layers: &crate::globe::RouteLayers) {
    ui.set_globe_layer(route_layer_data(&layers.globe));
    ui.set_map_layer(route_layer_data(&layers.map));
    ui.set_map_blend(if layers.map_mode { 1.0 } else { 0.0 });
}

/// Recompute the globe/map geometry from the current country coordinates.
fn recompute_route(ui: &AppWindow) {
    let connected = ui.get_connected();
    let has_user = !ui.get_user_country_code().is_empty();
    let has_endpoint = !ui.get_endpoint_country_code().is_empty();
    let has_route = connected && has_user && has_endpoint;
    let user = (ui.get_user_lat(), ui.get_user_lon());
    let endpoint = (ui.get_endpoint_lat(), ui.get_endpoint_lon());
    let endpoint_ip = ui.get_endpoint_ip();
    let outbound_ip = if ui.get_ipv4_text().is_empty() {
        ui.get_ipv6_text()
    } else {
        ui.get_ipv4_text()
    };
    let two_hop = connected
        && !endpoint_ip.is_empty()
        && !outbound_ip.is_empty()
        && endpoint_ip != outbound_ip;
    let exit_located = two_hop && !ui.get_outbound_country_code().is_empty();
    let outbound = (ui.get_outbound_lat(), ui.get_outbound_lon());

    let key = if has_route {
        let mut key = vec![route_key_point(user), route_key_point(endpoint)];
        if exit_located {
            key.push(route_key_point(outbound));
        }
        (true, key)
    } else if has_endpoint {
        (false, vec![route_key_point(endpoint)])
    } else {
        (false, Vec::new())
    };
    let changed = {
        let mut last = LAST_ROUTE_KEY.lock().unwrap();
        if *last == Some(key.clone()) {
            false
        } else {
            *last = Some(key);
            true
        }
    };
    if changed {
        let layers = if has_route {
            crate::globe::route_layers(user, endpoint, exit_located.then_some(outbound))
        } else if has_endpoint {
            crate::globe::route_layers(endpoint, endpoint, None)
        } else {
            crate::globe::idle_layers()
        };
        apply_route_layers(ui, &layers);
        ui.set_route_generation(ui.get_route_generation() + 1);
    }
    ui.set_route_two_hop(two_hop);
    ui.set_exit_located(exit_located);
    ui.set_route_visible(has_route);
    ui.set_user_visible(has_route);
    ui.set_endpoint_visible(has_endpoint);
    ui.set_outbound_visible(exit_located);
}

fn endpoint_text(ip: &str, port: u16) -> String {
    if port == 0 {
        ip.to_string()
    } else {
        format!("{ip}:{port}")
    }
}

fn set_endpoint_location(
    ui: &AppWindow,
    ip: Option<std::net::IpAddr>,
    fallback: String,
    port: u16,
) {
    let code = ip.and_then(crate::country::lookup).unwrap_or_default();
    let (lat, lon) = crate::country_coords::capital(code).unwrap_or((0.0, 0.0));
    ui.set_endpoint_resolving(false);
    let (flag_x, flag_y) = flag_atlas((!code.is_empty()).then_some(code));
    ui.set_endpoint_flag(country_flag(code));
    ui.set_endpoint_flag_x(flag_x);
    ui.set_endpoint_flag_y(flag_y);
    let (endpoint_v4, endpoint_v6) = match ip {
        Some(std::net::IpAddr::V4(v4)) => (v4.to_string(), String::new()),
        Some(std::net::IpAddr::V6(v6)) => (String::new(), v6.to_string()),
        None => (String::new(), String::new()),
    };
    ui.set_endpoint_ip(ip.map(|ip| ip.to_string()).unwrap_or_default().into());
    ui.set_endpoint_ipv4(endpoint_v4.clone().into());
    ui.set_endpoint_ipv6(endpoint_v6.clone().into());
    let masked = ip.map(|ip| match ip {
        std::net::IpAddr::V4(v4) => mask_ipv4(&v4.to_string()),
        std::net::IpAddr::V6(v6) => mask_ipv6(&v6.to_string()),
    });
    ui.set_endpoint_mask(masked.unwrap_or_default().into());
    ui.set_resolved_endpoint(
        ip.map(|ip| endpoint_text(&ip.to_string(), port))
            .unwrap_or(fallback)
            .into(),
    );
    ui.set_endpoint_country(
        crate::country_names::short_name(code)
            .map(slint::SharedString::from)
            .unwrap_or_default(),
    );
    ui.set_endpoint_country_code(code.into());
    ui.set_endpoint_lat(lat);
    ui.set_endpoint_lon(lon);
    recompute_route(ui);
}

const DOH_ENDPOINTS: [&str; 2] = ["https://1.1.1.1/dns-query", "https://dns.google/resolve"];

fn parse_doh_answer(value: &serde_json::Value, record_type: u64) -> Option<std::net::IpAddr> {
    value
        .get("Answer")
        .and_then(serde_json::Value::as_array)?
        .iter()
        .filter(|answer| {
            answer.get("type").and_then(serde_json::Value::as_u64) == Some(record_type)
        })
        .find_map(|answer| {
            answer
                .get("data")
                .and_then(serde_json::Value::as_str)
                .and_then(|data| data.parse().ok())
        })
}

fn doh_lookup(
    host: &str,
    endpoint: &str,
    record_type: u64,
    socks_port: Option<u16>,
) -> Option<std::net::IpAddr> {
    let mut url = url::Url::parse(endpoint).ok()?;
    let kind = if record_type == 28 { "AAAA" } else { "A" };
    url.query_pairs_mut()
        .append_pair("name", host)
        .append_pair("type", kind);
    let mut builder =
        bamdad_core::http::agent_builder().timeout_global(Some(Duration::from_secs(4)));
    if let Some(port) = socks_port {
        let proxy = ureq::Proxy::new(&format!("socks5h://127.0.0.1:{port}")).ok()?;
        builder = builder.proxy(Some(proxy));
    }
    let agent = builder.build().new_agent();
    let mut response = agent
        .get(url.as_str())
        .header("Accept", "application/dns-json")
        .call()
        .ok()?;
    let body = response.body_mut().read_to_string().ok()?;
    let value: serde_json::Value = serde_json::from_str(&body).ok()?;
    parse_doh_answer(&value, record_type)
}

fn endpoint_dns_cache_key(host: &str) -> String {
    host.trim().trim_end_matches('.').to_ascii_lowercase()
}

fn endpoint_dns_cache_path() -> std::path::PathBuf {
    paths::data_dir().join("dns-cache.json")
}

fn now_unix_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0)
}

fn endpoint_dns_entry_fresh(entry: &EndpointDnsEntry, now: u64, ttl_secs: u32) -> bool {
    ttl_secs > 0
        && now
            .checked_sub(entry.resolved_at)
            .is_some_and(|age| age <= u64::from(ttl_secs))
}

fn parse_cached_addresses(entry: &EndpointDnsEntry) -> Vec<IpAddr> {
    let mut addresses = Vec::new();
    let mut seen = HashSet::new();
    for address in &entry.addresses {
        if let Ok(ip) = address.parse::<IpAddr>() {
            if seen.insert(ip) {
                addresses.push(ip);
            }
        }
    }
    addresses
}

fn load_endpoint_dns_state() -> EndpointDnsState {
    let Ok(text) = std::fs::read_to_string(endpoint_dns_cache_path()) else {
        return EndpointDnsState::default();
    };
    let Ok(file) = serde_json::from_str::<EndpointDnsFile>(&text) else {
        return EndpointDnsState::default();
    };
    if file.version != DNS_CACHE_VERSION {
        return EndpointDnsState::default();
    }
    let mut entries = BTreeMap::new();
    for (key, entry) in file.entries {
        let canonical = endpoint_dns_cache_key(&entry.host);
        if key == canonical && !entry.addresses.is_empty() {
            entries.insert(canonical, entry);
        }
    }
    EndpointDnsState { entries }
}

fn with_endpoint_dns_state<T>(f: impl FnOnce(&mut EndpointDnsState) -> T) -> T {
    let mut guard = ENDPOINT_DNS_STATE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if guard.is_none() {
        *guard = Some(load_endpoint_dns_state());
    }
    f(guard.as_mut().unwrap())
}

fn persist_endpoint_dns_state(entries: &BTreeMap<String, EndpointDnsEntry>) {
    let file = EndpointDnsFile {
        version: DNS_CACHE_VERSION,
        entries: entries.clone(),
    };
    let Ok(text) = serde_json::to_string(&file) else {
        return;
    };
    let path = endpoint_dns_cache_path();
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let temp = path.with_file_name(format!(".dns-cache-{}.tmp", std::process::id()));
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let written = (|| -> std::io::Result<()> {
        use std::io::Write as _;
        let mut file = options.open(&temp)?;
        let _ = paths::restrict_private_file(&temp);
        file.write_all(text.as_bytes())?;
        file.sync_all()
    })();
    if written.is_ok() {
        if std::fs::rename(&temp, &path).is_ok() {
            let _ = paths::restrict_private_file(&path);
        } else {
            let _ = std::fs::remove_file(&temp);
        }
    } else {
        let _ = std::fs::remove_file(&temp);
    }
}

fn sync_dns_cache_settings(settings: &config::AppSettings) {
    DNS_CACHE_ENABLED.store(settings.dns_cache_enabled, Ordering::SeqCst);
    DNS_CACHE_TTL_SECS.store(settings.dns_cache_ttl_secs, Ordering::SeqCst);
}

fn endpoint_dns_cache_epoch() -> u64 {
    ENDPOINT_DNS_CACHE_EPOCH.load(Ordering::SeqCst)
}

fn cached_endpoint_addresses(host: &str) -> Option<Vec<IpAddr>> {
    if !DNS_CACHE_ENABLED.load(Ordering::SeqCst) {
        return None;
    }
    let ttl = DNS_CACHE_TTL_SECS.load(Ordering::SeqCst);
    if ttl == 0 {
        return None;
    }
    let key = endpoint_dns_cache_key(host);
    let now = now_unix_secs();
    with_endpoint_dns_state(|state| {
        let entry = state.entries.get(&key)?;
        if !endpoint_dns_entry_fresh(entry, now, ttl) {
            return None;
        }
        let addresses = parse_cached_addresses(entry);
        if addresses.is_empty() {
            None
        } else {
            Some(addresses)
        }
    })
}

fn store_endpoint_addresses(host: &str, port: u16, addresses: &[IpAddr], expected_epoch: u64) {
    if addresses.is_empty()
        || expected_epoch != endpoint_dns_cache_epoch()
        || !DNS_CACHE_ENABLED.load(Ordering::SeqCst)
    {
        return;
    }
    let ttl = DNS_CACHE_TTL_SECS.load(Ordering::SeqCst);
    if ttl == 0 {
        return;
    }
    let key = endpoint_dns_cache_key(host);
    let mut encoded: Vec<String> = addresses.iter().map(ToString::to_string).collect();
    encoded.sort();
    encoded.dedup();
    let now = now_unix_secs();
    let snapshot = with_endpoint_dns_state(|state| {
        if let Some(existing) = state.entries.get(&key) {
            if existing.port == port
                && existing.addresses == encoded
                && endpoint_dns_entry_fresh(existing, now, ttl)
            {
                return None;
            }
        }
        state.entries.insert(
            key.clone(),
            EndpointDnsEntry {
                host: key,
                port,
                addresses: encoded,
                resolved_at: now,
            },
        );
        state
            .entries
            .retain(|_, entry| endpoint_dns_entry_fresh(entry, now, ttl));
        while state.entries.len() > MAX_ENDPOINT_DNS_ENTRIES {
            let oldest = state
                .entries
                .iter()
                .min_by_key(|(_, entry)| entry.resolved_at)
                .map(|(key, _)| key.clone());
            let Some(oldest) = oldest else {
                break;
            };
            state.entries.remove(&oldest);
        }
        Some(state.entries.clone())
    });
    if let Some(entries) = snapshot {
        persist_endpoint_dns_state(&entries);
    }
}

/// Drops the in-memory and persisted endpoint DNS cache. In-flight resolvers
/// captured the previous epoch and will not repopulate it.
fn clear_endpoint_dns_cache() -> usize {
    ENDPOINT_DNS_CACHE_EPOCH.fetch_add(1, Ordering::SeqCst);
    let removed = with_endpoint_dns_state(|state| {
        let count = state.entries.len();
        state.entries.clear();
        count
    });
    let _ = std::fs::remove_file(endpoint_dns_cache_path());
    removed
}

fn preferred_endpoint_ip(addresses: &[IpAddr]) -> Option<IpAddr> {
    addresses
        .iter()
        .copied()
        .find(IpAddr::is_ipv4)
        .or_else(|| addresses.first().copied())
}

fn resolve_endpoint_addresses(
    host: &str,
    port: u16,
    socks_port: Option<u16>,
    fallback_doh: bool,
) -> Vec<IpAddr> {
    if let Ok(ip) = host.parse::<IpAddr>() {
        return vec![ip];
    }
    let mut addresses = Vec::new();
    let mut seen = HashSet::new();
    if let Ok(resolved) = (host, port.max(1)).to_socket_addrs() {
        for address in resolved {
            if seen.insert(address.ip()) {
                addresses.push(address.ip());
            }
        }
    }
    if addresses.is_empty() && fallback_doh {
        let mut attempts = Vec::new();
        if let Some(port) = socks_port {
            attempts.push(Some(port));
        }
        attempts.push(None);
        'attempts: for socks in attempts {
            for endpoint in DOH_ENDPOINTS {
                for record_type in [1, 28] {
                    if let Some(ip) = doh_lookup(host, endpoint, record_type, socks) {
                        if seen.insert(ip) {
                            addresses.push(ip);
                        }
                    }
                }
                if !addresses.is_empty() {
                    break 'attempts;
                }
            }
        }
    }
    addresses
}

/// Resolve an endpoint host, preferring IPv4 and falling back to DNS-over-HTTPS
/// when the system resolver is filtered or unreachable.
fn resolve_endpoint_host(
    host: &str,
    port: u16,
    socks_port: Option<u16>,
) -> Option<std::net::IpAddr> {
    preferred_endpoint_ip(&resolve_endpoint_addresses(host, port, socks_port, true))
}

fn resolve_endpoint_async(ui: &AppWindow, profile: &config::Profile) {
    let (address, port) = if !profile.address.trim().is_empty() && profile.port != 0 {
        (profile.address.trim().to_string(), profile.port)
    } else if let Some((address, port)) = profile.probe_endpoint() {
        (address, port)
    } else {
        (String::new(), profile.port)
    };
    let fallback = if address.is_empty() {
        profile.endpoint()
    } else {
        endpoint_text(&address, port)
    };
    if address.is_empty() || address.eq_ignore_ascii_case("custom config") {
        ui.set_endpoint_resolving(false);
        set_endpoint_location(ui, None, fallback, port);
        return;
    }
    if let Ok(ip) = address.parse::<std::net::IpAddr>() {
        ui.set_endpoint_resolving(false);
        set_endpoint_location(ui, Some(ip), fallback, port);
        return;
    }
    if let Some(cached) = cached_endpoint_addresses(&address) {
        if let Some(ip) = preferred_endpoint_ip(&cached) {
            ui.set_endpoint_resolving(false);
            set_endpoint_location(ui, Some(ip), fallback, port);
            return;
        }
    }
    ui.set_endpoint_resolving(true);
    let weak = ui.as_weak();
    let profile_id = profile.id.clone();
    let socks_port = ui
        .get_connected()
        .then(|| VPN_SOCKS_PORT.load(Ordering::Relaxed));
    std::thread::spawn(move || {
        let epoch = endpoint_dns_cache_epoch();
        let addresses = resolve_endpoint_addresses(&address, port, socks_port, true);
        let ip = preferred_endpoint_ip(&addresses);
        if !addresses.is_empty() {
            store_endpoint_addresses(&address, port, &addresses, epoch);
        }
        let _ = slint::invoke_from_event_loop(move || {
            let Some(ui) = weak.upgrade() else { return };
            if ui.get_selected_id().as_str() != profile_id {
                return;
            }
            ui.set_endpoint_resolving(false);
            set_endpoint_location(&ui, ip, fallback, port);
        });
    });
}

/// Pixel position of a country's cell in the bundled flag atlas, or -1 when
/// the database has no downloaded artwork for that code.
fn flag_atlas(code: Option<&str>) -> (i32, i32) {
    code.map(crate::flags::atlas_position).unwrap_or((-1, -1))
}

fn country_flag(code: &str) -> slint::SharedString {
    if code.len() != 2 || !code.is_ascii() {
        return Default::default();
    }
    let mut flag = String::new();
    for ch in code.chars() {
        let base = 0x1F1E6u32 + (ch.to_ascii_uppercase() as u32 - 'A' as u32);
        let Some(ch) = char::from_u32(base) else {
            return Default::default();
        };
        flag.push(ch);
    }
    flag.into()
}

fn seed_last_network(ui: &AppWindow) {
    let ipv4 = LAST_IPV4.lock().unwrap().clone();
    let ipv6 = LAST_IPV6.lock().unwrap().clone();
    let country = LAST_COUNTRY.lock().unwrap().clone();
    set_network_text(ui, &ipv4, &ipv6);
    set_outbound_location(
        ui,
        if country.is_empty() {
            None
        } else {
            Some(country.as_str())
        },
    );
}

fn mask_ipv4(ip: &str) -> String {
    let mut parts = ip.split('.');
    let (Some(a), Some(b), Some(c), Some(_)) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return ip.to_string();
    };
    format!("{a}.{b}.{c}.***")
}

fn mask_ipv6(ip: &str) -> String {
    if ip.is_empty() {
        return String::new();
    }
    if let Some((prefix, _)) = ip.split_once("::") {
        if prefix.is_empty() {
            return "::***".to_string();
        }
        return format!("{prefix}::***");
    }
    let visible: Vec<&str> = ip.split(':').take(3).collect();
    format!("{}:***", visible.join(":"))
}

/// Hides the last label/octet of a profile endpoint in identity views, while
/// keeping the port and enough of the host to recognize the server.
fn masked_endpoint(address: &str, port: u16) -> String {
    if address.is_empty() || port == 0 {
        return address.to_string();
    }
    let host = match address.parse::<std::net::IpAddr>() {
        Ok(std::net::IpAddr::V4(ip)) => mask_ipv4(&ip.to_string()),
        Ok(std::net::IpAddr::V6(ip)) => mask_ipv6(&ip.to_string()),
        Err(_) => match address.rsplit_once('.') {
            Some((prefix, _)) if !prefix.is_empty() => format!("{prefix}.***"),
            _ => "***".to_string(),
        },
    };
    if address.contains(':') {
        format!("[{host}]:{port}")
    } else {
        format!("{host}:{port}")
    }
}

fn set_network_text(ui: &AppWindow, ipv4: &str, ipv6: &str) {
    ui.set_ipv4_text(ipv4.into());
    ui.set_ipv6_text(ipv6.into());
    ui.set_ipv4_mask(mask_ipv4(ipv4).into());
    ui.set_ipv6_mask(mask_ipv6(ipv6).into());
    recompute_route(ui);
}

fn normalize_theme(mode: &str) -> &'static str {
    match mode {
        "dark" => "dark",
        "light" => "light",
        "black" => "black",
        _ => "system",
    }
}

fn normalize_accent(accent: &str) -> &'static str {
    match accent {
        "blue" => "blue",
        "red" => "red",
        "green" => "green",
        "purple" => "purple",
        "orange" => "orange",
        "pink" => "pink",
        "gray" => "gray",
        _ => "cyan",
    }
}

fn apply_theme(ui: &AppWindow, mode: &str, accent: &str) {
    let mode = normalize_theme(mode);
    let dark = match mode {
        "dark" | "black" => true,
        "light" => false,
        _ => system_prefers_dark(),
    };
    ui.set_theme_mode(mode.into());
    ui.set_palette_dark(dark);
    ui.set_palette_black(mode == "black");
    let accent = normalize_accent(accent);
    set_active_accent(accent);
    ui.set_accent_mode(accent.into());
}

#[cfg(target_os = "android")]
fn system_prefers_dark() -> bool {
    crate::android::system_theme()
        .map(|theme| theme.eq_ignore_ascii_case("dark"))
        .unwrap_or(true)
}

#[cfg(target_os = "windows")]
fn system_prefers_dark() -> bool {
    let mut command = std::process::Command::new("reg");
    bamdad_core::process::hide_console(&mut command);
    let Ok(output) = command
        .args([
            "query",
            r"HKCU\Software\Microsoft\Windows\CurrentVersion\Themes\Personalize",
            "/v",
            "AppsUseLightTheme",
        ])
        .output()
    else {
        return true;
    };
    let text = String::from_utf8_lossy(&output.stdout);
    if text.contains("0x0") {
        true
    } else if text.contains("0x1") {
        false
    } else {
        true
    }
}

#[cfg(target_os = "macos")]
fn system_prefers_dark() -> bool {
    let Ok(output) = std::process::Command::new("defaults")
        .args(["read", "-g", "AppleInterfaceStyle"])
        .output()
    else {
        return false;
    };
    String::from_utf8_lossy(&output.stdout)
        .trim()
        .eq_ignore_ascii_case("dark")
}

#[cfg(all(unix, not(any(target_os = "macos", target_os = "android"))))]
fn system_prefers_dark() -> bool {
    if let Ok(output) = std::process::Command::new("gsettings")
        .args(["get", "org.gnome.desktop.interface", "color-scheme"])
        .output()
    {
        if output.status.success() {
            let value = String::from_utf8_lossy(&output.stdout).to_ascii_lowercase();
            if value.contains("dark") {
                return true;
            }
            if value.contains("light") || value.contains("default") {
                return false;
            }
        }
    }
    if let Ok(value) = std::env::var("GTK_THEME") {
        if value.to_ascii_lowercase().contains("dark") {
            return true;
        }
    }
    true
}

#[cfg(not(any(
    target_os = "android",
    target_os = "windows",
    target_os = "macos",
    unix
)))]
fn system_prefers_dark() -> bool {
    true
}

/// Cloudflare's trace endpoint answers on a fixed IP, so it works even when
/// DNS inside the tunnel is slow or broken.
fn fetch_trace_ip(url: &str, ipv6: bool, socks_port: Option<u16>) -> Option<std::net::IpAddr> {
    let mut builder = bamdad_core::http::agent_builder()
        .timeout_connect(Some(Duration::from_secs(4)))
        .timeout_global(Some(Duration::from_secs(7)));
    if let Some(port) = socks_port {
        match ureq::Proxy::new(&format!("socks5h://127.0.0.1:{port}")) {
            Ok(proxy) => builder = builder.proxy(Some(proxy)),
            Err(error) => {
                #[cfg(target_os = "android")]
                crate::logcat(&format!("public exit: bad proxy: {error}"));
                return None;
            }
        }
    }
    let agent = builder.build().new_agent();
    let mut response = match agent.get(url).call() {
        Ok(response) => response,
        Err(error) => {
            #[cfg(target_os = "android")]
            crate::logcat(&format!("public exit: trace {url} failed: {error}"));
            return None;
        }
    };
    let body = match response.body_mut().read_to_string() {
        Ok(body) => body,
        Err(error) => {
            #[cfg(target_os = "android")]
            crate::logcat(&format!("public exit: trace {url} body failed: {error}"));
            return None;
        }
    };
    for line in body.lines() {
        let Some(value) = line.strip_prefix("ip=") else {
            continue;
        };
        if let Ok(ip) = value.trim().parse::<std::net::IpAddr>() {
            if ip.is_ipv6() == ipv6 {
                return Some(ip);
            }
        }
    }
    #[cfg(target_os = "android")]
    crate::logcat(&format!("public exit: trace {url} had no address"));
    None
}

/// Direct (no proxy, no tunnel) public-IP probes for the local device. Global
/// endpoints are tried first; regional endpoints cover blackouts where the
/// global services are unreachable. A second pass retries the whole list.
const USER_IPV4_ENDPOINTS: &[&str] = &[
    "https://api4.ipify.org/",
    "https://ipv4.seeip.org",
    "https://everyapi.ir/api/ip",
    "https://ip.harrytech.ir",
    "http://ip.harrytech.ir",
    "https://api.ipmyp.ir",
    "http://api.ipmyp.ir",
    "http://4.ipvx.cz",
    "https://4.ipvx.cz",
    "https://ifconfig.co",
    "https://api-ipv4.ip.ci/ip",
];

const USER_IPV6_ENDPOINTS: &[&str] = &[
    "https://api6.ipify.org/",
    "https://ipv6.seeip.org",
    "http://6.ipvx.cz",
    "https://6.ipvx.cz",
    "https://ifconfig.co",
    "https://api-ipv6.ip.ci/ip",
];

fn is_public_ip(ip: std::net::IpAddr) -> bool {
    use std::net::IpAddr;
    match ip {
        IpAddr::V4(ip) => {
            let octets = ip.octets();
            !(ip.is_private()
                || ip.is_loopback()
                || ip.is_link_local()
                || ip.is_broadcast()
                || ip.is_documentation()
                || ip.is_unspecified()
                || ip.is_multicast()
                || octets[0] == 0
                || octets[0] >= 224
                || (octets[0] == 100 && (octets[1] & 0xc0) == 64)
                || (octets[0] == 192 && octets[1] == 0 && octets[2] == 0)
                || (octets[0] == 198 && (octets[1] == 18 || octets[1] == 19)))
        }
        IpAddr::V6(ip) => {
            if let Some(v4) = ip.to_ipv4_mapped() {
                return is_public_ip(IpAddr::V4(v4));
            }
            let segments = ip.segments();
            let unique_local = (segments[0] & 0xfe00) == 0xfc00;
            let link_local = (segments[0] & 0xffc0) == 0xfe80;
            (segments[0] & 0xe000) == 0x2000
                && !(segments[0] == 0x2001 && segments[1] == 0x0db8)
                && !unique_local
                && !link_local
                && !ip.is_loopback()
                && !ip.is_unspecified()
                && !ip.is_multicast()
        }
    }
}

/// Pull the first public address of the requested family out of plain text,
/// JSON, or an HTML response. Public IP services do not agree on a response
/// shape, and error pages can contain fragments that still parse as IPv6.
fn extract_user_ip(body: &str, ipv6: bool) -> Option<std::net::IpAddr> {
    body.split(|character: char| {
        !(character.is_ascii_hexdigit() || character == '.' || character == ':')
    })
    .filter_map(|token| token.trim().parse::<std::net::IpAddr>().ok())
    .find(|ip| ip.is_ipv6() == ipv6 && is_public_ip(*ip))
}

fn fetch_direct_text(url: &str) -> Option<String> {
    let agent = bamdad_core::http::agent_builder()
        .timeout_connect(Some(Duration::from_secs(3)))
        .timeout_global(Some(Duration::from_secs(5)))
        .build()
        .new_agent();
    let mut response = agent
        .get(url)
        .header("User-Agent", concat!("Bamdad/", env!("CARGO_PKG_VERSION")))
        .call()
        .ok()?;
    response.body_mut().read_to_string().ok()
}

fn fetch_user_ip(ipv6: bool) -> Option<std::net::IpAddr> {
    let endpoints = if ipv6 {
        USER_IPV6_ENDPOINTS
    } else {
        USER_IPV4_ENDPOINTS
    };
    for pass in 0..2 {
        for url in endpoints {
            if let Some(body) = fetch_direct_text(url) {
                if let Some(ip) = extract_user_ip(&body, ipv6) {
                    #[cfg(target_os = "android")]
                    crate::logcat(&format!("user ip: {url} -> {ip}"));
                    return Some(ip);
                }
            }
        }
        if pass == 0 {
            std::thread::sleep(Duration::from_millis(100));
        }
    }
    #[cfg(target_os = "android")]
    crate::logcat(&format!(
        "user ip: no {} address from any endpoint",
        if ipv6 { "IPv6" } else { "IPv4" }
    ));
    None
}

fn seed_last_user_ip(ui: &AppWindow) {
    let v4 = LAST_USER_IPV4.lock().unwrap().clone();
    let v6 = LAST_USER_IPV6.lock().unwrap().clone();
    let country = LAST_USER_COUNTRY_CODE.lock().unwrap().clone();
    ui.set_user_ipv4_mask(mask_ipv4(&v4).into());
    ui.set_user_ipv6_mask(mask_ipv6(&v6).into());
    ui.set_user_ipv4(v4.into());
    ui.set_user_ipv6(v6.into());
    set_user_location(
        ui,
        if country.is_empty() {
            None
        } else {
            Some(country.as_str())
        },
    );
}

fn local_tunnel_active() -> bool {
    if NATIVE_TUNNEL_ACTIVE.load(Ordering::SeqCst) || crate::vpn_slot_busy() {
        return true;
    }
    #[cfg(not(target_os = "android"))]
    if crate::desktop_tun::active() {
        return true;
    }
    false
}

/// The "USER" address is the physical/local address. While a tunnel is up a
/// direct HTTP request leaves through the VPN and returns the server's exit
/// address instead, so only refresh it when no tunnel or attempt is active.
fn user_ip_refresh_allowed(connected: bool, busy: bool, tunnel_active: bool) -> bool {
    !connected && !busy && !tunnel_active
}

fn user_ip_refresh_current(
    lookup_session: u64,
    connected: bool,
    busy: bool,
    tunnel_active: bool,
) -> bool {
    session() == lookup_session && user_ip_refresh_allowed(connected, busy, tunnel_active)
}

/// Wait for the VPN slot teardown, then perform the local-IP lookup on the UI
/// thread. The lookup must not race an OpenVPN service that is still closing:
/// its direct HTTP request would leave through the old tunnel and cache the
/// server's exit address as the user's local address.
fn schedule_idle_user_ip_refresh(weak: Weak<AppWindow>) {
    std::thread::spawn(move || {
        // Wait for the service teardown signal instead of a fixed 1.5 s delay
        // plus 5 s polling. Check frequently for a short bounded window; the
        // UI-side refresh still rejects if a new attempt became active.
        for _ in 0..80 {
            if !local_tunnel_active() {
                let _ = slint::invoke_from_event_loop(move || {
                    let Some(ui) = weak.upgrade() else { return };
                    refresh_user_ip_async(ui.as_weak());
                });
                return;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
    });
}

fn refresh_user_ip_async(weak: Weak<AppWindow>) {
    {
        let Some(ui) = weak.upgrade() else { return };
        if !user_ip_refresh_allowed(ui.get_connected(), ui.get_busy(), local_tunnel_active()) {
            return;
        }
    }
    if USER_IP_FETCHING.swap(true, Ordering::SeqCst) {
        return;
    }
    let lookup_session = session();
    std::thread::spawn(move || {
        let v4_probe = std::thread::spawn(|| fetch_user_ip(false));
        let v6_probe = std::thread::spawn(|| fetch_user_ip(true));
        let v4 = v4_probe.join().ok().flatten();
        let v6 = v6_probe.join().ok().flatten();
        USER_IP_FETCHING.store(false, Ordering::SeqCst);
        if v4.is_none() && v6.is_none() {
            return;
        }
        let country = v4
            .or(v6)
            .and_then(crate::country::lookup)
            .map(str::to_string);
        let v4 = v4.map(|ip| ip.to_string());
        let v6 = v6.map(|ip| ip.to_string());
        let _ = slint::invoke_from_event_loop(move || {
            let Some(ui) = weak.upgrade() else { return };
            if !user_ip_refresh_current(
                lookup_session,
                ui.get_connected(),
                ui.get_busy(),
                local_tunnel_active(),
            ) {
                return;
            }
            {
                let mut cached = LAST_USER_IPV4.lock().unwrap();
                if let Some(value) = &v4 {
                    *cached = value.clone();
                }
            }
            {
                let mut cached = LAST_USER_IPV6.lock().unwrap();
                if let Some(value) = &v6 {
                    *cached = value.clone();
                }
            }
            if let Some(value) = &country {
                *LAST_USER_COUNTRY_CODE.lock().unwrap() = value.clone();
            }
            if let Some(value) = v4 {
                ui.set_user_ipv4_mask(mask_ipv4(&value).into());
                ui.set_user_ipv4(value.into());
            }
            if let Some(value) = v6 {
                ui.set_user_ipv6_mask(mask_ipv6(&value).into());
                ui.set_user_ipv6(value.into());
            }
            set_user_location(&ui, country.as_deref());
        });
    });
}

/// Refresh the local address when the app is idle, and keep a slow periodic
/// retry so a DHCP/Wi-Fi change eventually updates the Inspector.
fn start_user_ip_watch(ui: &AppWindow) {
    seed_last_user_ip(ui);
    if let Ok(v4) = std::env::var("BAMDAD_PREVIEW_USER_IP") {
        ui.set_user_ipv4_mask(mask_ipv4(&v4).into());
        ui.set_user_ipv4(v4.into());
        if let Ok(v6) = std::env::var("BAMDAD_PREVIEW_USER_IP6") {
            ui.set_user_ipv6_mask(mask_ipv6(&v6).into());
            ui.set_user_ipv6(v6.into());
        }
        if let Ok(code) = std::env::var("BAMDAD_PREVIEW_USER_COUNTRY") {
            set_user_location(ui, Some(&code));
        }
        return;
    }
    refresh_user_ip_async(ui.as_weak());
}

/// Fast exit-address lookup using Cloudflare's fixed-IP trace endpoint. When
/// `socks_port` is set the request goes through the proxy that is currently
/// carrying the connection; otherwise it goes through the tun directly.
fn fetch_exit_ips_fast(
    socks_port: Option<u16>,
) -> (Option<std::net::IpAddr>, Option<std::net::IpAddr>) {
    let ipv4 = fetch_trace_ip("https://1.1.1.1/cdn-cgi/trace", false, socks_port)
        .or_else(|| fetch_trace_ip("https://1.0.0.1/cdn-cgi/trace", false, socks_port));
    let ipv6 = fetch_trace_ip(
        "https://[2606:4700:4700::1111]/cdn-cgi/trace",
        true,
        socks_port,
    );
    (ipv4, ipv6)
}

fn native_exit_candidate(
    candidate: Option<std::net::IpAddr>,
    physical: &str,
) -> Option<std::net::IpAddr> {
    candidate.filter(|ip| is_public_ip(*ip) && ip.to_string() != physical)
}

fn native_exit_route_ready(lookup_session: u64, lookup_id: u64) -> bool {
    session() == lookup_session
        && EXIT_IP_LOOKUP.load(Ordering::SeqCst) == lookup_id
        && NATIVE_TUNNEL_ACTIVE.load(Ordering::SeqCst)
        && crate::android_vpn_captures_app_traffic()
}

fn wait_for_native_exit_route(lookup_session: u64, lookup_id: u64, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        if native_exit_route_ready(lookup_session, lookup_id) {
            // Require the VPN network to remain active across two short
            // polls; route changes can briefly expose the physical network.
            std::thread::sleep(Duration::from_millis(60));
            return native_exit_route_ready(lookup_session, lookup_id);
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(40));
    }
}

/// Look up the public exit address while a native tunnel owns the default
/// route. The app's own sockets go through the tun, so a direct request
/// reports the address the server assigns to the tunnel.
fn refresh_native_exit_ips(ui: &AppWindow) {
    let weak = ui.as_weak();
    let lookup_session = session();
    let lookup_id = EXIT_IP_LOOKUP.fetch_add(1, Ordering::SeqCst) + 1;
    std::thread::spawn(move || {
        if !wait_for_native_exit_route(lookup_session, lookup_id, Duration::from_secs(3)) {
            #[cfg(target_os = "android")]
            crate::logcat("public exit: VPN route not ready; skipping exit lookup");
            return;
        }
        #[cfg(target_os = "android")]
        crate::logcat("public exit: looking up");
        let (ipv4, ipv6) = fetch_exit_ips_fast(None);
        if !native_exit_route_ready(lookup_session, lookup_id) {
            #[cfg(target_os = "android")]
            crate::logcat("public exit: VPN route changed during lookup; discarding");
            return;
        }
        let physical_v4 = LAST_USER_IPV4.lock().unwrap().clone();
        let physical_v6 = LAST_USER_IPV6.lock().unwrap().clone();
        let ipv4 = native_exit_candidate(ipv4, &physical_v4);
        let ipv6 = native_exit_candidate(ipv6, &physical_v6);
        if ipv4.is_none() && ipv6.is_none() {
            return;
        }
        let country = ipv4
            .or(ipv6)
            .and_then(|ip| crate::country::lookup(ip).map(str::to_string));
        let v4 = ipv4.map(|ip| ip.to_string());
        let v6 = ipv6.map(|ip| ip.to_string());
        #[cfg(target_os = "android")]
        crate::logcat(&format!(
            "public exit: {} {}",
            v4.as_deref().unwrap_or("-"),
            v6.as_deref().unwrap_or("-")
        ));
        let _ = slint::invoke_from_event_loop(move || {
            let Some(ui) = weak.upgrade() else {
                return;
            };
            // A disconnect, reconnect or route transition may have happened
            // while the lookup was in flight; never apply stale results.
            if !native_exit_route_ready(lookup_session, lookup_id) || !ui.get_connected() {
                return;
            }
            set_last_network(v4.as_deref(), v6.as_deref(), country.as_deref());
            set_network_text(
                &ui,
                v4.as_deref().unwrap_or_default(),
                v6.as_deref().unwrap_or_default(),
            );
            set_outbound_location(&ui, country.as_deref());
        });
    });
}

fn fetch_exit_ips(port: u16) -> Option<(Option<std::net::IpAddr>, Option<std::net::IpAddr>)> {
    const V4_ECHOES: &[(&str, &str)] = &[
        ("api.ipify.org", "/"),
        ("ipv4.icanhazip.com", "/"),
        ("ifconfig.me", "/ip"),
        ("checkip.amazonaws.com", "/"),
    ];
    const V6_ECHOES: &[(&str, &str)] = &[("api6.ipify.org", "/"), ("ipv6.icanhazip.com", "/")];

    let mut ipv4 = None;
    let mut ipv6 = None;

    for (host, path) in V4_ECHOES {
        let Ok(body) = bamdad_core::socks::http_get(port, host, path, Duration::from_secs(6))
        else {
            continue;
        };
        let candidate = body.lines().next().unwrap_or("").trim();
        if let Ok(ip) = candidate.parse::<std::net::IpAddr>() {
            if ip.is_ipv4() {
                ipv4 = Some(ip);
                break;
            }
        }
    }

    for (host, path) in V6_ECHOES {
        let Ok(body) = bamdad_core::socks::http_get(port, host, path, Duration::from_secs(6))
        else {
            continue;
        };
        let candidate = body.lines().next().unwrap_or("").trim();
        if let Ok(ip) = candidate.parse::<std::net::IpAddr>() {
            if ip.is_ipv6() {
                ipv6 = Some(ip);
                break;
            }
        }
    }

    if ipv4.is_none() && ipv6.is_none() {
        None
    } else {
        Some((ipv4, ipv6))
    }
}

/// Called from the Android split-tunneling app picker.
pub(crate) fn split_apps_selected(csv: String, details: String) {
    let context = IMPORT_CONTEXT.lock().ok().and_then(|guard| {
        guard.as_ref().map(|context| {
            (
                context.ui.clone(),
                context.store.clone(),
                context.logs.clone(),
            )
        })
    });
    let Some((ui, store, logs)) = context else {
        return;
    };
    let apps: Vec<String> = csv
        .split(',')
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(ToOwned::to_owned)
        .collect();
    {
        let mut guard = store.lock().unwrap();
        guard.settings.split_apps = apps.clone();
        apply_tunnel_options(&guard.settings, &guard.profiles);
        crate::persist::save(&guard);
    }
    let text = apps.join(", ");
    let count = apps.len();
    #[cfg(target_os = "android")]
    crate::logcat(&format!("split tunneling: {count} app(s) selected"));
    let _ = slint::invoke_from_event_loop(move || {
        if let Some(ui) = ui.upgrade() {
            // Slint images are not Send, so decode the icon payload on the
            // UI thread.
            let split_apps = split_apps_from_details(&details);
            let summary = split_apps_summary(&split_apps);
            #[cfg(target_os = "android")]
            crate::logcat(&format!(
                "split apps metadata: {} entries",
                split_apps.len()
            ));
            ui.set_split_apps_text(text.into());
            let width = f32::from_bits(SPLIT_ICONS_WIDTH.load(Ordering::SeqCst));
            update_split_strip(&ui, &split_apps, width);
            ui.set_split_apps(ModelRc::new(VecModel::from(split_apps)));
            ui.set_split_apps_summary(summary.into());
            push_log(
                &ui,
                &logs,
                format!("split tunneling: {count} app(s) selected"),
            );
            disconnect_for_path_setting_change(&ui, &logs, "split app selection changed");
        }
    });
}

/// Decode the Android app icons (`rgba` is base64-encoded RGBA pixels).
fn split_apps_from_details(details: &str) -> Vec<crate::SplitApp> {
    let Ok(entries) = serde_json::from_str::<Vec<serde_json::Value>>(details) else {
        return Vec::new();
    };
    entries
        .into_iter()
        .filter_map(|entry| {
            let package = entry.get("package")?.as_str()?.to_string();
            let label = entry
                .get("label")
                .and_then(serde_json::Value::as_str)
                .unwrap_or(&package)
                .to_string();
            let icon = (|| {
                let width = entry.get("w")?.as_u64()? as u32;
                let height = entry.get("h")?.as_u64()? as u32;
                if width == 0 || height == 0 || width > 256 || height > 256 {
                    return None;
                }
                let encoded = entry.get("rgba")?.as_str()?;
                let rgba = base64::engine::general_purpose::STANDARD
                    .decode(encoded)
                    .ok()?;
                if rgba.len() != (width * height * 4) as usize {
                    return None;
                }
                let buffer = slint::SharedPixelBuffer::<slint::Rgba8Pixel>::clone_from_slice(
                    &rgba, width, height,
                );
                Some(slint::Image::from_rgba8(buffer))
            })()
            .unwrap_or_default();
            Some(crate::SplitApp {
                package: package.into(),
                label: label.into(),
                icon,
                more: 0,
            })
        })
        .collect()
}

/// Number of 22 px icons that fit in [width] logical pixels (6 px padding on
/// either side plus 4 px spacing).
fn split_icon_capacity(width: f32) -> usize {
    let usable = (width - 12.0).max(0.0);
    (((usable + 4.0) / 26.0).floor() as usize).max(1)
}

/// The visible icon strip. The last slot is a synthetic "+N" tile when there
/// are more apps than fit. If exactly one app would overflow, show that app
/// instead of a useless "+1".
fn split_icon_strip(apps: &[crate::SplitApp], capacity: usize) -> Vec<crate::SplitApp> {
    let total = apps.len();
    if total == 0 {
        return Vec::new();
    }
    if total <= capacity || total == capacity + 1 {
        return apps.to_vec();
    }
    let shown = capacity.saturating_sub(1).max(1).min(total);
    let more = total - shown;
    let mut strip = apps[..shown].to_vec();
    strip.push(crate::SplitApp {
        package: "".into(),
        label: format!("+{more}").into(),
        icon: Default::default(),
        more: more as i32,
    });
    strip
}

fn update_split_strip(ui: &AppWindow, apps: &[crate::SplitApp], width: f32) {
    let width = if width > 0.0 { width } else { 180.0 };
    let capacity = split_icon_capacity(width);
    // When exactly one icon would overflow, honour the user's rule (show it
    // instead of "+1") by tightening the strip slightly.
    ui.set_split_icons_compact(apps.len() == capacity + 1);
    let strip = split_icon_strip(apps, capacity);
    ui.set_split_apps_strip(ModelRc::new(VecModel::from(strip)));
}

fn split_apps_summary(apps: &[crate::SplitApp]) -> String {
    match apps {
        [] => String::new(),
        [one] => one.label.to_string(),
        [first, second] => format!("{}, {}", first.label, second.label),
        many => format!("{} apps selected", many.len()),
    }
}

/// Called from the Android QR scanner. Subscription URLs open the usual
/// confirmation dialog; everything else goes through the normal import path.
pub(crate) fn qr_result(text: String) {
    let context = IMPORT_CONTEXT.lock().ok().and_then(|guard| {
        guard
            .as_ref()
            .map(|context| (context.ui.clone(), context.logs.clone()))
    });
    let Some((ui, logs)) = context else { return };
    let _ = slint::invoke_from_event_loop(move || {
        let Some(ui) = ui.upgrade() else { return };
        let text = text.trim().to_string();
        if text.is_empty() {
            push_log(&ui, &logs, "QR code contained no data".to_string());
            return;
        }
        ui.set_menu_open(false);
        if text.starts_with("http://") || text.starts_with("https://") {
            ui.set_subscription_url(text.into());
            ui.set_subscription_open(true);
        } else {
            ui.invoke_import_link(text.into());
        }
    });
}

fn endpoint_bypass_cidr(ip: IpAddr) -> Option<String> {
    if ip.is_loopback() || ip.is_unspecified() {
        return None;
    }
    Some(match ip {
        IpAddr::V4(v4) => format!("{v4}/32"),
        IpAddr::V6(v6) => format!("{v6}/128"),
    })
}

/// Parses a `host:port` or `[ipv6]:port` endpoint string.
fn parse_endpoint_host_port(value: &str) -> Option<(String, u16)> {
    let value = value.trim();
    if let Some(rest) = value.strip_prefix('[') {
        let end = rest.find(']')?;
        let host = rest[..end].trim();
        let port = rest[end + 1..].strip_prefix(':')?.trim().parse().ok()?;
        if host.is_empty() {
            return None;
        }
        return Some((host.to_string(), port));
    }
    let (host, port) = value.rsplit_once(':')?;
    let host = host.trim();
    let port = port.trim().parse().ok()?;
    if host.is_empty() {
        return None;
    }
    Some((host.to_string(), port))
}

fn json_port(value: Option<&serde_json::Value>) -> Option<u16> {
    let value = value?;
    let port = value
        .as_u64()
        .and_then(|port| u16::try_from(port).ok())
        .or_else(|| value.as_str()?.trim().parse::<u16>().ok())?;
    (port != 0).then_some(port)
}

fn collect_peer_endpoints(peers: &[serde_json::Value], out: &mut Vec<(String, u16)>) {
    for peer in peers {
        let address = peer
            .get("address")
            .or_else(|| peer.get("server"))
            .and_then(serde_json::Value::as_str);
        let port = json_port(peer.get("port").or_else(|| peer.get("server_port")));
        if let (Some(host), Some(port)) = (address, port) {
            out.push((host.trim().to_string(), port));
            continue;
        }
        if let Some(endpoint) = peer.get("endpoint") {
            if let Some(endpoint) = endpoint.as_str() {
                if let Some(host_port) = parse_endpoint_host_port(endpoint) {
                    out.push(host_port);
                }
            } else if let Some(host) = endpoint
                .get("address")
                .or_else(|| endpoint.get("server"))
                .and_then(serde_json::Value::as_str)
            {
                if let Some(port) = json_port(endpoint.get("port")) {
                    out.push((host.trim().to_string(), port));
                }
            }
        }
    }
}

/// Extract every proxy server endpoint from an Xray or sing-box JSON config.
/// Custom configs can define multiple outbounds (balancers, fallbacks, routing
/// rules); all of them must stay on the physical route in desktop tunnel mode.
fn proxy_config_endpoints(config: &serde_json::Value) -> Vec<(String, u16)> {
    let mut out = Vec::new();
    for key in ["outbounds", "endpoints"] {
        let Some(entries) = config.get(key).and_then(serde_json::Value::as_array) else {
            continue;
        };
        for entry in entries {
            if !entry.is_object() {
                continue;
            }
            if let Some(server) = entry
                .get("server")
                .or_else(|| entry.get("address"))
                .and_then(serde_json::Value::as_str)
            {
                if let Some(port) =
                    json_port(entry.get("server_port").or_else(|| entry.get("port")))
                {
                    out.push((server.trim().to_string(), port));
                }
            }
            if let Some(settings) = entry.get("settings") {
                if let Some(server) = settings
                    .get("address")
                    .or_else(|| settings.get("server"))
                    .and_then(serde_json::Value::as_str)
                {
                    if let Some(port) = json_port(settings.get("port")) {
                        out.push((server.trim().to_string(), port));
                    }
                }
                for list in ["vnext", "servers"] {
                    let Some(items) = settings.get(list).and_then(serde_json::Value::as_array)
                    else {
                        continue;
                    };
                    for item in items {
                        let server = item
                            .get("address")
                            .or_else(|| item.get("server"))
                            .and_then(serde_json::Value::as_str);
                        let port = json_port(item.get("port").or_else(|| item.get("server_port")));
                        if let (Some(server), Some(port)) = (server, port) {
                            out.push((server.trim().to_string(), port));
                        }
                    }
                }
                if let Some(peers) = settings.get("peers").and_then(serde_json::Value::as_array) {
                    collect_peer_endpoints(peers, &mut out);
                }
                if let Some(endpoint) = settings.get("endpoint").and_then(serde_json::Value::as_str)
                {
                    if let Some(host_port) = parse_endpoint_host_port(endpoint) {
                        out.push(host_port);
                    }
                }
            }
            if let Some(peers) = entry.get("peers").and_then(serde_json::Value::as_array) {
                collect_peer_endpoints(peers, &mut out);
            }
        }
    }
    out
}

fn push_endpoint_host(
    out: &mut Vec<(String, u16)>,
    seen: &mut HashSet<String>,
    raw_host: &str,
    port: u16,
) {
    let host = raw_host
        .trim()
        .trim_matches('"')
        .trim_matches(['[', ']'])
        .trim();
    if host.is_empty() || host.eq_ignore_ascii_case("local") || port == 0 {
        return;
    }
    if seen.insert(endpoint_dns_cache_key(host)) {
        out.push((host.to_string(), port));
    }
}

/// Every server endpoint a native profile may contact. Multi-peer WireGuard
/// configs and multi-remote OpenVPN configs need every server kept outside the
/// tunnel, not just the primary one shown in the profile row.
fn profile_endpoint_dns_hosts(profile: &config::Profile) -> Vec<(String, u16)> {
    if profile.subscription_placeholder() {
        return Vec::new();
    }
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    if let Some((host, port)) = profile.probe_endpoint() {
        push_endpoint_host(&mut out, &mut seen, &host, port);
    }
    if let Some(raw) = profile.raw_config.as_deref() {
        match profile.transport {
            bamdad_core::Transport::WireGuard | bamdad_core::Transport::AmneziaWg => {
                let mut in_peer = false;
                for line in raw.lines() {
                    let trimmed = line.trim();
                    if trimmed.eq_ignore_ascii_case("[Peer]") {
                        in_peer = true;
                        continue;
                    }
                    if trimmed.starts_with('[') && trimmed.ends_with(']') {
                        in_peer = false;
                        continue;
                    }
                    if !in_peer {
                        continue;
                    }
                    let Some((key, value)) = trimmed.split_once('=') else {
                        continue;
                    };
                    if !key.trim().eq_ignore_ascii_case("Endpoint") {
                        continue;
                    }
                    let value = value.split_whitespace().next().unwrap_or("");
                    if let Some((host, port)) = parse_endpoint_host_port(value) {
                        push_endpoint_host(&mut out, &mut seen, &host, port);
                    }
                }
            }
            bamdad_core::Transport::OpenVpn => {
                for line in raw.lines() {
                    let trimmed = line.trim_start();
                    if trimmed.starts_with('#') || trimmed.starts_with(';') {
                        continue;
                    }
                    let mut parts = trimmed.split_whitespace();
                    if !parts
                        .next()
                        .is_some_and(|part| part.eq_ignore_ascii_case("remote"))
                    {
                        continue;
                    }
                    let Some(host) = parts.next() else {
                        continue;
                    };
                    let port = parts
                        .next()
                        .and_then(|value| value.parse::<u16>().ok())
                        .unwrap_or(1194);
                    push_endpoint_host(&mut out, &mut seen, host, port);
                }
            }
            _ => {}
        }
    }
    for (host, port) in proxy_config_endpoints(&profile.config) {
        push_endpoint_host(&mut out, &mut seen, &host, port);
    }
    out
}

/// Host CIDRs for every saved profile endpoint. Keeping these on the physical
/// route lets the isolated probe cores/sidecars reach each profile server while
/// another tunnel is active, without routing normal traffic around the VPN.
/// Cached answers are used first; only uncached hostnames wait for DNS up to
/// `timeout`.
fn profile_endpoint_bypasses(profiles: &[config::Profile], timeout: Duration) -> Vec<String> {
    let mut resolved = profile_endpoint_bypasses_cached(profiles);
    let mut seen: HashSet<String> = resolved.iter().cloned().collect();
    let mut names: Vec<(String, u16)> = Vec::new();
    let mut seen_names: HashSet<String> = HashSet::new();

    for profile in profiles {
        for (host, port) in profile_endpoint_dns_hosts(profile) {
            if host.parse::<IpAddr>().is_ok() {
                continue;
            }
            if cached_endpoint_addresses(&host).is_some() {
                continue;
            }
            if seen_names.insert(endpoint_dns_cache_key(&host)) {
                names.push((host, port));
            }
        }
    }
    if names.is_empty() {
        resolved.sort();
        return resolved;
    }

    let names = Arc::new(names);
    let next = Arc::new(AtomicUsize::new(0));
    let epoch = endpoint_dns_cache_epoch();
    let (sender, receiver) = std::sync::mpsc::channel::<String>();
    let workers = names.len().min(8);
    for _ in 0..workers {
        let names = names.clone();
        let next = next.clone();
        let sender = sender.clone();
        std::thread::spawn(move || loop {
            let index = next.fetch_add(1, Ordering::Relaxed);
            if index >= names.len() {
                break;
            }
            let (host, port) = &names[index];
            let addresses = resolve_endpoint_addresses(host, *port, None, false);
            if addresses.is_empty() {
                continue;
            }
            store_endpoint_addresses(host, *port, &addresses, epoch);
            for address in addresses {
                if let Some(cidr) = endpoint_bypass_cidr(address) {
                    if sender.send(cidr).is_err() {
                        return;
                    }
                }
            }
        });
    }
    drop(sender);

    let deadline = Instant::now() + timeout;
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            break;
        }
        match receiver.recv_timeout(left) {
            Ok(cidr) => {
                if seen.insert(cidr.clone()) {
                    resolved.push(cidr);
                }
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout)
            | Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }
    resolved.sort();
    resolved
}

/// Fast path for starting a desktop tunnel: every cached endpoint is reused
/// synchronously, only the selected profile may wait for DNS, and other
/// uncached saved profiles are left for a background live bypass refresh.
fn profile_endpoint_bypasses_selected(
    profiles: &[config::Profile],
    selected_id: Option<&str>,
    timeout: Duration,
) -> Vec<String> {
    let mut resolved = profile_endpoint_bypasses_cached(profiles);
    let mut seen: HashSet<String> = resolved.iter().cloned().collect();
    if let Some(profile) =
        selected_id.and_then(|id| profiles.iter().find(|profile| profile.id == id))
    {
        for cidr in profile_endpoint_bypasses(std::slice::from_ref(profile), timeout) {
            if seen.insert(cidr.clone()) {
                resolved.push(cidr);
            }
        }
    }
    resolved.sort();
    resolved
}

/// Android's VpnService routes cannot be changed without rebuilding the
/// interface. When profiles or their endpoints change while connected, tell
/// the user to reconnect before expecting the new endpoint to be probed over
/// the physical route. Desktop updates tun2socks routes live instead.
#[cfg(target_os = "android")]
fn notify_probe_bypass_change(ui: &AppWindow, logs: &LogBuffer) {
    if !ui.get_connected() {
        return;
    }
    let message = "Reconnect to include this profile's server in the tunnel bypass for probing";
    push_log(ui, logs, message.to_string());
    show_toast(ui, message.to_string(), 3);
}

#[cfg(not(target_os = "android"))]
fn notify_probe_bypass_change(_ui: &AppWindow, _logs: &LogBuffer) {}

/// User bypass routes plus the private ranges kept outside the tunnel when
/// "Allow LAN" is enabled.
fn effective_bypass(settings: &config::AppSettings) -> Vec<String> {
    let mut bypass: Vec<String> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for cidr in settings
        .bypass_cidrs
        .split(|character: char| character == ',' || character.is_whitespace())
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        if seen.insert(cidr.to_string()) {
            bypass.push(cidr.to_string());
        }
    }
    if settings.allow_lan {
        for cidr in config::LAN_CIDRS {
            if seen.insert((*cidr).to_string()) {
                bypass.push((*cidr).to_string());
            }
        }
    }
    for code in &settings.bypass_countries {
        for cidr in config::country_cidrs(code) {
            if seen.insert(cidr.to_string()) {
                bypass.push(cidr.to_string());
            }
        }
    }
    bypass
}

fn bypasses_country(settings: &config::AppSettings, code: &str) -> bool {
    settings
        .bypass_countries
        .iter()
        .any(|value| value.eq_ignore_ascii_case(code))
}

fn apply_tunnel_options(settings: &config::AppSettings, profiles: &[config::Profile]) -> u64 {
    #[cfg(not(target_os = "android"))]
    {
        let _ = profiles;
        apply_tunnel_options_with_bypass(settings, &[]);
        0
    }
    #[cfg(target_os = "android")]
    {
        let cached = profile_endpoint_bypasses_cached(profiles);
        if !profiles_need_dns_endpoint_bypass(profiles) {
            // Every saved endpoint is a numeric IP or has a fresh cached DNS
            // answer: the bypass set is complete now, before any VpnService
            // builder reads it. Do not leave a stale async generation that
            // could race this connect.
            if let Ok(mut cache) = ANDROID_ENDPOINT_BYPASSES.lock() {
                *cache = cached.clone();
            }
            apply_tunnel_options_with_bypass(settings, &cached);
            let generation = ANDROID_ENDPOINT_BYPASS_GENERATION.fetch_add(1, Ordering::SeqCst) + 1;
            ANDROID_ENDPOINT_BYPASS_REQUESTED.store(generation, Ordering::SeqCst);
            *ANDROID_ENDPOINT_BYPASS_READY.lock().unwrap() = generation;
            ANDROID_ENDPOINT_BYPASS_READY_CV.notify_all();
            generation
        } else {
            let mut bypass = ANDROID_ENDPOINT_BYPASSES
                .lock()
                .map(|cache| cache.clone())
                .unwrap_or_default();
            let mut seen: HashSet<String> = bypass.iter().cloned().collect();
            for cidr in cached {
                if seen.insert(cidr.clone()) {
                    bypass.push(cidr);
                }
            }
            apply_tunnel_options_with_bypass(settings, &bypass);
            schedule_android_tunnel_bypass_refresh(settings, profiles)
        }
    }
}

/// Numeric and cached hostname endpoints are available synchronously, without
/// waiting for DNS. Keeping them out of the tunnel from the first VpnService
/// build avoids probe sockets looping through the live tunnel.
fn profile_endpoint_bypasses_cached(profiles: &[config::Profile]) -> Vec<String> {
    let mut out = profile_endpoint_bypasses_numeric(profiles);
    let mut seen: HashSet<String> = out.iter().cloned().collect();
    for profile in profiles {
        for (host, _port) in profile_endpoint_dns_hosts(profile) {
            if host.parse::<IpAddr>().is_ok() {
                continue;
            }
            let Some(addresses) = cached_endpoint_addresses(&host) else {
                continue;
            };
            for address in addresses {
                if let Some(cidr) = endpoint_bypass_cidr(address) {
                    if seen.insert(cidr.clone()) {
                        out.push(cidr);
                    }
                }
            }
        }
    }
    out.sort();
    out
}

/// Numeric endpoints are available synchronously, without DNS. Keeping them
/// out of the tunnel from the first VpnService build avoids probe sockets
/// looping through the live tunnel before the async resolver finishes.
fn profile_endpoint_bypasses_numeric(profiles: &[config::Profile]) -> Vec<String> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for profile in profiles {
        for (host, _port) in profile_endpoint_dns_hosts(profile) {
            let Ok(ip) = host.parse::<IpAddr>() else {
                continue;
            };
            if let Some(cidr) = endpoint_bypass_cidr(ip) {
                if seen.insert(cidr.clone()) {
                    out.push(cidr);
                }
            }
        }
    }
    out.sort();
    out
}

/// True while at least one hostname endpoint has no fresh cached answer and
/// still needs DNS resolution before its bypass route can be configured.
fn profiles_need_dns_endpoint_bypass(profiles: &[config::Profile]) -> bool {
    profiles.iter().any(|profile| {
        profile_endpoint_dns_hosts(profile)
            .into_iter()
            .any(|(host, _)| {
                host.parse::<IpAddr>().is_err() && cached_endpoint_addresses(&host).is_none()
            })
    })
}

fn apply_tunnel_options_with_bypass(settings: &config::AppSettings, endpoint_bypass: &[String]) {
    let dns: Vec<&str> = settings
        .custom_dns
        .split(|character: char| character == ',' || character.is_whitespace())
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .collect();
    let mut bypass = effective_bypass(settings);
    for cidr in endpoint_bypass {
        if !bypass.contains(cidr) {
            bypass.push(cidr.clone());
        }
    }
    let json = serde_json::json!({
        "dns": dns,
        "split_mode": settings.split_mode,
        "split_apps": settings.split_apps,
        "bypass": bypass,
    })
    .to_string();
    crate::configure_tunnel(&json);
}

/// Resolve uncached profile endpoints off the UI thread and reconfigure the
/// current TunnelOptions when done. Stale generations exit before starting any
/// DNS lookups (the generation check runs first, with no debounce sleep because
/// a connection start waits on this result). Returns a generation that
/// `wait_android_tunnel_bypasses` can wait for before a VpnService builder
/// snapshots TunnelOptions.
#[cfg(target_os = "android")]
fn schedule_android_tunnel_bypass_refresh(
    settings: &config::AppSettings,
    profiles: &[config::Profile],
) -> u64 {
    let generation = ANDROID_ENDPOINT_BYPASS_GENERATION.fetch_add(1, Ordering::SeqCst) + 1;
    ANDROID_ENDPOINT_BYPASS_REQUESTED.store(generation, Ordering::SeqCst);
    let settings = settings.clone();
    let profiles = profiles.to_vec();
    std::thread::spawn(move || {
        if ANDROID_ENDPOINT_BYPASS_GENERATION.load(Ordering::SeqCst) != generation {
            return;
        }
        let cidrs = profile_endpoint_bypasses(&profiles, Duration::from_secs(2));
        if ANDROID_ENDPOINT_BYPASS_GENERATION.load(Ordering::SeqCst) != generation {
            return;
        }
        if let Ok(mut cache) = ANDROID_ENDPOINT_BYPASSES.lock() {
            *cache = cidrs.clone();
        }
        apply_tunnel_options_with_bypass(&settings, &cidrs);
        *ANDROID_ENDPOINT_BYPASS_READY.lock().unwrap() = generation;
        ANDROID_ENDPOINT_BYPASS_READY_CV.notify_all();
    });
    generation
}

#[cfg(target_os = "android")]
fn wait_android_tunnel_bypasses(generation: u64, timeout: Duration) {
    if generation == 0 {
        return;
    }
    let deadline = Instant::now() + timeout;
    let mut ready = ANDROID_ENDPOINT_BYPASS_READY.lock().unwrap();
    while *ready < generation {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            break;
        }
        let (guard, wait) = ANDROID_ENDPOINT_BYPASS_READY_CV
            .wait_timeout(ready, left)
            .unwrap();
        ready = guard;
        if wait.timed_out() && *ready < generation {
            break;
        }
    }
}

#[cfg(target_os = "android")]
fn wait_android_tunnel_bypasses_current(timeout: Duration) {
    let generation = ANDROID_ENDPOINT_BYPASS_REQUESTED.load(Ordering::SeqCst);
    wait_android_tunnel_bypasses(generation, timeout);
}

/// Applies the OS proxy off the UI thread: `gsettings`/`netsh`/`networksetup`
/// are separate processes.
fn apply_system_proxy(ui: &AppWindow, logs: &LogBuffer, enabled: bool, socks: u16, http: u16) {
    let connected = ui.get_connected();
    let tunnel_full = CURRENT_STORE
        .lock()
        .ok()
        .and_then(|slot| slot.clone())
        .map(|store| {
            store
                .lock()
                .map(|guard| {
                    guard.settings.tunnel_mode && guard.settings.tunnel_routes.trim().is_empty()
                })
                .unwrap_or(false)
        })
        .unwrap_or(false);
    // Full TUN captures everything; an OS proxy pointing at this core's old
    // ports would only break apps. It must never be enabled while full tunnel
    // is connected, even if the preference is on.
    let should_enable = enabled && connected && !tunnel_full;
    let weak = ui.as_weak();
    let logs = logs.clone();
    std::thread::spawn(move || {
        if should_enable {
            if let Err(error) = system_proxy::enable(ProxySettings {
                socks_port: socks,
                http_port: http,
            }) {
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(ui) = weak.upgrade() {
                        push_log(&ui, &logs, format!("system proxy: {error}"));
                    }
                });
            }
        } else {
            let _ = system_proxy::disable();
        }
    });
}

fn disconnect_for_path_setting_change(ui: &AppWindow, logs: &LogBuffer, reason: &str) {
    if !(ui.get_connected() || ui.get_busy()) {
        return;
    }
    let store = CURRENT_STORE.lock().ok().and_then(|slot| slot.clone());
    let engine = ENGINE_HANDLE.lock().ok().and_then(|slot| slot.clone());
    let (Some(store), Some(engine)) = (store, engine) else {
        return;
    };
    push_log(
        ui,
        logs,
        format!("{reason}; disconnecting to apply the new network settings"),
    );
    stop_connection(ui, &store, &engine, logs);
}

static UPDATE_CHECK_STARTED: AtomicBool = AtomicBool::new(false);
const UPDATE_CHECK_INTERVAL: u64 = 2 * 3600;

#[derive(Clone)]
struct ReleaseAsset {
    name: String,
    url: String,
}

struct ReleaseInfo {
    version: String,
    html_url: String,
    assets: Vec<ReleaseAsset>,
}

enum UpdateCheck {
    Newer(String, String),
    Current,
    Failed,
}

/// Runs a staggered GitHub release check. Each installation gets one of 16
/// slots inside the 2-hour window, chosen by the last hex digit of its
/// persistent `x-hwid`, so the whole user base does not hit GitHub at once.
fn start_update_check(logs: LogBuffer) {
    if UPDATE_CHECK_STARTED.swap(true, Ordering::SeqCst) {
        return;
    }
    if cfg!(test)
        || std::env::var_os("BAMDAD_DISABLE_UPDATE_CHECK").is_some()
        || std::env::var_os("BAMDAD_PREVIEW_TUNNEL").is_some()
    {
        return;
    }
    std::thread::spawn(move || {
        let hwid = bamdad_core::device::hardware_id();
        let slot = hwid
            .chars()
            .rev()
            .find_map(|character| character.to_digit(16))
            .unwrap_or(0) as u64;
        let offset = slot * (UPDATE_CHECK_INTERVAL / 16);
        let path = paths::data_dir().join("update-check");
        let interval_end = |last: u64| last.saturating_add(UPDATE_CHECK_INTERVAL);
        let mut next = {
            let last = std::fs::read_to_string(&path)
                .ok()
                .and_then(|text| text.trim().parse::<u64>().ok())
                .unwrap_or(0);
            let now = unix_now();
            if last == 0 || interval_end(last) <= now {
                now.saturating_add(offset)
            } else {
                interval_end(last)
            }
        };
        push_log_via_current(
            &logs,
            format!(
                "update check: slot {} of 16, next in {} min",
                slot,
                next.saturating_sub(unix_now()) / 60
            ),
        );
        loop {
            loop {
                let now = unix_now();
                if now >= next {
                    break;
                }
                std::thread::sleep(Duration::from_secs((next - now).clamp(1, 60)));
            }
            run_update_check(logs.clone(), false);
            let checked = unix_now();
            let _ = std::fs::write(&path, checked.to_string());
            next = checked.saturating_add(UPDATE_CHECK_INTERVAL);
        }
    });
}

fn check_for_updates_async(logs: LogBuffer) {
    std::thread::spawn(move || run_update_check(logs, true));
}

fn run_update_check(logs: LogBuffer, manual: bool) {
    let result = match fetch_release() {
        Some(release) if version_is_newer(&release.version, env!("CARGO_PKG_VERSION")) => {
            UpdateCheck::Newer(release.version, release.html_url)
        }
        Some(_) => UpdateCheck::Current,
        None => UpdateCheck::Failed,
    };
    let _ = slint::invoke_from_event_loop(move || {
        let weak = CURRENT_UI.lock().unwrap().clone();
        let Some(ui) = weak.and_then(|weak| weak.upgrade()) else {
            return;
        };
        match result {
            UpdateCheck::Newer(version, url) => {
                let stale = UPDATE_DOWNLOAD
                    .lock()
                    .unwrap()
                    .as_ref()
                    .is_some_and(|record| record.version != version);
                if stale {
                    cancel_update_download();
                }
                ui.set_update_available(true);
                ui.set_update_version(version.as_str().into());
                ui.set_update_url(url.as_str().into());
                push_log(&ui, &logs, format!("update available: Bamdad {version}"));
                show_toast(&ui, format!("Bamdad {version} is available"), 2);
            }
            UpdateCheck::Current if manual => {
                push_log(&ui, &logs, "update check: Bamdad is up to date".to_string());
                show_toast(&ui, "Bamdad is up to date".to_string(), 2);
            }
            UpdateCheck::Failed if manual => {
                push_log(
                    &ui,
                    &logs,
                    "update check: could not reach GitHub".to_string(),
                );
                show_toast(&ui, "Could not check for updates".to_string(), 3);
            }
            _ => {}
        }
    });
}

fn push_log_via_current(logs: &LogBuffer, line: String) {
    let logs = logs.clone();
    let _ = slint::invoke_from_event_loop(move || {
        let weak = CURRENT_UI.lock().unwrap().clone();
        if let Some(ui) = weak.and_then(|weak| weak.upgrade()) {
            push_log(&ui, &logs, line);
        }
    });
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum UpdateProxy {
    Http(u16),
    Socks(u16),
    Direct,
}

impl UpdateProxy {
    fn label(self) -> String {
        match self {
            Self::Http(port) => format!("http proxy 127.0.0.1:{port}"),
            Self::Socks(port) => format!("socks5 proxy 127.0.0.1:{port}"),
            Self::Direct => "direct".to_string(),
        }
    }

    fn uri(self) -> Option<String> {
        match self {
            Self::Http(port) => Some(format!("http://127.0.0.1:{port}")),
            Self::Socks(port) => Some(format!("socks5h://127.0.0.1:{port}")),
            Self::Direct => None,
        }
    }
}

fn update_proxy_routes_for(
    proxy_active: bool,
    http_port: u16,
    socks_port: u16,
) -> Vec<UpdateProxy> {
    let mut routes = Vec::new();
    if proxy_active {
        if http_port > 0 {
            routes.push(UpdateProxy::Http(http_port));
        }
        if socks_port > 0 && socks_port != http_port {
            routes.push(UpdateProxy::Socks(socks_port));
        }
    }
    routes.push(UpdateProxy::Direct);
    routes
}

fn update_proxy_routes() -> Vec<UpdateProxy> {
    // Native Android tunnels carry the app's own sockets through the VpnService,
    // so a direct request already uses the tunnel. Proxy/sidecar connections
    // disallow the app from the VPN and expose local loopback inbounds instead.
    let http_port = ACTIVE_HTTP_PROXY_PORT.load(Ordering::Relaxed);
    let proxy_active = !NATIVE_TUNNEL_ACTIVE.load(Ordering::SeqCst) && http_port > 0;
    update_proxy_routes_for(
        proxy_active,
        http_port,
        VPN_SOCKS_PORT.load(Ordering::Relaxed),
    )
}

fn update_agent(
    timeout: Duration,
    connect_timeout: Option<Duration>,
    route: UpdateProxy,
) -> ureq::Agent {
    let mut builder = bamdad_core::http::agent_builder()
        .timeout_global(Some(timeout))
        .user_agent(bamdad_core::device::user_agent());
    if let Some(connect_timeout) = connect_timeout {
        builder = builder.timeout_connect(Some(connect_timeout));
    }
    if let Some(uri) = route.uri() {
        if let Ok(proxy) = ureq::Proxy::new(&uri) {
            builder = builder.proxy(Some(proxy));
        }
    }
    builder.build().new_agent()
}

fn fetch_release_result() -> Result<ReleaseInfo, String> {
    let mut errors = Vec::new();
    for route in update_proxy_routes() {
        let agent = update_agent(Duration::from_secs(20), None, route);
        let mut response = match agent
            .get("https://api.github.com/repos/mehrnet/bamdad/releases/latest")
            .header("Accept", "application/vnd.github+json")
            .call()
        {
            Ok(response) => response,
            Err(error) => {
                errors.push(format!("{}: {error}", route.label()));
                continue;
            }
        };
        let body = match response.body_mut().read_to_string() {
            Ok(body) => body,
            Err(error) => {
                errors.push(format!("{}: {error}", route.label()));
                continue;
            }
        };
        let value = match serde_json::from_str::<serde_json::Value>(&body) {
            Ok(value) => value,
            Err(error) => {
                errors.push(format!(
                    "{}: invalid release response: {error}",
                    route.label()
                ));
                continue;
            }
        };
        if let Some(release) = parse_release(&value) {
            return Ok(release);
        }
        errors.push(format!("{}: unexpected release response", route.label()));
    }
    Err(errors.join("; "))
}

fn fetch_release() -> Option<ReleaseInfo> {
    fetch_release_result().ok()
}

fn parse_release(value: &serde_json::Value) -> Option<ReleaseInfo> {
    let version = value
        .get("tag_name")?
        .as_str()?
        .trim()
        .trim_start_matches('v')
        .to_string();
    let html_url = value.get("html_url")?.as_str()?.to_string();
    if version.is_empty() || !html_url.starts_with("https://") {
        return None;
    }
    let assets = value
        .get("assets")?
        .as_array()?
        .iter()
        .filter_map(|asset| {
            Some(ReleaseAsset {
                name: asset.get("name")?.as_str()?.to_string(),
                url: asset.get("browser_download_url")?.as_str()?.to_string(),
            })
        })
        .collect();
    Some(ReleaseInfo {
        version,
        html_url,
        assets,
    })
}

fn version_is_newer(remote: &str, current: &str) -> bool {
    fn parts(value: &str) -> Vec<u64> {
        value
            .trim_start_matches('v')
            .split(|character: char| !character.is_ascii_digit())
            .filter(|part| !part.is_empty())
            .take(3)
            .map(|part| part.parse().unwrap_or(0))
            .collect()
    }
    let remote = parts(remote);
    let current = parts(current);
    for index in 0..3 {
        let remote = remote.get(index).copied().unwrap_or(0);
        let current = current.get(index).copied().unwrap_or(0);
        if remote != current {
            return remote > current;
        }
    }
    false
}

#[derive(Clone, serde::Serialize, serde::Deserialize)]
struct UpdateDownloadRecord {
    version: String,
    asset: String,
    url: String,
    sha256: String,
    html_url: String,
    total: u64,
    paused: bool,
    completed: bool,
}

static UPDATE_DOWNLOAD: Mutex<Option<UpdateDownloadRecord>> = Mutex::new(None);
static UPDATE_DOWNLOAD_PAUSED: AtomicBool = AtomicBool::new(false);
static UPDATE_DOWNLOAD_CANCELLED: AtomicBool = AtomicBool::new(false);
static UPDATE_DOWNLOAD_RUNNING: AtomicBool = AtomicBool::new(false);
/// True while release metadata/checksum preparation runs before the first
/// byte. Prevents repeated clicks from spawning parallel prepare threads.
static UPDATE_DOWNLOAD_STARTING: AtomicBool = AtomicBool::new(false);
/// Invalidates in-flight preparation when the user cancels or restarts.
static UPDATE_DOWNLOAD_GENERATION: AtomicU64 = AtomicU64::new(0);

fn update_download_path() -> std::path::PathBuf {
    paths::data_dir().join("update-download.json")
}

fn save_download_record(record: &Option<UpdateDownloadRecord>) {
    let path = update_download_path();
    match record {
        Some(record) => {
            if let Ok(text) = serde_json::to_string(record) {
                let _ = std::fs::write(path, text);
            }
        }
        None => {
            let _ = std::fs::remove_file(path);
        }
    }
}

fn load_download_record() -> Option<UpdateDownloadRecord> {
    std::fs::read_to_string(update_download_path())
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())
}

fn update_download_part_path(asset: &str) -> std::path::PathBuf {
    paths::data_dir()
        .join("updates")
        .join(format!("{asset}.part"))
}

fn update_download_final_path(asset: &str) -> std::path::PathBuf {
    paths::data_dir().join("updates").join(asset)
}

fn publish_download_ui(state: i32, progress: f32, text: String) {
    let _ = slint::invoke_from_event_loop(move || {
        let weak = CURRENT_UI.lock().unwrap().clone();
        if let Some(ui) = weak.and_then(|weak| weak.upgrade()) {
            ui.set_update_download_state(state);
            ui.set_update_download_progress(progress.clamp(0.0, 1.0));
            ui.set_update_download_text(text.into());
        }
    });
}

fn download_progress(downloaded: u64, total: u64) -> f32 {
    if total == 0 {
        0.0
    } else {
        (downloaded as f32 / total as f32).clamp(0.0, 1.0)
    }
}

fn download_progress_text(downloaded: u64, total: u64, prefix: &str) -> String {
    let prefix = crate::i18n::tr(prefix);
    if total > 0 {
        let percent = ((downloaded.min(total) as f64 / total as f64) * 100.0).round() as u32;
        let text = crate::i18n::tr_fmt(
            "{} / {} · {}%",
            &[
                &format_bytes(downloaded),
                &format_bytes(total),
                &percent.to_string(),
            ],
        );
        format!("{prefix}{text}")
    } else {
        let text = crate::i18n::tr_fmt("{} downloaded", &[&format_bytes(downloaded)]);
        format!("{prefix}{text}")
    }
}

fn start_update_download_async() {
    if UPDATE_DOWNLOAD_STARTING.swap(true, Ordering::SeqCst) {
        return;
    }
    let generation = UPDATE_DOWNLOAD_GENERATION.fetch_add(1, Ordering::SeqCst) + 1;
    UPDATE_DOWNLOAD_PAUSED.store(false, Ordering::SeqCst);
    UPDATE_DOWNLOAD_CANCELLED.store(false, Ordering::SeqCst);
    // Show progress feedback before the release/checksum fetch: a slow
    // network must not leave the button looking unclicked.
    publish_download_ui(1, 0.0, crate::i18n::tr("Starting download…"));
    std::thread::spawn(move || {
        let result = prepare_download();
        let _ = slint::invoke_from_event_loop(move || {
            if UPDATE_DOWNLOAD_GENERATION.load(Ordering::SeqCst) != generation {
                return;
            }
            UPDATE_DOWNLOAD_STARTING.store(false, Ordering::SeqCst);
            if UPDATE_DOWNLOAD_CANCELLED.load(Ordering::SeqCst) {
                return;
            }
            match result {
                Ok(record) => {
                    if let Some(old) = UPDATE_DOWNLOAD.lock().unwrap().as_ref() {
                        if old.version != record.version {
                            let _ = std::fs::remove_file(update_download_part_path(&old.asset));
                            let _ = std::fs::remove_file(update_download_final_path(&old.asset));
                        }
                    }
                    let paused = UPDATE_DOWNLOAD_PAUSED.load(Ordering::SeqCst);
                    let mut stored = record.clone();
                    stored.paused = paused;
                    *UPDATE_DOWNLOAD.lock().unwrap() = Some(stored.clone());
                    save_download_record(&Some(stored));
                    if paused {
                        publish_download_ui(
                            2,
                            0.0,
                            download_progress_text(0, record.total, "Paused · "),
                        );
                    } else {
                        publish_download_ui(1, 0.0, crate::i18n::tr("Starting download…"));
                        spawn_update_download_worker(record);
                    }
                }
                Err(message) => {
                    publish_download_ui(5, 0.0, message.clone());
                    update_notice(crate::i18n::tr_fmt("Update failed: {}", &[&message]), 3);
                }
            }
        });
    });
}

fn prepare_download() -> Result<UpdateDownloadRecord, String> {
    let release = fetch_release_result().map_err(|error| {
        crate::i18n::tr_fmt("could not read the latest release ({})", &[&error])
    })?;
    if !version_is_newer(&release.version, env!("CARGO_PKG_VERSION")) {
        return Err(crate::i18n::tr("Bamdad is already up to date"));
    }
    let asset_name = update_asset_name(&release.version)
        .ok_or_else(|| crate::i18n::tr("no update asset for this platform"))?;
    let asset = release
        .assets
        .iter()
        .find(|asset| asset.name == asset_name)
        .ok_or_else(|| crate::i18n::tr_fmt("release asset {} is missing", &[&asset_name]))?;
    let sums = release
        .assets
        .iter()
        .find(|asset| asset.name == "SHA256SUMS")
        .ok_or_else(|| crate::i18n::tr("release checksums are missing"))?;
    let checksums = download_string(&sums.url)?;
    let sha256 = checksum_for(&checksums, &asset.name)
        .ok_or_else(|| crate::i18n::tr_fmt("checksum for {} is missing", &[&asset.name]))?;
    let updates = paths::data_dir().join("updates");
    std::fs::create_dir_all(&updates).map_err(|error| error.to_string())?;
    Ok(UpdateDownloadRecord {
        version: release.version,
        asset: asset.name.clone(),
        url: asset.url.clone(),
        sha256,
        html_url: release.html_url,
        total: 0,
        paused: false,
        completed: false,
    })
}

fn spawn_update_download_worker(record: UpdateDownloadRecord) {
    if UPDATE_DOWNLOAD_RUNNING.swap(true, Ordering::SeqCst) {
        return;
    }
    std::thread::spawn(move || {
        run_update_download_worker(record);
        UPDATE_DOWNLOAD_RUNNING.store(false, Ordering::SeqCst);
    });
}

fn open_update_request(
    url: &str,
    downloaded: u64,
) -> Result<ureq::http::Response<ureq::Body>, String> {
    let mut errors = Vec::new();
    for route in update_proxy_routes() {
        let agent = update_agent(
            Duration::from_secs(900),
            Some(Duration::from_secs(20)),
            route,
        );
        let mut request = agent.get(url);
        let range = format!("bytes={downloaded}-");
        if downloaded > 0 {
            request = request.header("Range", &range);
        }
        match request.call() {
            Ok(response) => {
                let status = response.status().as_u16();
                if status == 200 || status == 206 {
                    return Ok(response);
                }
                errors.push(format!("{}: server returned HTTP {status}", route.label()));
            }
            Err(error) => errors.push(format!("{}: connection failed: {error}", route.label())),
        }
    }
    Err(errors.join("; "))
}

fn run_update_download_worker(mut record: UpdateDownloadRecord) {
    let part = update_download_part_path(&record.asset);
    let final_path = update_download_final_path(&record.asset);
    if let Some(parent) = part.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let mut downloaded = std::fs::metadata(&part).map(|meta| meta.len()).unwrap_or(0);
    let mut total = record.total;
    if total > 0 && downloaded > total {
        let _ = std::fs::remove_file(&part);
        downloaded = 0;
    }
    let mut last_emit = Instant::now()
        .checked_sub(Duration::from_secs(1))
        .unwrap_or_else(Instant::now);
    let mut attempts = 0u32;
    const MAX_ATTEMPTS: u32 = 6;

    loop {
        if UPDATE_DOWNLOAD_CANCELLED.load(Ordering::SeqCst) {
            let _ = std::fs::remove_file(&part);
            return;
        }
        if UPDATE_DOWNLOAD_PAUSED.load(Ordering::SeqCst) {
            record.paused = true;
            record.total = total;
            *UPDATE_DOWNLOAD.lock().unwrap() = Some(record.clone());
            save_download_record(&Some(record.clone()));
            publish_download_ui(
                2,
                download_progress(downloaded, total),
                download_progress_text(downloaded, total, "Paused · "),
            );
            while UPDATE_DOWNLOAD_PAUSED.load(Ordering::SeqCst)
                && !UPDATE_DOWNLOAD_CANCELLED.load(Ordering::SeqCst)
            {
                std::thread::sleep(Duration::from_millis(150));
            }
            if UPDATE_DOWNLOAD_CANCELLED.load(Ordering::SeqCst) {
                let _ = std::fs::remove_file(&part);
                return;
            }
            record.paused = false;
            *UPDATE_DOWNLOAD.lock().unwrap() = Some(record.clone());
            save_download_record(&Some(record.clone()));
            publish_download_ui(
                1,
                download_progress(downloaded, total),
                download_progress_text(downloaded, total, ""),
            );
            continue;
        }

        let failure = match open_update_request(&record.url, downloaded) {
            Err(error) => Some(error),
            Ok(response) => {
                let status = response.status().as_u16();
                if status != 200 && status != 206 {
                    Some(format!("server returned HTTP {status}"))
                } else {
                    if status == 200 {
                        downloaded = 0;
                    }
                    let response_total = if status == 206 {
                        response_header(&response, "Content-Range")
                            .and_then(|value| value.rsplit('/').next())
                            .and_then(|value| value.trim().parse::<u64>().ok())
                            .unwrap_or(0)
                    } else {
                        response_header(&response, "Content-Length")
                            .and_then(|value| value.trim().parse::<u64>().ok())
                            .unwrap_or(0)
                    };
                    if response_total > 0 {
                        total = response_total;
                        record.total = total;
                    }
                    let mut file = match std::fs::OpenOptions::new()
                        .create(true)
                        .read(true)
                        .write(true)
                        .open(&part)
                    {
                        Ok(file) => file,
                        Err(error) => {
                            publish_download_ui(
                                5,
                                0.0,
                                crate::i18n::tr_fmt(
                                    "Could not save update: {}",
                                    &[&error.to_string()],
                                ),
                            );
                            return;
                        }
                    };
                    use std::io::{Seek, SeekFrom, Write};
                    let seek_result = if status == 200 {
                        file.set_len(0).and_then(|_| file.seek(SeekFrom::Start(0)))
                    } else {
                        file.seek(SeekFrom::Start(downloaded))
                    };
                    if let Err(error) = seek_result {
                        publish_download_ui(
                            5,
                            0.0,
                            crate::i18n::tr_fmt("Could not save update: {}", &[&error.to_string()]),
                        );
                        return;
                    }
                    let mut reader = response.into_body().into_reader();
                    let mut buffer = [0u8; 64 * 1024];
                    let mut read_error = None;
                    loop {
                        if UPDATE_DOWNLOAD_CANCELLED.load(Ordering::SeqCst) {
                            let _ = std::fs::remove_file(&part);
                            return;
                        }
                        if UPDATE_DOWNLOAD_PAUSED.load(Ordering::SeqCst) {
                            break;
                        }
                        match std::io::Read::read(&mut reader, &mut buffer) {
                            Ok(0) => break,
                            Ok(read) => {
                                if let Err(error) = file.write_all(&buffer[..read]) {
                                    read_error = Some(format!("write failed: {error}"));
                                    break;
                                }
                                downloaded = downloaded.saturating_add(read as u64);
                                attempts = 0;
                                if last_emit.elapsed() >= Duration::from_millis(100) {
                                    last_emit = Instant::now();
                                    publish_download_ui(
                                        1,
                                        download_progress(downloaded, total),
                                        download_progress_text(downloaded, total, ""),
                                    );
                                }
                            }
                            Err(error) => {
                                read_error = Some(format!("connection dropped: {error}"));
                                break;
                            }
                        }
                    }
                    drop(file);
                    if UPDATE_DOWNLOAD_PAUSED.load(Ordering::SeqCst)
                        || UPDATE_DOWNLOAD_CANCELLED.load(Ordering::SeqCst)
                    {
                        continue;
                    }
                    if let Some(error) = read_error {
                        Some(error)
                    } else if total > 0 && downloaded < total {
                        Some("connection closed before the download finished".to_string())
                    } else {
                        None
                    }
                }
            }
        };

        if let Some(reason) = failure {
            if UPDATE_DOWNLOAD_CANCELLED.load(Ordering::SeqCst) {
                let _ = std::fs::remove_file(&part);
                return;
            }
            if UPDATE_DOWNLOAD_PAUSED.load(Ordering::SeqCst) {
                continue;
            }
            attempts += 1;
            if attempts > MAX_ATTEMPTS {
                record.paused = false;
                save_download_record(&Some(record.clone()));
                publish_download_ui(
                    5,
                    download_progress(downloaded, total),
                    crate::i18n::tr_fmt("{}. Retry or cancel.", &[&reason]),
                );
                return;
            }
            let wait = (1u64 << attempts.min(5)).min(30);
            publish_download_ui(
                1,
                download_progress(downloaded, total),
                crate::i18n::tr_fmt(
                    "Retrying in {}s · {}",
                    &[
                        &wait.to_string(),
                        &download_progress_text(downloaded, total, ""),
                    ],
                ),
            );
            for _ in 0..(wait * 4) {
                if UPDATE_DOWNLOAD_CANCELLED.load(Ordering::SeqCst) {
                    let _ = std::fs::remove_file(&part);
                    return;
                }
                if UPDATE_DOWNLOAD_PAUSED.load(Ordering::SeqCst) {
                    break;
                }
                std::thread::sleep(Duration::from_millis(250));
            }
            continue;
        }

        // Complete: verify before exposing the installer.
        publish_download_ui(3, 1.0, crate::i18n::tr("Verifying update…"));
        let actual = sha256_file(&part).unwrap_or_default();
        if !actual.eq_ignore_ascii_case(&record.sha256) || actual.is_empty() {
            let _ = std::fs::remove_file(&part);
            publish_download_ui(
                5,
                0.0,
                crate::i18n::tr("Checksum verification failed. Retry or cancel."),
            );
            return;
        }
        if let Err(error) = std::fs::rename(&part, &final_path) {
            publish_download_ui(
                5,
                0.0,
                crate::i18n::tr_fmt("Could not save update: {}", &[&error.to_string()]),
            );
            return;
        }
        record.completed = true;
        record.paused = false;
        record.total = downloaded;
        *UPDATE_DOWNLOAD.lock().unwrap() = Some(record.clone());
        save_download_record(&Some(record.clone()));
        publish_download_ui(4, 1.0, crate::i18n::tr("Ready to install"));
        return;
    }
}

fn pause_update_download() {
    UPDATE_DOWNLOAD_PAUSED.store(true, Ordering::SeqCst);
    let record = UPDATE_DOWNLOAD.lock().unwrap().clone();
    if let Some(mut record) = record {
        record.paused = true;
        let part = update_download_part_path(&record.asset);
        let downloaded = std::fs::metadata(&part).map(|meta| meta.len()).unwrap_or(0);
        *UPDATE_DOWNLOAD.lock().unwrap() = Some(record.clone());
        save_download_record(&Some(record.clone()));
        publish_download_ui(
            2,
            download_progress(downloaded, record.total),
            download_progress_text(downloaded, record.total, "Paused · "),
        );
    } else if UPDATE_DOWNLOAD_STARTING.load(Ordering::SeqCst) {
        publish_download_ui(2, 0.0, crate::i18n::tr("Paused"));
    }
}

fn resume_update_download_async() {
    let record = UPDATE_DOWNLOAD
        .lock()
        .unwrap()
        .clone()
        .or_else(load_download_record);
    let Some(mut record) = record else {
        if UPDATE_DOWNLOAD_STARTING.load(Ordering::SeqCst) {
            UPDATE_DOWNLOAD_PAUSED.store(false, Ordering::SeqCst);
            UPDATE_DOWNLOAD_CANCELLED.store(false, Ordering::SeqCst);
            publish_download_ui(1, 0.0, crate::i18n::tr("Starting download…"));
        }
        return;
    };
    if record.completed {
        publish_download_ui(4, 1.0, crate::i18n::tr("Ready to install"));
        return;
    }
    record.paused = false;
    UPDATE_DOWNLOAD_PAUSED.store(false, Ordering::SeqCst);
    UPDATE_DOWNLOAD_CANCELLED.store(false, Ordering::SeqCst);
    *UPDATE_DOWNLOAD.lock().unwrap() = Some(record.clone());
    save_download_record(&Some(record.clone()));
    let part = update_download_part_path(&record.asset);
    let downloaded = std::fs::metadata(&part).map(|meta| meta.len()).unwrap_or(0);
    publish_download_ui(
        1,
        download_progress(downloaded, record.total),
        download_progress_text(downloaded, record.total, ""),
    );
    spawn_update_download_worker(record);
}

fn cancel_update_download() {
    UPDATE_DOWNLOAD_GENERATION.fetch_add(1, Ordering::SeqCst);
    UPDATE_DOWNLOAD_STARTING.store(false, Ordering::SeqCst);
    UPDATE_DOWNLOAD_CANCELLED.store(true, Ordering::SeqCst);
    UPDATE_DOWNLOAD_PAUSED.store(true, Ordering::SeqCst);
    let record = UPDATE_DOWNLOAD
        .lock()
        .unwrap()
        .take()
        .or_else(load_download_record);
    if let Some(record) = record {
        let _ = std::fs::remove_file(update_download_part_path(&record.asset));
        let _ = std::fs::remove_file(update_download_final_path(&record.asset));
    }
    save_download_record(&None);
    publish_download_ui(0, 0.0, String::new());
}

fn install_update_async(logs: LogBuffer, engine: EngineHandle, store: Arc<Mutex<Store>>) {
    let _ = &store;
    #[cfg(target_os = "android")]
    let _ = &engine;
    std::thread::spawn(move || {
        let record = UPDATE_DOWNLOAD
            .lock()
            .unwrap()
            .clone()
            .or_else(load_download_record);
        let result = match record {
            Some(record) if record.completed => {
                let path = update_download_final_path(&record.asset);
                if path.is_file() {
                    update_notice(
                        {
                            #[cfg(target_os = "android")]
                            {
                                crate::i18n::tr_fmt(
                                    "Opening installer for Bamdad {}",
                                    &[&record.version],
                                )
                            }
                            #[cfg(not(target_os = "android"))]
                            {
                                crate::i18n::tr_fmt(
                                    "Preparing update to Bamdad {}…",
                                    &[&record.version],
                                )
                            }
                        },
                        1,
                    );
                    #[cfg(target_os = "android")]
                    {
                        open_installer(&path, &record.version)
                    }
                    #[cfg(not(target_os = "android"))]
                    {
                        prepare_desktop_update(&engine, &logs, &record.version);
                        crate::updater::apply(&path, &record.version)
                    }
                } else {
                    Err(crate::i18n::tr("the downloaded update file is missing"))
                }
            }
            Some(_) => Err(crate::i18n::tr("the download is not finished yet")),
            None => Err(crate::i18n::tr("there is no downloaded update")),
        };
        let _ = slint::invoke_from_event_loop(move || {
            let weak = CURRENT_UI.lock().unwrap().clone();
            let Some(ui) = weak.and_then(|weak| weak.upgrade()) else {
                return;
            };
            match result {
                Ok(message) => {
                    push_log(&ui, &logs, format!("update install: {message}"));
                    show_toast(&ui, message, 2);
                    #[cfg(not(target_os = "android"))]
                    {
                        let _ = ui.window().hide();
                        slint::quit_event_loop().ok();
                    }
                }
                Err(message) => {
                    push_log(&ui, &logs, format!("update install failed: {message}"));
                    show_toast(
                        &ui,
                        crate::i18n::tr_fmt("Update failed: {}", &[&message]),
                        3,
                    );
                }
            }
        });
    });
}

/// First call before spawning the platform updater helper on desktop:
/// gracefully stop the active core/sidecar and privileged tunnel, restore the
/// OS proxy/DNS, and flush persistent state. The detached helper then waits for
/// this process to exit before replacing any binaries.
#[cfg(not(target_os = "android"))]
fn prepare_desktop_update(engine: &EngineHandle, logs: &LogBuffer, version: &str) {
    cancel_reconnect();
    push_log_via_current(
        logs,
        format!("preparing update to {version}: stopping connection"),
    );
    crate::persist::flush();
    let tun_stopped = std::panic::catch_unwind(|| crate::desktop_tun::stop()).is_ok();
    if !tun_stopped {
        push_log_via_current(
            logs,
            "update: tunnel helper stop reported an error".to_string(),
        );
    }
    let engine_stopped = engine.stop_and_wait(Duration::from_secs(8));
    if !engine_stopped {
        push_log_via_current(
            logs,
            "update: core did not stop before the timeout".to_string(),
        );
    }
    let _ = bamdad_core::system_proxy::disable();
    crate::persist::flush();
    std::thread::sleep(Duration::from_millis(150));
}

fn report_update_result(ui: &AppWindow, logs: &LogBuffer) {
    #[cfg(not(target_os = "android"))]
    if let Some(result) = crate::updater::take_result() {
        if let Some(version) = result.strip_prefix("ok ").map(str::trim) {
            push_log(ui, logs, format!("update completed: Bamdad {version}"));
            show_toast(
                ui,
                crate::i18n::tr_fmt("Updated to Bamdad {}", &[&version]),
                2,
            );
        } else if let Some(reason) = result.strip_prefix("failed ").map(str::trim) {
            push_log(ui, logs, format!("update failed: {reason}"));
            show_toast(
                ui,
                crate::i18n::tr("Update failed; previous version restored"),
                3,
            );
        }
    }
    #[cfg(target_os = "android")]
    let _ = (ui, logs);
}

fn restore_update_download(ui: &AppWindow, logs: LogBuffer) {
    let Some(record) = load_download_record() else {
        return;
    };
    if !version_is_newer(&record.version, env!("CARGO_PKG_VERSION")) {
        let _ = std::fs::remove_file(update_download_part_path(&record.asset));
        let _ = std::fs::remove_file(update_download_final_path(&record.asset));
        save_download_record(&None);
        return;
    }
    *UPDATE_DOWNLOAD.lock().unwrap() = Some(record.clone());
    ui.set_update_available(true);
    ui.set_update_version(record.version.as_str().into());
    ui.set_update_url(record.html_url.as_str().into());
    if record.completed {
        ui.set_update_download_state(4);
        ui.set_update_download_progress(1.0);
        ui.set_update_download_text(crate::i18n::tr("Ready to install").into());
    } else if record.paused {
        let part = update_download_part_path(&record.asset);
        let downloaded = std::fs::metadata(&part).map(|meta| meta.len()).unwrap_or(0);
        ui.set_update_download_state(2);
        ui.set_update_download_progress(download_progress(downloaded, record.total));
        ui.set_update_download_text(
            download_progress_text(downloaded, record.total, "Paused · ").into(),
        );
    } else {
        let part = update_download_part_path(&record.asset);
        let downloaded = std::fs::metadata(&part).map(|meta| meta.len()).unwrap_or(0);
        ui.set_update_download_state(1);
        ui.set_update_download_progress(download_progress(downloaded, record.total));
        ui.set_update_download_text(download_progress_text(downloaded, record.total, "").into());
        push_log(
            &ui,
            &logs,
            "resuming background update download".to_string(),
        );
        UPDATE_DOWNLOAD_PAUSED.store(false, Ordering::SeqCst);
        UPDATE_DOWNLOAD_CANCELLED.store(false, Ordering::SeqCst);
        spawn_update_download_worker(record);
    }
}

fn update_notice(text: String, tone: i32) {
    let _ = slint::invoke_from_event_loop(move || {
        let weak = CURRENT_UI.lock().unwrap().clone();
        if let Some(ui) = weak.and_then(|weak| weak.upgrade()) {
            show_toast(&ui, text, tone);
        }
    });
}

#[cfg(target_os = "android")]
fn update_asset_name(version: &str) -> Option<String> {
    let arch = std::env::consts::ARCH;
    let suffix = format!(
        "android-{}.apk",
        if arch == "aarch64" { "arm64" } else { arch }
    );
    Some(format!("bamdad-{version}-{suffix}"))
}

#[cfg(not(target_os = "android"))]
fn update_asset_name(version: &str) -> Option<String> {
    crate::updater::asset_name(version)
}

fn download_string(url: &str) -> Result<String, String> {
    let mut errors = Vec::new();
    for route in update_proxy_routes() {
        let agent = update_agent(Duration::from_secs(30), None, route);
        match agent.get(url).call() {
            Ok(mut response) => match response.body_mut().read_to_string() {
                Ok(body) => return Ok(body),
                Err(error) => errors.push(format!("{}: {error}", route.label())),
            },
            Err(error) => errors.push(format!("{}: {error}", route.label())),
        }
    }
    Err(errors.join("; "))
}

fn checksum_for(checksums: &str, name: &str) -> Option<String> {
    checksums.lines().find_map(|line| {
        let mut fields = line.split_whitespace();
        let hash = fields.next()?;
        let file = fields.next()?.trim_start_matches('*');
        (file == name).then(|| hash.to_string())
    })
}

#[cfg(target_os = "android")]
fn open_installer(path: &std::path::Path, version: &str) -> Result<String, String> {
    crate::android::install_update(path)?;
    Ok(format!(
        "Bamdad {version} downloaded; confirm the Android package installer."
    ))
}

fn sha256_file(path: &std::path::Path) -> Result<String, String> {
    use std::io::Read;
    let mut file = std::fs::File::open(path).map_err(|error| error.to_string())?;
    let mut hasher = Sha256::new();
    let mut buffer = [0u8; 64 * 1024];
    loop {
        let read = file.read(&mut buffer).map_err(|error| error.to_string())?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    Ok(hasher.finish_hex())
}

struct Sha256 {
    state: [u32; 8],
    block: [u8; 64],
    block_len: usize,
    len: u64,
}

impl Sha256 {
    fn new() -> Self {
        Self {
            state: [
                0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
                0x5be0cd19,
            ],
            block: [0; 64],
            block_len: 0,
            len: 0,
        }
    }

    fn update(&mut self, mut data: &[u8]) {
        self.len = self.len.wrapping_add(data.len() as u64);
        if self.block_len > 0 {
            let take = (64 - self.block_len).min(data.len());
            self.block[self.block_len..self.block_len + take].copy_from_slice(&data[..take]);
            self.block_len += take;
            data = &data[take..];
            if self.block_len == 64 {
                self.compress();
                self.block_len = 0;
            }
        }
        while data.len() >= 64 {
            self.block.copy_from_slice(&data[..64]);
            self.compress();
            data = &data[64..];
        }
        if !data.is_empty() {
            self.block[..data.len()].copy_from_slice(data);
            self.block_len = data.len();
        }
    }

    fn finish_hex(mut self) -> String {
        let bit_len = self.len.wrapping_mul(8);
        self.block[self.block_len] = 0x80;
        self.block_len += 1;
        if self.block_len > 56 {
            for byte in &mut self.block[self.block_len..] {
                *byte = 0;
            }
            self.compress();
            self.block_len = 0;
        }
        for byte in &mut self.block[self.block_len..56] {
            *byte = 0;
        }
        self.block[56..64].copy_from_slice(&bit_len.to_be_bytes());
        self.compress();
        let mut out = String::with_capacity(64);
        for word in self.state {
            out.push_str(&format!("{word:08x}"));
        }
        out
    }

    fn compress(&mut self) {
        const K: [u32; 64] = [
            0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
            0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
            0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
            0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
            0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
            0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
            0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
            0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
            0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
            0xc67178f2,
        ];
        let mut w = [0u32; 64];
        for index in 0..16 {
            w[index] = u32::from_be_bytes([
                self.block[index * 4],
                self.block[index * 4 + 1],
                self.block[index * 4 + 2],
                self.block[index * 4 + 3],
            ]);
        }
        for index in 16..64 {
            let s0 = w[index - 15].rotate_right(7)
                ^ w[index - 15].rotate_right(18)
                ^ (w[index - 15] >> 3);
            let s1 = w[index - 2].rotate_right(17)
                ^ w[index - 2].rotate_right(19)
                ^ (w[index - 2] >> 10);
            w[index] = w[index - 16]
                .wrapping_add(s0)
                .wrapping_add(w[index - 7])
                .wrapping_add(s1);
        }
        let mut a = self.state[0];
        let mut b = self.state[1];
        let mut c = self.state[2];
        let mut d = self.state[3];
        let mut e = self.state[4];
        let mut f = self.state[5];
        let mut g = self.state[6];
        let mut h = self.state[7];
        for index in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ (!e & g);
            let temp1 = h
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[index])
                .wrapping_add(w[index]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = s0.wrapping_add(maj);
            h = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }
        self.state[0] = self.state[0].wrapping_add(a);
        self.state[1] = self.state[1].wrapping_add(b);
        self.state[2] = self.state[2].wrapping_add(c);
        self.state[3] = self.state[3].wrapping_add(d);
        self.state[4] = self.state[4].wrapping_add(e);
        self.state[5] = self.state[5].wrapping_add(f);
        self.state[6] = self.state[6].wrapping_add(g);
        self.state[7] = self.state[7].wrapping_add(h);
    }
}

fn normalize_text_scale(value: &str) -> &'static str {
    match value {
        "large" => "large",
        "xlarge" => "xlarge",
        _ => "default",
    }
}

fn text_scale_factor(value: &str) -> f32 {
    match normalize_text_scale(value) {
        "large" => 1.15,
        "xlarge" => 1.3,
        _ => 1.0,
    }
}

fn apply_font_scale(ui: &AppWindow, text_scale: &str) {
    let text_scale = normalize_text_scale(text_scale);
    #[cfg(target_os = "android")]
    let base = crate::android::font_scale();
    #[cfg(not(target_os = "android"))]
    let base = 1.0;
    let scale = (base * text_scale_factor(text_scale)).clamp(0.85, 1.5);
    ui.set_text_scale(text_scale.into());
    ui.set_font_scale(scale);
}

/// Follow OS locale changes while the language preference is `system`.
/// Windows/macOS expose the preferred UI languages through OS APIs, so poll
/// them cheaply; Linux reads the process locale environment (which normally
/// only changes on restart). Android notifies us from onConfigurationChanged.
#[cfg(not(target_os = "android"))]
fn start_locale_watch(weak: Weak<AppWindow>, store: Arc<Mutex<Store>>) {
    std::thread::spawn(move || {
        let mut last = crate::i18n::system_locales();
        loop {
            std::thread::sleep(Duration::from_secs(2));
            let current = crate::i18n::system_locales();
            if current == last {
                continue;
            }
            last = current;
            let preference = store
                .lock()
                .ok()
                .map(|guard| guard.settings.language.clone())
                .unwrap_or_default();
            if crate::i18n::normalize_preference(&preference) != crate::i18n::SYSTEM_LANGUAGE {
                continue;
            }
            let weak = weak.clone();
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(ui) = weak.upgrade() {
                    crate::i18n::apply_preference(&ui, crate::i18n::SYSTEM_LANGUAGE);
                    refresh_language_models(&ui);
                }
            });
        }
    });
}

#[cfg(target_os = "android")]
fn start_locale_watch(_weak: Weak<AppWindow>, _store: Arc<Mutex<Store>>) {}

/// Called from Android MainActivity.onConfigurationChanged.
pub(crate) fn system_locale_changed() {
    let _ = slint::invoke_from_event_loop(|| {
        let weak = CURRENT_UI.lock().unwrap().clone();
        if let Some(ui) = weak.and_then(|weak| weak.upgrade()) {
            if crate::i18n::preference_is_system() {
                crate::i18n::apply_preference(&ui, crate::i18n::SYSTEM_LANGUAGE);
                refresh_language_models(&ui);
            }
        }
    });
}

fn seed(ui: &AppWindow, store: &Arc<Mutex<Store>>, pings: &PingState) {
    let store = store.lock().unwrap();
    sync_dns_cache_settings(&store.settings);

    // Open the group that owns the saved selection so the first paint shows
    // the selected config instead of a collapsed subscription row.
    if let Some(group) = store
        .selected_id
        .as_deref()
        .and_then(|id| store.profiles.iter().find(|profile| profile.id == id))
        .map(|profile| profile.group_key())
    {
        GROUP_STATE.with(|state| {
            state.borrow_mut().insert(group, true);
        });
    }

    publish_groups(&ui, &store, pings);
    ui.set_selected_id(store.selected_id.clone().unwrap_or_default().into());
    ui.set_mobile(cfg!(target_os = "android"));
    ui.set_total_down_text("0 B".into());
    ui.set_total_up_text("0 B".into());
    ui.set_socks_port(store.settings.socks_port.to_string().into());
    ui.set_http_port(store.settings.http_port.to_string().into());
    ui.set_reconnect_attempts(store.settings.reconnect_attempts.to_string().into());
    ui.set_reconnect_max_delay(store.settings.reconnect_max_delay_secs.to_string().into());
    ui.set_dns_cache_enabled(store.settings.dns_cache_enabled);
    ui.set_dns_cache_ttl(store.settings.dns_cache_ttl_secs.to_string().into());
    ui.set_system_proxy(store.settings.system_proxy);
    ui.set_kill_switch(store.settings.kill_switch);
    ui.set_custom_dns(store.settings.custom_dns.clone().into());
    ui.set_subscription_ua(store.settings.subscription_ua.clone().into());
    ui.set_subscription_ua_default(config::default_subscription_user_agent().into());
    ui.set_compact_layout(store.settings.compact_layout);
    ui.set_custom_csd(store.settings.custom_csd);
    ui.set_bypass_cidrs(store.settings.bypass_cidrs.clone().into());
    ui.set_bypass_ir(bypasses_country(&store.settings, "IR"));
    ui.set_bypass_cn(bypasses_country(&store.settings, "CN"));
    ui.set_bypass_ru(bypasses_country(&store.settings, "RU"));
    ui.set_allow_lan(store.settings.allow_lan);
    ui.set_split_mode(store.settings.split_mode.clone().into());
    ui.set_split_apps_text(store.settings.split_apps.join(", ").into());
    #[cfg(target_os = "android")]
    {
        let csv = store.settings.split_apps.join(", ");
        if !csv.is_empty() {
            let weak = ui.as_weak();
            std::thread::spawn(move || {
                if let Some(details) = crate::app_details(&csv) {
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(ui) = weak.upgrade() {
                            let apps = split_apps_from_details(&details);
                            let summary = split_apps_summary(&apps);
                            let width = f32::from_bits(SPLIT_ICONS_WIDTH.load(Ordering::SeqCst));
                            update_split_strip(&ui, &apps, width);
                            ui.set_split_apps(ModelRc::new(VecModel::from(apps)));
                            ui.set_split_apps_summary(summary.into());
                        }
                    });
                }
            });
        }
    }
    KILL_SWITCH.store(store.settings.kill_switch, Ordering::SeqCst);
    apply_tunnel_options(&store.settings, &store.profiles);
    ui.set_theme_mode(store.settings.theme.clone().into());
    apply_theme(ui, &store.settings.theme, &store.settings.accent);
    ui.set_language(crate::i18n::normalize_preference(&store.settings.language).into());
    ui.set_text_scale(normalize_text_scale(&store.settings.text_scale).into());
    let languages = crate::i18n::available_languages()
        .into_iter()
        .map(|(code, name)| LanguageOption {
            code: code.into(),
            name: name.into(),
        })
        .collect::<Vec<_>>();
    ui.set_languages(ModelRc::new(VecModel::from(languages)));
    #[cfg(target_os = "android")]
    crate::android::apply_launcher_accent(&store.settings.accent);
    let active_profile = store
        .selected_profile()
        .map(|profile| profile.name.clone())
        .unwrap_or_default();
    ui.set_active_profile(active_profile.clone().into());
    set_active_profile_name(&active_profile);
    ui.set_app_version(env!("CARGO_PKG_VERSION").into());
    // Version probes spawn helper executables / load native libraries. They
    // are only needed on the About/Settings screens, so keep them off the
    // startup UI thread instead of stalling the first frame.
    ui.set_xray_version("checking…".into());
    ui.set_singbox_version("checking…".into());
    #[cfg(target_os = "android")]
    {
        ui.set_wireguard_version("checking…".into());
        ui.set_openvpn_version("checking…".into());
    }
    #[cfg(not(target_os = "android"))]
    {
        ui.set_wireguard_version(
            if binary::resolve_desktop_wg().is_some() {
                "bundled"
            } else {
                "not installed"
            }
            .into(),
        );
        ui.set_openvpn_version(
            if binary::resolve_desktop_ovpn().is_some() {
                "OpenVPN 3 · bundled"
            } else {
                "not installed"
            }
            .into(),
        );
    }
    spawn_version_metadata(ui.as_weak());
}

fn spawn_version_metadata(weak: Weak<AppWindow>) {
    std::thread::spawn(move || {
        // Query each core once: every call starts a console process, and four
        // of them made Windows flash several terminal windows at launch.
        let xray_version = core_version_name(CoreKind::Xray);
        let singbox_version = core_version_name(CoreKind::SingBox);
        #[cfg(target_os = "android")]
        let (wireguard_version, openvpn_version) = (
            crate::android_wireguard_version(),
            crate::android_openvpn_version(),
        );
        let licenses = crate::licenses::rows(
            env!("CARGO_PKG_VERSION"),
            &xray_version,
            &singbox_version,
        );
        let _ = slint::invoke_from_event_loop(move || {
            let Some(ui) = weak.upgrade() else { return };
            ui.set_xray_version(xray_version.into());
            ui.set_singbox_version(singbox_version.into());
            #[cfg(target_os = "android")]
            {
                ui.set_wireguard_version(wireguard_version.into());
                ui.set_openvpn_version(openvpn_version.into());
            }
            ui.set_licenses(ModelRc::new(VecModel::from(licenses)));
        });
    });
}

fn short_version(text: &str) -> String {
    text.split_whitespace()
        .find(|part| part.chars().next().is_some_and(|ch| ch.is_ascii_digit()))
        .map(|part| {
            part.trim_matches(|ch: char| !(ch.is_ascii_alphanumeric() || ch == '.' || ch == '-'))
                .to_string()
        })
        .unwrap_or_else(|| text.to_string())
}

fn core_version_name(kind: CoreKind) -> String {
    use std::sync::OnceLock;
    static XRAY: OnceLock<String> = OnceLock::new();
    static SINGBOX: OnceLock<String> = OnceLock::new();

    let cached = match kind {
        CoreKind::Xray => &XRAY,
        CoreKind::SingBox => &SINGBOX,
    };
    cached
        .get_or_init(|| match binary::resolve_kind(kind) {
            Some(path) => match binary::version(&path) {
                Ok(version) => short_version(&version),
                Err(error) => format!("error ({error})"),
            },
            None => "not installed".to_string(),
        })
        .clone()
}

thread_local! {
    static GROUP_STATE: RefCell<HashMap<String, bool>> = RefCell::new(HashMap::new());
}

/// Fold decorative Unicode (mathematical alphanumerics and fullwidth forms) to
/// ASCII for display. System fonts often lack these glyphs and show boxes.
/// Superscripts such as `²` are kept as-is. Other scripts are left untouched.
fn display_name(name: &str) -> String {
    use unicode_normalization::UnicodeNormalization;

    let mut out = String::new();
    for ch in name.chars() {
        let code = ch as u32;
        if matches!(
            code,
            0x061C | 0x200E | 0x200F | 0x202A..=0x202E | 0x2066..=0x2069 | 0xFEFF
        ) {
            // Directional controls have no glyph but can still confuse a
            // renderer's bidi run measurement. Drop them from the display
            // copy; ZWNJ/ZWJ are kept because Farsi and emoji use them.
            continue;
        }
        if (0xFF00..=0xFFEF).contains(&code) {
            // NFKD maps math/fullwidth letters to ASCII.
            out.extend(ch.to_string().nfkd());
        } else {
            out.push(ch);
        }
    }
    out
}

fn is_arabic_char(character: char) -> bool {
    matches!(
        character as u32,
        0x0590..=0x05FF
            | 0x0600..=0x06FF
            | 0x0750..=0x077F
            | 0x08A0..=0x08FF
            | 0xFB50..=0xFDFF
            | 0xFE70..=0xFEFF
    )
}

fn is_rtl_name(name: &str) -> bool {
    name.chars()
        .find(|character| character.is_alphabetic())
        .is_some_and(is_arabic_char)
}

fn uses_math_alphanumerics(name: &str) -> bool {
    name.chars().any(|character| {
        let code = character as u32;
        (0x1D400..=0x1D7FF).contains(&code) || (0x2100..=0x214F).contains(&code)
    })
}

/// Select the bundled font that should render a display name. Relying on
/// fallback alone lets system fonts with broad coverage (for example a system
/// Arabic face or regional-indicator letters) win before the bundled fonts.
fn name_font_family(name: &str) -> &'static str {
    if name.chars().any(is_arabic_char) {
        "Vazirmatn"
    } else if uses_math_alphanumerics(name) {
        "Noto Sans Math"
    } else {
        ""
    }
}

fn regional_indicator_letter(character: char) -> Option<char> {
    let code = character as u32;
    (0x1F1E6..=0x1F1FF)
        .contains(&code)
        .then(|| char::from_u32(b'A' as u32 + (code - 0x1F1E6)).unwrap())
}

fn flag_name_parts(name: &str) -> Vec<NamePart> {
    let chars: Vec<char> = name.chars().collect();
    let mut parts = Vec::new();
    let mut text = String::new();

    let push_text = |parts: &mut Vec<NamePart>, text: &mut String| {
        if text.is_empty() {
            return;
        }
        parts.push(NamePart {
            text: text.as_str().into(),
            is_flag: false,
            flag_code: "".into(),
            flag_x: -1,
            flag_y: 0,
        });
        text.clear();
    };

    let mut index = 0;
    while index < chars.len() {
        let first = regional_indicator_letter(chars[index]);
        let second = chars
            .get(index + 1)
            .and_then(|&character| regional_indicator_letter(character));
        if let (Some(first), Some(second)) = (first, second) {
            let code: String = [first, second].iter().collect();
            let (flag_x, flag_y) = crate::flags::atlas_position(&code);
            push_text(&mut parts, &mut text);
            parts.push(NamePart {
                text: "".into(),
                is_flag: true,
                flag_code: code.as_str().into(),
                flag_x,
                flag_y,
            });
            index += 2;
        } else {
            text.push(chars[index]);
            index += 1;
        }
    }
    push_text(&mut parts, &mut text);
    parts
}

fn is_wide_char(character: char) -> bool {
    matches!(
        character as u32,
        0x1100..=0x115F
            | 0x2E80..=0xA4CF
            | 0xAC00..=0xD7A3
            | 0xF900..=0xFAFF
            | 0xFE30..=0xFE4F
            | 0xFF00..=0xFF60
            | 0x1F300..=0x1FAFF
    )
}

/// Display width in tenths of a Latin character, used only for the two-line
/// split around inline country-flag sprites.
fn name_part_width(part: &NamePart) -> usize {
    if part.is_flag {
        return 20;
    }
    let Some(character) = part.text.chars().next() else {
        return 0;
    };
    if character.is_whitespace() {
        3
    } else if character.is_ascii() {
        10
    } else if is_arabic_char(character) {
        10
    } else if is_wide_char(character) {
        20
    } else {
        8
    }
}

fn is_space_name_part(part: &NamePart) -> bool {
    !part.is_flag && part.text.chars().all(char::is_whitespace)
}

fn push_name_text(parts: &mut Vec<NamePart>, text: &str) {
    if text.is_empty() {
        return;
    }
    if let Some(last) = parts.last_mut() {
        if !last.is_flag {
            last.text = format!("{}{}", last.text, text).into();
            return;
        }
    }
    parts.push(NamePart {
        text: text.into(),
        is_flag: false,
        flag_code: "".into(),
        flag_x: -1,
        flag_y: 0,
    });
}

fn name_line_parts(glyphs: &[NamePart], start: usize, end: usize) -> Vec<NamePart> {
    let mut parts = Vec::new();
    for glyph in &glyphs[start..end] {
        if glyph.is_flag {
            parts.push(glyph.clone());
        } else {
            push_name_text(&mut parts, glyph.text.as_str());
        }
    }
    while let Some(last) = parts.last_mut() {
        if last.is_flag {
            break;
        }
        let trimmed = last.text.as_str().trim_end();
        if trimmed.len() == last.text.len() {
            break;
        }
        if trimmed.is_empty() {
            parts.pop();
        } else {
            last.text = trimmed.into();
            break;
        }
    }
    parts
}

fn take_name_line(glyphs: &[NamePart], start: usize, budget: usize) -> (usize, usize) {
    let mut used = 0;
    let mut index = start;
    let mut last_space = None;
    while index < glyphs.len() {
        let width = name_part_width(&glyphs[index]);
        if used + width > budget {
            break;
        }
        used += width;
        index += 1;
        if is_space_name_part(&glyphs[index - 1]) {
            last_space = Some(index);
        }
    }
    if index < glyphs.len() {
        if let Some(space_end) = last_space {
            if space_end > start {
                return (space_end, space_end);
            }
        }
    }
    (index, index)
}

fn skip_name_spaces(glyphs: &[NamePart], mut start: usize) -> usize {
    while start < glyphs.len() && is_space_name_part(&glyphs[start]) {
        start += 1;
    }
    start
}

/// Inline flag sprites cannot use Slint's native paragraph wrapping. Split
/// names that contain flags into at most two natural lines around the flags,
/// then elide the second line with `...` when the name is still too long.
fn split_name_lines(parts: Vec<NamePart>, budget: usize) -> Vec<NameLine> {
    let budget = budget.max(8) * 10;
    let mut glyphs = Vec::new();
    for part in parts {
        if part.is_flag {
            glyphs.push(part);
        } else {
            for character in part.text.chars() {
                glyphs.push(NamePart {
                    text: character.to_string().as_str().into(),
                    is_flag: false,
                    flag_code: "".into(),
                    flag_x: -1,
                    flag_y: 0,
                });
            }
        }
    }
    let start = skip_name_spaces(&glyphs, 0);
    let total: usize = glyphs[start..].iter().map(name_part_width).sum();
    if total <= budget || glyphs.len() <= start + 1 {
        return vec![NameLine {
            parts: ModelRc::new(VecModel::from(name_line_parts(
                &glyphs,
                start,
                glyphs.len(),
            ))),
        }];
    }

    let (first_end, next) = take_name_line(&glyphs, start, budget);
    let first = name_line_parts(&glyphs, start, first_end);
    let rest = skip_name_spaces(&glyphs, next.max(first_end));
    if rest >= glyphs.len() {
        return vec![NameLine {
            parts: ModelRc::new(VecModel::from(first)),
        }];
    }

    let remaining: usize = glyphs[rest..].iter().map(name_part_width).sum();
    let (mut second, elided) = if remaining > budget {
        let (end, _) = take_name_line(&glyphs, rest, budget.saturating_sub(30).max(10));
        (name_line_parts(&glyphs, rest, end.max(rest + 1)), true)
    } else {
        (name_line_parts(&glyphs, rest, glyphs.len()), false)
    };
    if elided {
        push_name_text(&mut second, "...");
    }
    vec![
        NameLine {
            parts: ModelRc::new(VecModel::from(first)),
        },
        NameLine {
            parts: ModelRc::new(VecModel::from(second)),
        },
    ]
}

fn reverse_name_lines(lines: &mut [NameLine]) {
    for line in lines {
        let mut parts: Vec<NamePart> = (0..line.parts.row_count())
            .filter_map(|index| line.parts.row_data(index))
            .collect();
        parts.reverse();
        line.parts = ModelRc::new(VecModel::from(parts));
    }
}

fn node_row(
    profile: &config::Profile,
    pings: &HashMap<String, (String, i32)>,
    selected_id: Option<&str>,
) -> ProfileRow {
    let placeholder = profile.subscription_placeholder();
    let loading = profile.subscription_loading();
    let failed = profile.subscription_failed();
    let (ping, ping_state) = if placeholder {
        (if loading { "…" } else { "—" }.to_string(), 0)
    } else {
        pings
            .get(&profile.id)
            .cloned()
            .unwrap_or_else(|| (initial_ping(profile), 0))
    };
    let rtl = is_rtl_name(&profile.name);
    let display = display_name(&profile.name);
    let flag_parts = flag_name_parts(&display);
    let has_flags = flag_parts.iter().any(|part| part.is_flag);
    let (plain_name, name_lines) = if has_flags {
        let mut lines = split_name_lines(flag_parts, 22);
        if rtl {
            reverse_name_lines(&mut lines);
        }
        (display, lines)
    } else {
        // Slint derives the paragraph direction from the first strong
        // character, but a leading bullet/flag run can then be laid out as its
        // own LTR run. A right-to-left mark anchors the paragraph so leading
        // neutrals stay on the right.
        let plain = if rtl {
            format!("\u{200F}{display}")
        } else {
            display
        };
        (plain, Vec::new())
    };
    let endpoint = if profile.address.is_empty() || profile.port == 0 {
        profile.endpoint()
    } else {
        masked_endpoint(&profile.address, profile.port)
    };
    let address = profile.address.clone();
    let country_code = profile
        .address
        .parse::<std::net::IpAddr>()
        .ok()
        .and_then(crate::country::lookup)
        .unwrap_or_default()
        .to_string();
    let country = crate::country_names::short_name(&country_code)
        .unwrap_or_default()
        .to_string();
    let detail = match profile.subscription_state.as_deref() {
        Some("loading") => crate::i18n::tr("Waiting for the provider…"),
        Some(state) if state.starts_with("failed:") => crate::i18n::tr(
            state
                .strip_prefix("failed:")
                .unwrap_or("Subscription failed"),
        ),
        Some(_) => crate::i18n::tr("Subscription unavailable"),
        None => {
            if profile.protocol.eq_ignore_ascii_case("custom") && endpoint == "custom config" {
                format!(
                    "{} · {}",
                    protocol_label(&profile.protocol),
                    profile.transport_label().to_ascii_uppercase()
                )
            } else {
                format!("{} · {endpoint}", protocol_label(&profile.protocol))
            }
        }
    };
    ProfileRow {
        id: profile.id.as_str().into(),
        name: profile.name.as_str().into(),
        plain_name: plain_name.as_str().into(),
        name_lines: ModelRc::new(VecModel::from(name_lines)),
        has_flags,
        detail: detail.into(),
        endpoint: endpoint.into(),
        address: address.into(),
        country: country.into(),
        country_code: country_code.into(),
        protocol: protocol_label(&profile.protocol).into(),
        core: profile.transport_label().into(),
        ping: ping.into(),
        ping_state,
        selected: selected_id == Some(profile.id.as_str()),
        rtl,
        font_family: name_font_family(&profile.name).into(),
        loading,
        failed,
        placeholder,
    }
}

fn group_ping(nodes: &[&config::Profile], pings: &HashMap<String, (String, i32)>) -> (String, i32) {
    if nodes.is_empty() {
        return ("—".to_string(), 0);
    }
    let mut testing = false;
    let mut timeout = false;
    let mut best: Option<(u64, i32)> = None;

    for node in nodes {
        match pings.get(&node.id) {
            Some((text, state)) => {
                if *state == 1 {
                    testing = true;
                }
                if *state == 4 {
                    timeout = true;
                }
                if let Some(ms) = latency_ms(text) {
                    if best.is_none_or(|(current, _)| ms < current) {
                        best = Some((ms, *state));
                    }
                }
            }
            None => {}
        }
    }

    if testing {
        ("…".to_string(), 1)
    } else if let Some((ms, state)) = best {
        (format!("{ms} ms"), state)
    } else if timeout {
        (crate::i18n::tr("timeout"), 4)
    } else {
        (crate::i18n::tr("Ping"), 0)
    }
}

/// The group list currently shown in the UI, kept so a latency result can
/// update one row instead of rebuilding every row of every group.
struct GroupsModel {
    model: ModelRc<GroupRow>,
    rows: Vec<ModelRc<ProfileRow>>,
    /// Profile id -> (group index, row index) in [model].
    positions: HashMap<String, (usize, usize)>,
    selected: Option<ProfileRow>,
    focus_y: Option<f32>,
}

thread_local! {
    static GROUP_MODEL: RefCell<Option<GroupsModel>> = RefCell::new(None);
}

/// Builds the full model, publishes it, and keeps the row index for targeted
/// ping updates.
fn publish_groups(ui: &AppWindow, store: &Store, pings: &PingState) {
    let built = group_model(store, pings);
    ui.set_groups(built.model.clone());
    ui.set_selected_profile(built.selected.clone().unwrap_or_else(empty_profile_row));
    if let Some(profile) = store.selected_profile().cloned() {
        resolve_endpoint_async(ui, &profile);
    } else {
        set_endpoint_location(ui, None, String::new(), 0);
    }
    if INITIAL_FOCUS_PENDING.swap(false, Ordering::SeqCst) {
        if let Some(focus_y) = built.focus_y {
            ui.set_profiles_focus_y(focus_y);
        }
    }
    GROUP_MODEL.with(|slot| *slot.borrow_mut() = Some(built));
}

/// Updates just the previous/newly selected rows instead of rebuilding every
/// profile row (Unicode display normalization, flag splitting, country
/// lookup, and model allocation) on every list tap.
fn apply_selection_update(
    ui: &AppWindow,
    store: &Store,
    pings: &PingState,
    previous_selected: Option<&str>,
) {
    let Some(new_profile) = store.selected_profile().cloned() else {
        publish_groups(ui, store, pings);
        return;
    };
    let cached = GROUP_MODEL.with(|slot| slot.borrow().is_some());
    if !cached {
        publish_groups(ui, store, pings);
        return;
    }
    let selected_id = store.selected_id.as_deref().unwrap_or("");
    let pings_guard = pings.lock().unwrap();
    let mut selected_row = None;
    let mut needs_fallback = false;
    GROUP_MODEL.with(|slot| {
        let mut slot = slot.borrow_mut();
        let Some(cache) = slot.as_mut() else {
            needs_fallback = true;
            return;
        };
        let mut touched_groups: Vec<usize> = Vec::new();
        if let Some(old_id) = previous_selected {
            if old_id != selected_id {
                if let Some(&(group, row_index)) = cache.positions.get(old_id) {
                    if let Some(model) = cache.rows.get(group) {
                        if let Some(mut row) = model.row_data(row_index) {
                            if row.selected {
                                row.selected = false;
                                model.set_row_data(row_index, row);
                                touched_groups.push(group);
                            }
                        }
                    }
                } else if let Some(profile) = store.profile_by_id(old_id) {
                    // Collapsed group: only the header highlight changed.
                    let key = profile.group_key();
                    if let Some(index) = (0..cache.model.row_count()).find(|&index| {
                        cache
                            .model
                            .row_data(index)
                            .is_some_and(|group| group.id.as_str() == key.as_str())
                    }) {
                        touched_groups.push(index);
                    }
                }
            }
        }
        match cache.positions.get(selected_id).copied() {
            Some((group, row_index)) => {
                if let Some(model) = cache.rows.get(group) {
                    if let Some(mut row) = model.row_data(row_index) {
                        if !row.selected {
                            row.selected = true;
                            model.set_row_data(row_index, row.clone());
                        }
                        selected_row = Some(row);
                        touched_groups.push(group);
                    }
                }
            }
            None => {
                // Collapsed groups intentionally do not instantiate node rows;
                // keep the inspector's selected profile up to date directly.
                let row = node_row(&new_profile, &pings_guard, store.selected_id.as_deref());
                selected_row = Some(row);
                for (index, group_row) in (0..cache.model.row_count()).filter_map(|index| {
                    cache.model.row_data(index).map(|row| (index, row))
                }) {
                    if store
                        .profiles
                        .iter()
                        .any(|profile| {
                            profile.group_key() == group_row.id.as_str()
                                && profile.id == new_profile.id
                        })
                    {
                        touched_groups.push(index);
                    }
                }
            }
        }
        touched_groups.sort_unstable();
        touched_groups.dedup();
        for group in touched_groups {
            let Some(mut group_row) = cache.model.row_data(group) else {
                continue;
            };
            let key = group_row.id.to_string();
            let contains_selected = store.profiles.iter().any(|profile| {
                profile.group_key() == key
                    && store.selected_id.as_deref() == Some(profile.id.as_str())
            });
            if group_row.contains_selected != contains_selected {
                group_row.contains_selected = contains_selected;
                cache.model.set_row_data(group, group_row);
            }
        }
        if let Some(row) = selected_row.take() {
            cache.selected = Some(row.clone());
            selected_row = Some(row);
        } else {
            needs_fallback = true;
        }
    });
    drop(pings_guard);
    if needs_fallback {
        publish_groups(ui, store, pings);
        return;
    }
    if let Some(row) = selected_row {
        ui.set_selected_profile(row);
    }
    resolve_endpoint_async(ui, &new_profile);
}

/// Shows the provider metadata of the selected profile's subscription
/// (`Subscription-Userinfo`, `Profile-Title`, web/support links, update
/// interval) in the Inspector.
/// Display strings for a subscription's traffic, expiry, reset and links.
/// Shared by the Inspector and the profile-list group headers.
pub(crate) struct SubscriptionDisplay {
    pub usage_text: String,
    pub usage_ratio: f32,
    pub usage_known: bool,
    pub expire_text: String,
    pub web: String,
    pub support: String,
    pub announce: String,
    pub announce_url: String,
}

pub(crate) fn subscription_display(meta: &config::SubscriptionMeta) -> SubscriptionDisplay {
    let used = meta
        .upload
        .unwrap_or(0)
        .saturating_add(meta.download.unwrap_or(0));
    let (usage_text, usage_ratio, usage_known) = match meta.total {
        Some(total) if total > 0 => (
            format!("{} / {}", format_bytes(used), format_bytes(total)),
            (used as f32 / total as f32).clamp(0.0, 1.0),
            true,
        ),
        // A missing or zero total means unmetered. Show usage (when any) over
        // an infinity glyph instead of an "Unlimited Data" text label.
        _ if used > 0 => (format!("{} / ∞", format_bytes(used)), 0.0, false),
        _ => ("∞".to_string(), 0.0, false),
    };
    SubscriptionDisplay {
        usage_text,
        usage_ratio,
        usage_known,
        expire_text: meta.expire.map(expiry_label).unwrap_or_default(),
        web: meta.web_page.clone().unwrap_or_default(),
        support: meta.support.clone().unwrap_or_default(),
        announce: meta.announce.clone().unwrap_or_default(),
        announce_url: meta.announce_url.clone().unwrap_or_default(),
    }
}

/// Remaining time in whole hours or days. Subscription clients deliberately
/// avoid months and years: "60 Days Left" is easier to compare than "2 months".
fn expiry_label(expire: i64) -> String {
    let remaining = expire - unix_now() as i64;
    if remaining <= 0 {
        return crate::i18n::tr("Expired");
    }
    if remaining < 86_400 {
        let hours = ((remaining + 3_599) / 3_600).max(1);
        if hours >= 24 {
            return crate::i18n::tr("1 Day Left");
        }
        return crate::i18n::tr_fmt(
            if hours == 1 {
                "{} Hour Left"
            } else {
                "{} Hours Left"
            },
            &[&hours.to_string()],
        );
    }
    let days = (remaining + 86_399) / 86_400;
    crate::i18n::tr_fmt(
        if days == 1 {
            "{} Day Left"
        } else {
            "{} Days Left"
        },
        &[&days.to_string()],
    )
}

fn empty_profile_row() -> ProfileRow {
    ProfileRow {
        id: "".into(),
        name: crate::i18n::tr("No profile selected").into(),
        plain_name: crate::i18n::tr("No profile selected").into(),
        name_lines: Default::default(),
        has_flags: false,
        detail: crate::i18n::tr("Select a profile to see its route").into(),
        endpoint: "".into(),
        address: "".into(),
        country: "".into(),
        country_code: "".into(),
        protocol: "".into(),
        core: "".into(),
        ping: "".into(),
        ping_state: 0,
        selected: false,
        rtl: false,
        font_family: "".into(),
        loading: false,
        failed: false,
        placeholder: true,
    }
}

fn begin_group_update(ui: &AppWindow, store: &Store, pings: &PingState, id: &str) -> u64 {
    let generation = GROUP_UPDATE_SEQ.fetch_add(1, Ordering::SeqCst);
    if let Ok(mut updates) = group_updates().lock() {
        updates.insert(
            id.to_string(),
            GroupUpdateState {
                state: 1,
                message: String::new(),
                generation,
            },
        );
    }
    publish_groups(ui, store, pings);
    generation
}

#[cfg(not(target_os = "android"))]
fn open_in_browser(url: &str) -> std::io::Result<()> {
    use std::process::Command;
    #[cfg(target_os = "macos")]
    let mut command = {
        let mut command = Command::new("open");
        command.arg(url);
        command
    };
    #[cfg(target_os = "windows")]
    let mut command = {
        let mut command = Command::new("cmd");
        command.args(["/C", "start", "", url]);
        bamdad_core::process::hide_console(&mut command);
        command
    };
    #[cfg(all(unix, not(target_os = "macos")))]
    let mut command = {
        let mut command = Command::new("xdg-open");
        command.arg(url);
        command
    };
    command.spawn().map(|_| ())
}

fn set_status(ui: &AppWindow, text: impl AsRef<str>) {
    let text = text.as_ref();
    if let Ok(mut current) = STATUS_TEXT.lock() {
        *current = text.to_string();
    }
    ui.set_status_text(crate::i18n::tr(text).into());
}

fn sync_status_language(ui: &AppWindow) {
    let current = STATUS_TEXT
        .lock()
        .map(|text| text.clone())
        .unwrap_or_default();
    if current.is_empty() {
        set_status(ui, "Disconnected");
    } else {
        ui.set_status_text(crate::i18n::tr(&current).into());
    }
}

/// Rebuild translated profile/group rows after a locale switch.
fn refresh_language_models(ui: &AppWindow) {
    sync_status_language(ui);
    let store = CURRENT_STORE.lock().ok().and_then(|slot| slot.clone());
    let pings = CURRENT_PINGS.lock().ok().and_then(|slot| slot.clone());
    if let (Some(store), Some(pings)) = (store, pings) {
        if let Ok(guard) = store.lock() {
            publish_groups(ui, &guard, &pings);
        }
    }
}

fn show_toast(ui: &AppWindow, text: String, tone: i32) {
    let generation = TOAST_SEQ.fetch_add(1, Ordering::SeqCst) + 1;
    ui.set_toast_text(crate::i18n::tr(&text).into());
    ui.set_toast_tone(tone);
    ui.set_toast_progress(1.0);
    ui.set_toast_open(true);
    let weak = ui.as_weak();
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_secs(2));
        let _ = slint::invoke_from_event_loop(move || {
            let Some(ui) = weak.upgrade() else { return };
            if TOAST_SEQ.load(Ordering::SeqCst) == generation {
                ui.set_toast_open(false);
            }
        });
    });
}

fn finish_group_update(
    ui: &AppWindow,
    store: &Arc<Mutex<Store>>,
    pings: &PingState,
    id: &str,
    generation: u64,
    state: i32,
    label: &str,
    message: String,
) {
    {
        let Ok(mut updates) = group_updates().lock() else {
            return;
        };
        let Some(current) = updates.get_mut(id) else {
            return;
        };
        if current.generation != generation {
            return;
        }
        current.state = state;
        current.message = message.clone();
    }
    if let Ok(guard) = store.lock() {
        publish_groups(ui, &guard, pings);
    }
    match state {
        2 => show_toast(ui, crate::i18n::tr_fmt("Updated {}", &[label]), 2),
        3 => show_toast(ui, crate::i18n::tr_fmt("Update failed: {}", &[label]), 3),
        _ => {}
    }
    let weak = ui.as_weak();
    let store = store.clone();
    let pings = pings.clone();
    let id = id.to_string();
    let delay = if state == 2 {
        Duration::from_secs(3)
    } else {
        Duration::from_secs(10)
    };
    std::thread::spawn(move || {
        std::thread::sleep(delay);
        let cleared = {
            let Ok(mut updates) = group_updates().lock() else {
                return;
            };
            if updates
                .get(&id)
                .is_some_and(|update| update.generation == generation)
            {
                updates.remove(&id);
                true
            } else {
                false
            }
        };
        if cleared {
            let _ = slint::invoke_from_event_loop(move || {
                let Some(ui) = weak.upgrade() else { return };
                if let Ok(guard) = store.lock() {
                    publish_groups(&ui, &guard, &pings);
                }
            });
        }
    });
}

fn group_model(store: &Store, pings: &PingState) -> GroupsModel {
    let pings = pings.lock().unwrap();
    let default_group = if store.default_group_name == "Default" {
        crate::i18n::tr("Default")
    } else {
        store.default_group_name.clone()
    };
    let mut groups: Vec<(String, String, Vec<&config::Profile>)> =
        vec![("default".to_string(), default_group, Vec::new())];
    let mut index: HashMap<String, usize> = HashMap::new();
    index.insert("default".to_string(), 0);

    for profile in &store.profiles {
        let key = profile.group_key();
        if let Some(&position) = index.get(&key) {
            groups[position].2.push(profile);
        } else {
            index.insert(key.clone(), groups.len());
            groups.push((key, profile.group_title(), vec![profile]));
        }
    }

    let mut rows = Vec::with_capacity(groups.len());
    let mut row_models = Vec::with_capacity(groups.len());
    let mut positions: HashMap<String, (usize, usize)> = HashMap::new();
    let mut selected_row = None;
    // Content coordinates of the selected row's center. The Slint list
    // ScrollView subtracts half its viewport before applying this.
    let mut focus_y = -1.0f32;
    let mut list_offset = 10.0f32;

    for (group_index, (key, title, nodes)) in groups.into_iter().enumerate() {
        let expanded = GROUP_STATE.with(|state| {
            *state
                .borrow_mut()
                .entry(key.clone())
                .or_insert(key == "default")
        });
        let mut nodes = nodes;
        if let Some(order) = store.group_order.get(&key) {
            let order_positions: HashMap<&str, usize> = order
                .iter()
                .enumerate()
                .map(|(position, id)| (id.as_str(), position))
                .collect();
            nodes.sort_by_key(|profile| {
                order_positions
                    .get(profile.id.as_str())
                    .copied()
                    .unwrap_or(usize::MAX)
            });
        }
        let contains_selected = nodes.iter().any(|profile| {
            store.selected_id.as_deref() == Some(profile.id.as_str())
        });
        let mut node_rows: Vec<ProfileRow> = Vec::new();
        if expanded {
            node_rows = nodes
                .iter()
                .enumerate()
                .map(|(row_index, profile)| {
                    positions.insert(profile.id.clone(), (group_index, row_index));
                    let row = node_row(profile, &pings, store.selected_id.as_deref());
                    if row.selected {
                        selected_row = Some(row.clone());
                    }
                    row
                })
                .collect();
        } else if let Some(profile) = nodes
            .iter()
            .find(|profile| store.selected_id.as_deref() == Some(profile.id.as_str()))
        {
            let row = node_row(profile, &pings, store.selected_id.as_deref());
            if row.selected {
                selected_row = Some(row);
            }
        }
        let loading = nodes.iter().any(|profile| profile.subscription_loading());
        let failed = nodes.iter().any(|profile| profile.subscription_failed());
        let (ping, ping_state) = if loading || failed {
            ("—".to_string(), 0)
        } else {
            group_ping(&nodes, &pings)
        };
        let rtl = is_rtl_name(&title);
        let display_title = display_name(&title);
        let flag_parts = flag_name_parts(&display_title);
        let has_flags = flag_parts.iter().any(|part| part.is_flag);
        let (display_title, name_lines) = if has_flags {
            let mut lines = split_name_lines(flag_parts, 22);
            if rtl {
                reverse_name_lines(&mut lines);
            }
            (display_title, lines)
        } else {
            let display_title = if rtl {
                format!("\u{200F}{display_title}")
            } else {
                display_title
            };
            (display_title, Vec::new())
        };
        let update_state = group_updates()
            .lock()
            .ok()
            .and_then(|updates| updates.get(&key).map(|update| update.state))
            .unwrap_or(0);
        let meta = nodes
            .iter()
            .find_map(|profile| profile.group_url.as_deref())
            .and_then(|url| store.subscription_meta(url));
        let display = meta.map(subscription_display);
        let announce = display
            .as_ref()
            .is_some_and(|meta| !meta.announce.is_empty());
        let group_height = 58.0
            + if display.is_some() { 40.0 } else { 0.0 }
            + if expanded {
                node_rows.len() as f32 * (88.0 + 6.0) + if announce { 68.0 } else { 0.0 }
            } else {
                0.0
            };
        if expanded {
            if let Some(row_index) = node_rows.iter().position(|row| row.selected) {
                let mut inner = 58.0 + if display.is_some() { 40.0 } else { 0.0 };
                if announce {
                    inner += 64.0 + 6.0;
                }
                inner += row_index as f32 * (88.0 + 6.0) + 44.0;
                focus_y = list_offset + inner;
            }
        }
        list_offset += group_height + 8.0;
        let row_model: ModelRc<ProfileRow> = ModelRc::new(VecModel::from(node_rows));
        row_models.push(row_model.clone());
        rows.push(GroupRow {
            id: key.as_str().into(),
            name: display_title.as_str().into(),
            kind: if key == "default" { "DEFAULT" } else { "SUB" }.into(),
            expanded,
            deletable: key != "default",
            ping: ping.into(),
            ping_state,
            nodes: row_model,
            rtl,
            font_family: name_font_family(&title).into(),
            name_lines: ModelRc::new(VecModel::from(name_lines)),
            has_flags,
            loading,
            failed,
            update_state,
            contains_selected,
            subscription: display.is_some(),
            usage_known: display.as_ref().is_some_and(|meta| meta.usage_known),
            usage_text: display
                .as_ref()
                .map(|meta| meta.usage_text.clone())
                .unwrap_or_default()
                .into(),
            usage_ratio: display.as_ref().map_or(0.0, |meta| meta.usage_ratio),
            expire_text: display
                .as_ref()
                .map(|meta| meta.expire_text.clone())
                .unwrap_or_default()
                .into(),
            web: display
                .as_ref()
                .map(|meta| meta.web.clone())
                .unwrap_or_default()
                .into(),
            support: display
                .as_ref()
                .map(|meta| meta.support.clone())
                .unwrap_or_default()
                .into(),
            support_telegram: display
                .as_ref()
                .is_some_and(|meta| is_telegram_url(&meta.support)),
            announce: display
                .as_ref()
                .map(|meta| meta.announce.clone())
                .unwrap_or_default()
                .into(),
            announce_url: display
                .as_ref()
                .map(|meta| meta.announce_url.clone())
                .unwrap_or_default()
                .into(),
        });
    }

    GroupsModel {
        model: ModelRc::new(VecModel::from(rows)),
        rows: row_models,
        positions,
        selected: selected_row,
        focus_y: (focus_y >= 0.0).then_some(focus_y),
    }
}

/// A custom JSON profile can still be probed when it declares at least one
/// outbound, even if it has no display endpoint (address/port).
fn has_probe_outbound(profile: &config::Profile) -> bool {
    profile.is_proxy()
        && profile
            .config
            .get("outbounds")
            .and_then(serde_json::Value::as_array)
            .is_some_and(|outbounds| !outbounds.is_empty())
}

fn initial_ping(profile: &config::Profile) -> String {
    if ping_mode(
        profile,
        false,
        None,
        native_pings_supported(),
        openvpn_pings_supported(),
    ) == PingMode::Skip
    {
        "—".to_string()
    } else {
        crate::i18n::tr("Ping")
    }
}

fn protocol_label(protocol: &str) -> String {
    match protocol.to_ascii_lowercase().as_str() {
        "vless" => "VLESS",
        "vmess" => "VMESS",
        "trojan" => "TROJAN",
        "shadowsocks" | "ss" => "SS",
        "wireguard" | "wg" => "WIREGUARD",
        "amneziawg" | "awg" => "AMNEZIAWG",
        "ipsec" | "ikev2" => "IPSEC",
        "openvpn" | "ovpn" => "OPENVPN",
        "direct" => "DIRECT",
        _ => "CUSTOM",
    }
    .to_string()
}

fn detect_json_core(config: &serde_json::Value) -> CoreKind {
    let looks_singbox = config
        .get("outbounds")
        .and_then(serde_json::Value::as_array)
        .is_some_and(|outbounds| {
            outbounds
                .iter()
                .any(|outbound| outbound.get("type").is_some())
        });
    if looks_singbox {
        CoreKind::SingBox
    } else {
        CoreKind::Xray
    }
}

/// Unix seconds, for subscription timestamps.
fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0)
}

/// Refreshes subscriptions whose `Profile-Update-Interval` has elapsed. Runs a
/// few seconds after startup so the first frame is never blocked by a fetch.
fn schedule_subscription_refresh(
    ui: &AppWindow,
    store: &Arc<Mutex<Store>>,
    pings: &PingState,
    logs: &LogBuffer,
) {
    let weak = ui.as_weak();
    let store = Arc::clone(store);
    let pings = Arc::clone(pings);
    let logs = Arc::clone(logs);
    let timer = slint::Timer::default();
    timer.start(
        slint::TimerMode::SingleShot,
        Duration::from_secs(4),
        move || {
            let Some(ui) = weak.upgrade() else { return };
            let due = {
                let guard = store.lock().unwrap();
                let now = unix_now();
                let mut seen = std::collections::HashSet::new();
                let mut due = Vec::new();
                for profile in &guard.profiles {
                    if profile.subscription_placeholder() {
                        continue;
                    }
                    let Some(url) = profile.group_url.as_deref() else {
                        continue;
                    };
                    let group = profile.group_key().to_string();
                    if !seen.insert(group.clone()) {
                        continue;
                    }
                    let Some(meta) = guard.subscription_meta(url) else {
                        continue;
                    };
                    let Some(hours) = meta.interval_override_hours.or(meta.update_interval_hours)
                    else {
                        continue;
                    };
                    let interval = u64::from(hours) * 3600;
                    if meta.updated_at == 0 || now.saturating_sub(meta.updated_at) >= interval {
                        due.push(group);
                    }
                }
                due
            };
            for group in due {
                push_log(
                    &ui,
                    &logs,
                    "subscription update interval elapsed; refreshing".to_string(),
                );
                refresh_group_async(&ui, &store, &pings, &logs, group);
            }
        },
    );
    std::mem::forget(timer);
}

/// Refreshes one subscription in the background. Shared by the group menu and
/// the startup auto-refresh driven by `Profile-Update-Interval`.
fn refresh_group_async(
    ui: &AppWindow,
    store: &Arc<Mutex<Store>>,
    pings: &PingState,
    logs: &LogBuffer,
    id: String,
) {
    let info = {
        let guard = store.lock().unwrap();
        guard
            .profiles
            .iter()
            .find(|profile| profile.group_key() == id)
            .map(|profile| {
                (
                    profile.group_url.clone(),
                    profile.group_title(),
                    guard.group_name_customized.contains(&id),
                )
            })
    };
    let Some((Some(url), old_name, customized)) = info else {
        push_log(
            &ui,
            &logs,
            "this profile has no subscription URL".to_string(),
        );
        return;
    };
    let update_generation = {
        let guard = store.lock().unwrap();
        begin_group_update(&ui, &guard, &pings, &id)
    };
    let update_label = old_name.clone();
    let proxy_port = subscription_proxy_port(&ui, &store);
    let user_agent = {
        let guard = store.lock().unwrap();
        config::subscription_user_agent(&guard.settings)
    };
    push_log(&ui, &logs, "refreshing subscription…".to_string());

    let weak = ui.as_weak();
    let store = Arc::clone(store);
    let pings = Arc::clone(pings);
    let logs = Arc::clone(logs);
    std::thread::spawn(move || {
        let result = fetch_subscription(&url, proxy_port, &user_agent);
        let _ = slint::invoke_from_event_loop(move || {
            let Some(ui) = weak.upgrade() else { return };
            match result {
                Ok((new_name, meta, nodes)) if !nodes.is_empty() => {
                    let previous = store.lock().unwrap().selected_profile().cloned();
                    let selected_in_group = previous
                        .as_ref()
                        .is_some_and(|profile| profile.group_key() == id);
                    let selected_key = previous
                        .as_ref()
                        .filter(|profile| profile.group_key() == id)
                        .and_then(|profile| profile.source.as_deref())
                        .map(subscription_node_key);

                    let mut guard = store.lock().unwrap();
                    // The group may have been deleted while the request
                    // was in flight; do not resurrect it.
                    if !guard
                        .profiles
                        .iter()
                        .any(|profile| profile.group_key() == id)
                    {
                        return;
                    }
                    let group_name = if customized {
                        old_name.clone()
                    } else {
                        new_name.unwrap_or_else(|| old_name.clone())
                    };
                    let old_keys: HashMap<String, String> = guard
                        .profiles
                        .iter()
                        .filter(|profile| profile.group_key() == id)
                        .filter_map(|profile| {
                            profile
                                .source
                                .as_deref()
                                .map(subscription_node_key)
                                .map(|key| (profile.id.clone(), key))
                        })
                        .collect();
                    let old_order = guard.group_order.get(&id).cloned().unwrap_or_default();
                    let mut first_id = None;
                    let mut keep_id = None;
                    let mut replacement = Vec::with_capacity(nodes.len());
                    for mut node in nodes {
                        node.group_id = Some(id.clone());
                        node.group_name = Some(group_name.clone());
                        node.group_url = Some(url.clone());
                        // A refresh is authoritative: the provider's
                        // name and config replace any local rename or
                        // edit of this node.
                        if first_id.is_none() {
                            first_id = Some(node.id.clone());
                        }
                        if selected_key.as_ref()
                            == node.source.as_deref().map(subscription_node_key).as_ref()
                        {
                            keep_id = Some(node.id.clone());
                        }
                        replacement.push(node);
                    }
                    guard.set_subscription_meta(&url, meta);
                    // Replace in place: appending would move the whole
                    // group to the end of the list on every refresh.
                    guard.replace_group(&id, replacement);
                    // Older builds moved an edited subscription node
                    // to Default. Drop that detached duplicate now that
                    // the provider has supplied the real node again.
                    guard.remove_orphaned_subscription_edits();
                    // Keep the user's custom order across subscription
                    // refreshes by matching stable node identities.
                    let new_profiles: Vec<(String, String)> = guard
                        .profiles
                        .iter()
                        .filter(|profile| profile.group_key() == id)
                        .map(|profile| {
                            (
                                profile.id.clone(),
                                profile
                                    .source
                                    .as_deref()
                                    .map(subscription_node_key)
                                    .unwrap_or_default(),
                            )
                        })
                        .collect();
                    let order = merge_subscription_order(&old_order, &old_keys, &new_profiles);
                    guard.group_order.insert(id.clone(), order);
                    if selected_in_group {
                        if let Some(selected) = keep_id.or(first_id) {
                            guard.selected_id = Some(selected.clone());
                            guard.selected = guard
                                .profiles
                                .iter()
                                .find(|profile| profile.id == selected)
                                .map(|profile| profile.name.clone());
                            ui.set_selected_id(selected.into());
                        }
                    }
                    crate::persist::save(&guard);
                    publish_groups(&ui, &guard, &pings);
                    let count = guard
                        .profiles
                        .iter()
                        .filter(|profile| profile.group_key() == id)
                        .count();
                    drop(guard);
                    push_log(&ui, &logs, format!("subscription updated: {count} configs"));
                    notify_probe_bypass_change(&ui, &logs);
                    finish_group_update(
                        &ui,
                        &store,
                        &pings,
                        &id,
                        update_generation,
                        2,
                        &update_label,
                        String::new(),
                    );
                }
                Ok(_) => {
                    let message = "no supported configs in the response";
                    let mut guard = store.lock().unwrap();
                    if mark_subscription_failed(&mut guard, &id, message) {
                        crate::persist::save(&guard);
                        publish_groups(&ui, &guard, &pings);
                    }
                    drop(guard);
                    push_log(&ui, &logs, format!("subscription failed: {message}"));
                    finish_group_update(
                        &ui,
                        &store,
                        &pings,
                        &id,
                        update_generation,
                        3,
                        &update_label,
                        message.to_string(),
                    );
                }
                Err(error) => {
                    let message = error.to_string();
                    let mut guard = store.lock().unwrap();
                    if mark_subscription_failed(&mut guard, &id, &message) {
                        crate::persist::save(&guard);
                        publish_groups(&ui, &guard, &pings);
                    }
                    drop(guard);
                    push_log(&ui, &logs, format!("subscription failed: {message}"));
                    finish_group_update(
                        &ui,
                        &store,
                        &pings,
                        &id,
                        update_generation,
                        3,
                        &update_label,
                        message,
                    );
                }
            }
        });
    });
}

fn setup_callbacks(
    ui: &AppWindow,
    engine: EngineHandle,
    runtime: tokio::runtime::Handle,
    store: Arc<Mutex<Store>>,
    logs: LogBuffer,
    pings: PingState,
) {
    {
        let weak = ui.as_weak();
        ui.on_resync_connection(move || {
            if let Some(ui) = weak.upgrade() {
                resync_attached_ui(&ui);
                // Nudge a native backend whose status event was missed while
                // the Activity/event loop was paused: reset dedupe state and
                // ask TunnelService to republish the current status.
                #[cfg(target_os = "android")]
                if ui.get_busy()
                    && !ui.get_connected()
                    && NATIVE_TUNNEL_ACTIVE.load(Ordering::SeqCst)
                {
                    crate::reset_native_event_state();
                    crate::refresh_android_tunnel_status();
                }
            }
        });
    }
    {
        let weak = ui.as_weak();
        let logs = logs.clone();
        ui.on_sync_logs(move || {
            if let Some(ui) = weak.upgrade() {
                publish_logs(&ui, &logs);
            }
        });
    }
    {
        let weak = ui.as_weak();
        ui.on_spark_visibility(move |visible| {
            set_spark_animation_visible(visible);
            if visible {
                if let Some(ui) = weak.upgrade() {
                    if ui.get_connected() {
                        start_spark_animation(ui.as_weak());
                    }
                }
            }
        });
        set_spark_animation_visible(ui.get_spark_visible());
        if ui.get_connected() && ui.get_spark_visible() {
            start_spark_animation(ui.as_weak());
        }
    }
    {
        let weak = ui.as_weak();
        let engine = engine.clone();
        let store = store.clone();
        let logs = logs.clone();
        ui.on_toggle_connect(move || {
            let Some(ui) = weak.upgrade() else { return };
            // A new user action is allowed to re-arm the kill switch even if
            // the previous session ended because another VPN took over.
            EXTERNAL_TAKEOVER.store(false, Ordering::SeqCst);
            if ui.get_connected() || ui.get_busy() {
                // Ignore an accidental second tap right after the first one:
                // before, a slow acknowledgement meant the second tap silently
                // cancelled the connection the user just started.
                let elapsed = BUSY_SINCE
                    .lock()
                    .ok()
                    .and_then(|stamp| *stamp)
                    .map(|started| started.elapsed());
                if should_ignore_toggle(ui.get_busy(), ui.get_connected(), elapsed) {
                    return;
                }
                stop_connection(&ui, &store, &engine, &logs);
            } else {
                start_connection(&ui, &store, &engine, &logs, false);
            }
        });
    }

    {
        let weak = ui.as_weak();
        let store = store.clone();
        let pings = pings.clone();
        let logs = logs.clone();
        let engine = engine.clone();
        ui.on_select_profile(move |id| {
            let Some(ui) = weak.upgrade() else { return };
            let (selected, previous_selected) = {
                let mut guard = store.lock().unwrap();
                let Some(profile) = guard.profile_by_id(id.as_str()).cloned() else {
                    return;
                };
                let previous = guard.selected_id.clone();
                guard.selected_id = Some(profile.id.clone());
                guard.selected = Some(profile.name.clone());
                crate::persist::save(&guard);
                (profile, previous)
            };

            ui.set_selected_id(selected.id.as_str().into());
            let guard = store.lock().unwrap();
            apply_selection_update(&ui, &guard, &pings, previous_selected.as_deref());
            drop(guard);

            if ui.get_connected() {
                let message = format!(
                    "switching to {} ({}) without dropping the tunnel",
                    selected.name,
                    selected.core.label()
                );
                #[cfg(target_os = "android")]
                crate::logcat(&message);
                push_log(&ui, &logs, message);
                start_connection(&ui, &store, &engine, &logs, true);
            } else if ui.get_busy() {
                // Mid-connect. A pick must never look ignored: when the
                // current server is not answering, waiting for the timeout
                // (or for a tunnel that may never come up) is exactly when
                // the user tries another profile. Cancel that attempt and
                // start the chosen one instead.
                if active_profile_id() == selected.id {
                    push_log(
                        &ui,
                        &logs,
                        format!("already connecting to {}", selected.name),
                    );
                } else {
                    push_log(
                        &ui,
                        &logs,
                        format!("switching to {} while connecting", selected.name),
                    );
                    start_connection(&ui, &store, &engine, &logs, true);
                }
            } else {
                push_log(&ui, &logs, format!("selected profile: {}", selected.name));
            }
        });
    }

    {
        let weak = ui.as_weak();
        let store = store.clone();
        let pings = pings.clone();
        let logs = logs.clone();
        ui.on_import_link(move |raw| {
            let Some(ui) = weak.upgrade() else { return };
            let trimmed = raw.trim();
            if let Some(profile) = bamdad_core::native::profile_from_config(None, trimmed) {
                let name = profile.name.clone();
                let label = profile.transport_label();
                {
                    let mut guard = store.lock().unwrap();
                    guard.add_profile(profile);
                    crate::persist::save(&guard);
                }
                let guard = store.lock().unwrap();
                publish_groups(&ui, &guard, &pings);
                ui.set_selected_id(guard.selected_id.clone().unwrap_or_default().into());
                drop(guard);
                push_log(&ui, &logs, format!("imported {name} ({label})"));
                set_status(&ui, "Imported");
                notify_probe_bypass_change(&ui, &logs);
                return;
            }

            if trimmed.starts_with('{') {
                match serde_json::from_str::<serde_json::Value>(trimmed) {
                    Ok(config)
                        if config.is_object()
                            && config
                                .get("outbounds")
                                .is_some_and(|value| value.is_array()) =>
                    {
                        let core = detect_json_core(&config);
                        let name =
                            json_profile_name(&config, &format!("Custom · {}", core.label()));
                        let profile = config::Profile {
                            id: config::new_id(),
                            name: name.clone(),
                            core,
                            transport: bamdad_core::Transport::Proxy,
                            protocol: "custom".to_string(),
                            address: String::new(),
                            port: 0,
                            config,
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
                        };
                        {
                            let mut guard = store.lock().unwrap();
                            guard.add_profile(profile);
                            crate::persist::save(&guard);
                        }
                        let guard = store.lock().unwrap();
                        publish_groups(&ui, &guard, &pings);
                        ui.set_selected_id(guard.selected_id.clone().unwrap_or_default().into());
                        drop(guard);
                        push_log(&ui, &logs, format!("imported {name}"));
                        notify_probe_bypass_change(&ui, &logs);
                    }
                    Ok(_) => {
                        push_log(
                            &ui,
                            &logs,
                            "import failed: JSON config needs an \"outbounds\" array".to_string(),
                        );
                        set_status(&ui, "Import failed");
                    }
                    Err(error) => {
                        push_log(&ui, &logs, format!("import failed: {error}"));
                        set_status(&ui, "Import failed");
                    }
                }
                return;
            }

            if let Some(profile) = bamdad_core::native::from_uri(None, raw.as_str()) {
                let name = profile.name.clone();
                let label = profile.transport_label();
                {
                    let mut guard = store.lock().unwrap();
                    guard.add_profile(profile);
                    crate::persist::save(&guard);
                }
                let guard = store.lock().unwrap();
                publish_groups(&ui, &guard, &pings);
                ui.set_selected_id(guard.selected_id.clone().unwrap_or_default().into());
                drop(guard);
                push_log(&ui, &logs, format!("imported {name} ({label})"));
                set_status(&ui, "Imported");
                notify_probe_bypass_change(&ui, &logs);
                return;
            }

            match link::parse(None, raw.as_str()) {
                Ok(spec) => {
                    // Links are core-agnostic; use Xray by default and keep
                    // XHTTP on Xray. JSON imports are detected from their shape.
                    let mut core = CoreKind::Xray;
                    // sing-box has no XHTTP transport; emitting its config would
                    // produce a silent upload-only connection.
                    if matches!(spec.network.as_str(), "xhttp" | "splithttp")
                        && core == CoreKind::SingBox
                    {
                        core = CoreKind::Xray;
                        push_log(
                            &ui,
                            &logs,
                            "XHTTP is only supported by Xray; imported with Xray".to_string(),
                        );
                    }
                    let name = spec.name.clone();
                    let profile = config::Profile::from_spec(&spec, core);
                    {
                        let mut guard = store.lock().unwrap();
                        guard.add_profile(profile);
                        crate::persist::save(&guard);
                    }

                    let guard = store.lock().unwrap();
                    publish_groups(&ui, &guard, &pings);
                    ui.set_selected_id(guard.selected_id.clone().unwrap_or_default().into());
                    drop(guard);

                    push_log(&ui, &logs, format!("imported {name} for {}", core.label()));
                    notify_probe_bypass_change(&ui, &logs);
                }
                Err(error) => {
                    push_log(&ui, &logs, format!("import failed: {error}"));
                    set_status(&ui, "Import failed");
                }
            }
        });
    }

    {
        let weak = ui.as_weak();
        ui.on_file_import(move || {
            let Some(_ui) = weak.upgrade() else { return };
            #[cfg(target_os = "android")]
            crate::open_import_file();
            #[cfg(not(target_os = "android"))]
            pick_import_file();
        });
    }

    {
        let weak = ui.as_weak();
        let store = store.clone();
        let logs = logs.clone();
        ui.on_save_settings(
            move |socks,
                  http,
                  system_proxy,
                  custom_dns,
                  split_mode,
                  split_apps,
                  bypass_cidrs,
                  tunnel_routes,
                  subscription_ua,
                  reconnect_attempts,
                  reconnect_max_delay,
                  dns_cache_ttl|
                  -> bool {
                let Some(ui) = weak.upgrade() else {
                    return false;
                };
                let socks_port: u16 = match socks.as_str().parse() {
                    Ok(port) => port,
                    Err(_) => {
                        push_log(&ui, &logs, "invalid SOCKS port".to_string());
                        return false;
                    }
                };
                let http_port: u16 = match http.as_str().parse() {
                    Ok(port) => port,
                    Err(_) => {
                        push_log(&ui, &logs, "invalid HTTP port".to_string());
                        return false;
                    }
                };
                let reconnect_attempts: u32 = match reconnect_attempts.trim().parse() {
                    Ok(attempts) => attempts,
                    Err(_) => {
                        push_log(
                            &ui,
                            &logs,
                            "invalid reconnect attempts (use 0 for unlimited)".to_string(),
                        );
                        return false;
                    }
                };
                let reconnect_max_delay: u32 = match reconnect_max_delay.trim().parse() {
                    Ok(seconds) if (1..=3600).contains(&seconds) => seconds,
                    _ => {
                        push_log(
                            &ui,
                            &logs,
                            "invalid reconnect max delay (use 1-3600 seconds)".to_string(),
                        );
                        return false;
                    }
                };
                let dns_cache_ttl: u32 = match dns_cache_ttl.trim().parse() {
                    Ok(seconds)
                        if (config::MIN_DNS_CACHE_TTL_SECS..=config::MAX_DNS_CACHE_TTL_SECS)
                            .contains(&seconds) =>
                    {
                        seconds
                    }
                    _ => {
                        push_log(
                            &ui,
                            &logs,
                            format!(
                                "invalid DNS cache TTL (use {}-{} seconds)",
                                config::MIN_DNS_CACHE_TTL_SECS,
                                config::MAX_DNS_CACHE_TTL_SECS
                            ),
                        );
                        return false;
                    }
                };

                let normalized_split = match split_mode.as_str() {
                    "allow" | "exclude" => split_mode.to_string(),
                    _ => "off".to_string(),
                };
                let new_split_apps: Vec<String> = split_apps
                    .split(',')
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
                    .map(ToOwned::to_owned)
                    .collect();
                let path_changed = {
                    let mut guard = store.lock().unwrap();
                    let old = guard.settings.clone();
                    let changed = old.socks_port != socks_port
                        || old.http_port != http_port
                        || old.system_proxy != system_proxy
                        || old.custom_dns.trim() != custom_dns.trim()
                        || old.split_mode != normalized_split
                        || old.split_apps != new_split_apps
                        || old.bypass_cidrs.trim() != bypass_cidrs.trim()
                        || old.tunnel_routes.trim() != tunnel_routes.trim();
                    guard.settings.socks_port = socks_port;
                    guard.settings.http_port = http_port;
                    guard.settings.system_proxy = system_proxy;
                    guard.settings.custom_dns = custom_dns.trim().to_string();
                    guard.settings.split_mode = normalized_split;
                    guard.settings.split_apps = new_split_apps;
                    guard.settings.bypass_cidrs = bypass_cidrs.trim().to_string();
                    guard.settings.tunnel_routes = tunnel_routes.trim().to_string();
                    guard.settings.subscription_ua = subscription_ua.trim().to_string();
                    guard.settings.reconnect_attempts = reconnect_attempts;
                    guard.settings.reconnect_max_delay_secs = reconnect_max_delay;
                    guard.settings.dns_cache_ttl_secs = dns_cache_ttl;
                    sync_dns_cache_settings(&guard.settings);
                    apply_tunnel_options(&guard.settings, &guard.profiles);
                    crate::persist::save(&guard);
                    changed
                };
                if path_changed && (ui.get_connected() || ui.get_busy()) {
                    disconnect_for_path_setting_change(&ui, &logs, "network settings changed");
                } else {
                    apply_system_proxy(&ui, &logs, system_proxy, socks_port, http_port);
                }

                ui.set_socks_port(socks_port.to_string().into());
                ui.set_http_port(http_port.to_string().into());
                ui.set_subscription_ua(subscription_ua.trim().into());
                ui.set_reconnect_attempts(reconnect_attempts.to_string().into());
                ui.set_reconnect_max_delay(reconnect_max_delay.to_string().into());
                ui.set_dns_cache_ttl(dns_cache_ttl.to_string().into());
                push_log(
                    &ui,
                    &logs,
                    format!("settings saved (socks {socks_port}, http {http_port})"),
                );
                true
            },
        );
    }

    {
        let weak = ui.as_weak();
        let store = store.clone();
        let logs = logs.clone();
        ui.on_set_dns_cache_enabled(move |enabled| {
            {
                let mut guard = store.lock().unwrap();
                guard.settings.dns_cache_enabled = enabled;
                sync_dns_cache_settings(&guard.settings);
                crate::persist::save(&guard);
            }
            let Some(ui) = weak.upgrade() else { return };
            ui.set_dns_cache_enabled(enabled);
            push_log(
                &ui,
                &logs,
                if enabled {
                    "endpoint DNS cache enabled".to_string()
                } else {
                    "endpoint DNS cache disabled".to_string()
                },
            );
            if enabled {
                let profile = store.lock().unwrap().selected_profile().cloned();
                if let Some(profile) = profile {
                    resolve_endpoint_async(&ui, &profile);
                }
            }
        });
    }

    {
        let weak = ui.as_weak();
        let store = store.clone();
        let logs = logs.clone();
        ui.on_clear_dns_cache(move || {
            let Some(ui) = weak.upgrade() else { return };
            let removed = clear_endpoint_dns_cache();
            push_log(
                &ui,
                &logs,
                format!("endpoint DNS cache cleared ({removed} entries)"),
            );
            let profile = store.lock().unwrap().selected_profile().cloned();
            if let Some(profile) = profile {
                resolve_endpoint_async(&ui, &profile);
            }
        });
    }

    {
        let weak = ui.as_weak();
        let store = store.clone();
        let logs = logs.clone();
        ui.on_set_system_proxy(move |enabled| {
            let (socks, http, tunnel_mode) = {
                let mut guard = store.lock().unwrap();
                guard.settings.system_proxy = enabled;
                crate::persist::save(&guard);
                (
                    guard.settings.socks_port,
                    guard.settings.http_port,
                    guard.settings.tunnel_mode,
                )
            };
            if let Some(ui) = weak.upgrade() {
                // Disabling the OS proxy in system-proxy-only mode removes the
                // only thing carrying app traffic: disconnect instead of
                // keeping a green Connected state over physical routing.
                if !enabled && !tunnel_mode && ui.get_connected() {
                    disconnect_for_path_setting_change(&ui, &logs, "system proxy disabled");
                    return;
                }
                // Enabling the proxy while disconnected would point the OS at
                // a port that is not listening. Save the preference and apply
                // it when the next connection is ready.
                if enabled && !ui.get_connected() {
                    return;
                }
                apply_system_proxy(&ui, &logs, enabled, socks, http);
            }
        });
    }

    {
        let weak = ui.as_weak();
        let store = store.clone();
        let logs = logs.clone();
        ui.on_set_allow_lan(move |enabled| {
            {
                let mut guard = store.lock().unwrap();
                guard.settings.allow_lan = enabled;
                apply_tunnel_options(&guard.settings, &guard.profiles);
                crate::persist::save(&guard);
            }
            if let Some(ui) = weak.upgrade() {
                ui.set_allow_lan(enabled);
                disconnect_for_path_setting_change(&ui, &logs, "LAN bypass changed");
            }
        });
    }

    {
        let weak = ui.as_weak();
        let store = store.clone();
        let logs = logs.clone();
        ui.on_set_bypass_country(move |code, enabled| {
            let code = code.trim().to_ascii_uppercase();
            if !config::BYPASS_COUNTRIES.contains(&code.as_str()) {
                return;
            }
            {
                let mut guard = store.lock().unwrap();
                guard
                    .settings
                    .bypass_countries
                    .retain(|value| !value.eq_ignore_ascii_case(&code));
                if enabled {
                    guard.settings.bypass_countries.push(code.clone());
                }
                guard.settings.bypass_countries.sort();
                apply_tunnel_options(&guard.settings, &guard.profiles);
                crate::persist::save(&guard);
            }
            if let Some(ui) = weak.upgrade() {
                match code.as_str() {
                    "IR" => ui.set_bypass_ir(enabled),
                    "CN" => ui.set_bypass_cn(enabled),
                    "RU" => ui.set_bypass_ru(enabled),
                    _ => {}
                }
                disconnect_for_path_setting_change(&ui, &logs, "country bypass changed");
            }
        });
    }

    {
        let weak = ui.as_weak();
        let store = store.clone();
        let logs = logs.clone();
        ui.on_set_split_mode(move |mode| {
            let mode = match mode.as_str() {
                "allow" | "exclude" => mode.to_string(),
                _ => "off".to_string(),
            };
            {
                let mut guard = store.lock().unwrap();
                guard.settings.split_mode = mode.clone();
                apply_tunnel_options(&guard.settings, &guard.profiles);
                crate::persist::save(&guard);
            }
            if let Some(ui) = weak.upgrade() {
                ui.set_split_mode(mode.into());
                disconnect_for_path_setting_change(&ui, &logs, "split mode changed");
            }
        });
    }

    {
        ui.on_set_split_apps(move |apps| {
            split_apps_selected(apps.to_string(), String::new());
        });
    }

    {
        let weak = ui.as_weak();
        let store = store.clone();
        let pings = pings.clone();
        let logs = logs.clone();
        ui.on_reload_profiles(move || {
            let Some(ui) = weak.upgrade() else { return };
            let fresh = load_store();
            *store.lock().unwrap() = fresh;
            let guard = store.lock().unwrap();
            publish_groups(&ui, &guard, &pings);
            ui.set_selected_id(guard.selected_id.clone().unwrap_or_default().into());
            drop(guard);
            push_log(&ui, &logs, "profiles reloaded".to_string());
        });
    }

    {
        let weak = ui.as_weak();
        let store = store.clone();
        ui.on_set_theme_mode(move |mode| {
            let Some(ui) = weak.upgrade() else { return };
            let mode = normalize_theme(mode.as_str());
            let accent = {
                let mut guard = store.lock().unwrap();
                guard.settings.theme = mode.to_string();
                crate::persist::save(&guard);
                guard.settings.accent.clone()
            };
            ui.set_theme_mode(mode.into());
            apply_theme(&ui, mode, &accent);
        });
    }

    {
        let weak = ui.as_weak();
        let store = store.clone();
        ui.on_set_compact_layout(move |compact| {
            let Some(ui) = weak.upgrade() else { return };
            {
                let mut guard = store.lock().unwrap();
                if guard.settings.compact_layout == compact {
                    return;
                }
                guard.settings.compact_layout = compact;
                crate::persist::save(&guard);
            }
            ui.set_compact_layout(compact);
        });
    }

    {
        let weak = ui.as_weak();
        let store = store.clone();
        let logs = logs.clone();
        ui.on_set_custom_csd(move |custom| {
            let Some(ui) = weak.upgrade() else { return };
            if store.lock().unwrap().settings.custom_csd == custom {
                return;
            }

            {
                let mut guard = store.lock().unwrap();
                guard.settings.custom_csd = custom;
                crate::persist::save(&guard);
            }
            ui.set_custom_csd(custom);
            // winit can switch decorations on a live Windows window; do it
            // explicitly so the frame and the in-app controls never disagree
            // (the double close button came from a native frame that was
            // still there while custom controls were drawn).
            if !crate::apply_window_decorations(&ui, custom) {
                push_log(
                    &ui,
                    &logs,
                    "window frame saved; restart Bamdad to apply it".to_string(),
                );
                set_status(&ui, "Restart to apply the window frame");
            }
        });
    }

    {
        let weak = ui.as_weak();
        let store = store.clone();
        ui.on_set_accent_mode(move |accent| {
            let Some(ui) = weak.upgrade() else { return };
            let accent = normalize_accent(accent.as_str());
            let theme = {
                let mut guard = store.lock().unwrap();
                guard.settings.accent = accent.to_string();
                crate::persist::save(&guard);
                guard.settings.theme.clone()
            };
            ui.set_accent_mode(accent.into());
            apply_theme(&ui, &theme, accent);
            #[cfg(target_os = "android")]
            crate::android::apply_launcher_accent(accent);
            #[cfg(target_os = "android")]
            crate::android::update_vpn_notification(
                &ui.get_active_profile(),
                &ui.get_total_down_text(),
                &ui.get_total_up_text(),
                accent,
            );
        });
    }

    {
        let weak = ui.as_weak();
        let store = store.clone();
        let logs = logs.clone();
        ui.on_set_language(move |code| {
            let Some(ui) = weak.upgrade() else { return };
            let language = crate::i18n::normalize_preference(code.as_str());
            {
                let mut guard = store.lock().unwrap();
                guard.settings.language = language.clone();
                crate::persist::save(&guard);
            }
            ui.set_language(language.clone().into());
            let selected = crate::i18n::apply_preference(&ui, &language);
            refresh_language_models(&ui);
            push_log(
                &ui,
                &logs,
                format!("language: {selected} (setting {})", language),
            );
        });
    }

    {
        let weak = ui.as_weak();
        let store = store.clone();
        ui.on_set_text_scale(move |scale| {
            let Some(ui) = weak.upgrade() else { return };
            let scale = normalize_text_scale(scale.as_str());
            {
                let mut guard = store.lock().unwrap();
                guard.settings.text_scale = scale.to_string();
                crate::persist::save(&guard);
            }
            ui.set_text_scale(scale.into());
            apply_font_scale(&ui, scale);
        });
    }

    {
        let weak = ui.as_weak();
        ui.on_pick_split_apps(move |current| {
            let Some(ui) = weak.upgrade() else { return };
            let theme = if ui.get_palette_black() {
                "black"
            } else if ui.get_palette_dark() {
                "dark"
            } else {
                "light"
            };
            crate::pick_split_apps(current.as_str(), ui.get_accent_mode().as_str(), theme);
        });
    }

    {
        let weak = ui.as_weak();
        let store = store.clone();
        ui.on_set_kill_switch(move |enabled| {
            {
                let mut guard = store.lock().unwrap();
                guard.settings.kill_switch = enabled;
                crate::persist::save(&guard);
            }
            KILL_SWITCH.store(enabled, Ordering::SeqCst);
            #[cfg(target_os = "android")]
            reset_kill_switch_retry();
            if let Some(ui) = weak.upgrade() {
                ui.set_kill_switch(enabled);
                if !enabled {
                    crate::stop_kill_switch();
                } else if !ui.get_connected() && !ui.get_busy() {
                    crate::start_kill_switch();
                }
            }
        });
    }

    {
        let weak = ui.as_weak();
        let store = store.clone();
        let logs = logs.clone();
        ui.on_set_tunnel_mode(move |enabled| {
            let changed = {
                let mut guard = store.lock().unwrap();
                let changed = guard.settings.tunnel_mode != enabled;
                guard.settings.tunnel_mode = enabled;
                crate::persist::save(&guard);
                changed
            };
            let connected = weak
                .upgrade()
                .map(|ui| ui.get_connected() || ui.get_busy())
                .unwrap_or(false);
            if changed && connected {
                if let Some(ui) = weak.upgrade() {
                    disconnect_for_path_setting_change(&ui, &logs, "tunnel mode changed");
                }
            } else {
                #[cfg(not(target_os = "android"))]
                if !enabled {
                    stop_desktop_tunnel_async();
                }
            }
            let probe: Result<(), String> = if enabled {
                #[cfg(target_os = "android")]
                {
                    Ok(())
                }
                #[cfg(not(target_os = "android"))]
                {
                    crate::desktop_tun::probe()
                }
            } else {
                Ok(())
            };
            if let Some(ui) = weak.upgrade() {
                ui.set_tunnel_mode(enabled);
                if let Err(error) = &probe {
                    push_log(&ui, &logs, format!("tunnel mode unavailable: {error}"));
                    set_status(&ui, "Tunnel mode unavailable");
                }
                push_log(
                    &ui,
                    &logs,
                    if enabled {
                        "tunnel mode enabled; the desktop tunnel starts on the next connect"
                            .to_string()
                    } else {
                        "tunnel mode disabled".to_string()
                    },
                );
            }
        });
    }

    {
        let weak = ui.as_weak();
        let logs = logs.clone();
        ui.on_clear_logs(move || {
            let Some(ui) = weak.upgrade() else { return };
            logs.lock().unwrap().clear_lines();
            publish_logs(&ui, &logs);
        });
    }

    {
        let weak = ui.as_weak();
        let logs = logs.clone();
        ui.on_test_proxy(move || {
            let weak = weak.clone();
            let logs = logs.clone();
            std::thread::spawn(move || {
                use std::net::{SocketAddr, TcpStream};
                let port = VPN_SOCKS_PORT.load(Ordering::Relaxed);
                let addr = SocketAddr::from(([127, 0, 0, 1], port));
                let message =
                    if TcpStream::connect_timeout(&addr, Duration::from_millis(300)).is_err() {
                        format!("test: SOCKS 127.0.0.1:{port} is not running")
                    } else {
                        match proxy_probe(port) {
                            ProxyProbe::Ok(message)
                            | ProxyProbe::Dns(message)
                            | ProxyProbe::Failed(message) => message,
                        }
                    };
                #[cfg(target_os = "android")]
                crate::logcat(&message);
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(ui) = weak.upgrade() {
                        push_log(&ui, &logs, message);
                    }
                });
            });
        });
    }

    {
        let weak = ui.as_weak();
        let logs = logs.clone();
        ui.on_copy_logs(move || {
            if let Some(ui) = weak.upgrade() {
                let text = redacted_log_text(&logs);
                crate::copy_logs(&text);
                push_log(&ui, &logs, "logs copied to the clipboard".to_string());
            }
        });
    }

    {
        let weak = ui.as_weak();
        let logs = logs.clone();
        ui.on_share_logs(move || {
            if let Some(ui) = weak.upgrade() {
                let text = redacted_log_text(&logs);
                crate::share_logs(&text);
                push_log(&ui, &logs, "logs ready to share".to_string());
            }
        });
    }

    {
        let weak = ui.as_weak();
        let store = store.clone();
        let logs = logs.clone();
        ui.on_diagnostics(move || {
            let Some(ui) = weak.upgrade() else { return };
            let text = diagnostics_text(&ui, &store, &logs);
            save_diagnostics_file(&ui, &logs, &text);
        });
    }

    {
        let logs = logs.clone();
        ui.on_check_updates(move || {
            check_for_updates_async(logs.clone());
        });
    }

    {
        let logs = logs.clone();
        let engine = engine.clone();
        let store = store.clone();
        ui.on_install_update(move || {
            install_update_async(logs.clone(), engine.clone(), store.clone());
        });
    }

    {
        ui.on_start_update_download(move || {
            start_update_download_async();
        });
    }

    {
        ui.on_pause_update_download(move || {
            pause_update_download();
        });
    }

    {
        ui.on_resume_update_download(move || {
            resume_update_download_async();
        });
    }

    {
        ui.on_cancel_update_download(move || {
            cancel_update_download();
        });
    }

    {
        let weak = ui.as_weak();
        ui.on_request_close(move || {
            let Some(ui) = weak.upgrade() else { return };
            // Nothing to disconnect: closing can be immediate. Only the
            // possibility of tearing down a live tunnel is worth a prompt.
            if !ui.get_connected() && !ui.get_busy() {
                let _ = ui.window().hide();
                slint::quit_event_loop().ok();
                return;
            }
            ui.set_close_open(true);
        });
    }

    {
        let weak = ui.as_weak();
        ui.on_confirm_close(move || {
            let _ = weak.upgrade().map(|ui| ui.window().hide());
            slint::quit_event_loop().ok();
        });
    }

    {
        let weak = ui.as_weak();
        let logs = logs.clone();
        ui.on_copy_text(move |text| {
            let Some(ui) = weak.upgrade() else { return };
            if text.trim().is_empty() {
                return;
            }
            #[cfg(target_os = "android")]
            {
                crate::copy_logs(text.as_str());
            }
            #[cfg(not(target_os = "android"))]
            {
                match arboard::Clipboard::new()
                    .and_then(|mut clipboard| clipboard.set_text(text.to_string()))
                {
                    Ok(()) => show_toast(&ui, "Copied to the clipboard".into(), 2),
                    Err(error) => {
                        push_log(&ui, &logs, format!("could not copy: {error}"));
                    }
                }
            }
        });
    }

    {
        let weak = ui.as_weak();
        let logs = logs.clone();
        ui.on_open_url(move |url| {
            let Some(ui) = weak.upgrade() else { return };
            let url = url.to_string();
            if !(url.starts_with("https://") || url.starts_with("http://")) {
                return;
            }
            #[cfg(not(target_os = "android"))]
            {
                if let Err(error) = open_in_browser(&url) {
                    push_log(&ui, &logs, format!("could not open browser: {error}"));
                }
            }
            #[cfg(target_os = "android")]
            {
                let _ = &ui;
                crate::open_external_url(&url);
            }
        });
    }

    {
        let weak = ui.as_weak();
        let store = store.clone();
        let logs = logs.clone();
        ui.on_share_raw_logs(move || {
            let Some(ui) = weak.upgrade() else { return };
            let dismissed = store
                .lock()
                .map(|guard| guard.settings.raw_logs_warning)
                .unwrap_or(false);
            if dismissed {
                share_raw_logs(&ui, &logs);
                return;
            }
            let minutes = session_minutes();
            open_warning(
                &ui,
                PendingWarning::RawLogs,
                "Share raw logs?",
                format!(
                    "This log contains sensitive information about your connections and subscriptions since about {minutes} minutes ago. Anyone with the file can read provider URLs, server addresses, and errors. Share the raw log?"
                ),
                "Share raw log",
            );
        });
    }

    {
        let weak = ui.as_weak();
        let logs = logs.clone();
        ui.on_export_backup(move || {
            let Some(ui) = weak.upgrade() else { return };
            let _ = &logs;
            open_warning_with(
                &ui,
                PendingWarning::BackupExport,
                "Export backup?",
                "The backup includes subscription URLs, server credentials and all preferences in plain text. Store it somewhere safe.".to_string(),
                "Export backup",
                false,
            );
        });
    }

    {
        let weak = ui.as_weak();
        ui.on_import_backup(move || {
            let _ = &weak;
            pick_backup_file();
        });
    }

    {
        let weak = ui.as_weak();
        ui.on_warn_cancel(move || {
            if let Some(ui) = weak.upgrade() {
                WARNING_ACTION.lock().unwrap().take();
                ui.set_warn_open(false);
            }
        });
    }

    {
        let weak = ui.as_weak();
        let store = store.clone();
        let pings = pings.clone();
        let logs = logs.clone();
        ui.on_warn_confirm(move || {
            let Some(ui) = weak.upgrade() else { return };
            let dont_show = ui.get_warn_dont_show();
            let action = WARNING_ACTION.lock().unwrap().take();
            ui.set_warn_open(false);
            match action {
                Some(PendingWarning::RawLogs) => {
                    if dont_show {
                        if let Ok(mut guard) = store.lock() {
                            guard.settings.raw_logs_warning = true;
                            crate::persist::save(&guard);
                        }
                    }
                    share_raw_logs(&ui, &logs);
                }
                Some(PendingWarning::HttpSubscription(url)) => {
                    if dont_show {
                        if let Ok(mut guard) = store.lock() {
                            guard.settings.http_warning = true;
                            crate::persist::save(&guard);
                        }
                    }
                    *HTTP_WARNING_BYPASS.lock().unwrap() = Some(url.clone());
                    ui.invoke_add_subscription_url(url.into());
                }
                Some(PendingWarning::BackupExport) => {
                    let result = store
                        .lock()
                        .map_err(|_| "store is busy".to_string())
                        .and_then(|guard| crate::backup::serialize(&guard));
                    match result {
                        Ok(json) => save_backup_file(&ui, &logs, &json),
                        Err(error) => {
                            push_log(&ui, &logs, format!("backup export: {error}"));
                            set_status(&ui, "Backup failed");
                        }
                    }
                }
                Some(PendingWarning::BackupImport(imported)) => {
                    apply_backup(&ui, &store, &pings, &logs, imported);
                }
                None => {}
            }
        });
    }

    {
        let weak = ui.as_weak();
        let logs = logs.clone();
        ui.on_open_menu(move || {
            if let Some(ui) = weak.upgrade() {
                ui.set_menu_open(true);
                ui.set_import_open(false);
                push_log(&ui, &logs, "choose how to add a profile".to_string());
            }
        });
    }

    {
        let weak = ui.as_weak();
        ui.on_close_menu(move || {
            if let Some(ui) = weak.upgrade() {
                ui.set_menu_open(false);
            }
        });
    }

    {
        let weak = ui.as_weak();
        ui.on_open_import(move || {
            if let Some(ui) = weak.upgrade() {
                ui.set_menu_open(false);
                ui.set_import_open(true);
            }
        });
    }

    {
        let weak = ui.as_weak();
        ui.on_close_import(move || {
            if let Some(ui) = weak.upgrade() {
                ui.set_import_open(false);
            }
        });
    }

    {
        let weak = ui.as_weak();
        let logs = logs.clone();
        ui.on_paste_import(move || {
            if let Some(ui) = weak.upgrade() {
                let text = crate::read_clipboard();
                let text = text.trim();
                if text.is_empty() {
                    push_log(&ui, &logs, "clipboard is empty".to_string());
                    return;
                }
                ui.set_link_input(text.into());
                ui.set_menu_open(false);
                ui.set_import_open(true);
                push_log(&ui, &logs, "clipboard loaded".to_string());
            }
        });
    }

    {
        let weak = ui.as_weak();
        ui.on_add_subscription(move || {
            if let Some(ui) = weak.upgrade() {
                ui.set_menu_open(false);
                ui.set_subscription_url("".into());
                ui.set_subscription_open(true);
            }
        });
    }

    {
        let weak = ui.as_weak();
        ui.on_close_subscription(move || {
            if let Some(ui) = weak.upgrade() {
                ui.set_subscription_open(false);
                ui.set_subscription_url("".into());
            }
        });
    }

    {
        let weak = ui.as_weak();
        let store = store.clone();
        let pings = pings.clone();
        let logs = logs.clone();
        ui.on_add_subscription_url(move |url| {
            let Some(ui) = weak.upgrade() else { return };
            let url = url.trim().to_string();
            if url.is_empty() {
                return;
            }
            let loopback = url::Url::parse(&url)
                .ok()
                .and_then(|parsed| {
                    parsed
                        .host_str()
                        .map(|host| host == "127.0.0.1" || host == "localhost" || host == "::1")
                })
                .unwrap_or(false);
            let warnings_disabled = store
                .lock()
                .map(|guard| guard.settings.http_warning)
                .unwrap_or(false);
            let bypass = HTTP_WARNING_BYPASS.lock().unwrap().take();
            if url.starts_with("http://")
                && !loopback
                && !warnings_disabled
                && bypass.as_deref() != Some(url.as_str())
            {
                open_warning(
                    &ui,
                    PendingWarning::HttpSubscription(url),
                    "Unencrypted subscription",
                    "This subscription uses plain HTTP. The provider URL and any credentials can be read or changed on the network. Continue?".to_string(),
                    "Continue",
                );
                return;
            }
            ui.set_subscription_open(false);
            ui.set_subscription_url("".into());

            let group_id = config::new_id();
            let group_name = subscription_name(&url);
            let placeholder = subscription_placeholder(&group_id, &group_name, &url);
            let placeholder_id = placeholder.id.clone();
            {
                let mut guard = store.lock().unwrap();
                guard.profiles.push(placeholder);
                guard
                    .group_order
                    .insert(group_id.clone(), vec![placeholder_id]);
                crate::persist::save(&guard);
            }
            GROUP_STATE.with(|state| {
                state.borrow_mut().insert(group_id.clone(), true);
            });
            let update_generation = {
                let guard = store.lock().unwrap();
                begin_group_update(&ui, &guard, &pings, &group_id)
            };
            let update_label = group_name.clone();
            let proxy_port = subscription_proxy_port(&ui, &store);
            let user_agent = {
                let guard = store.lock().unwrap();
                config::subscription_user_agent(&guard.settings)
            };
            push_log(&ui, &logs, "fetching subscription…".to_string());

            let weak = weak.clone();
            let store = store.clone();
            let pings = pings.clone();
            let logs = logs.clone();
            std::thread::spawn(move || {
                let result = fetch_subscription(&url, proxy_port, &user_agent);
                let _ = slint::invoke_from_event_loop(move || {
                    let Some(ui) = weak.upgrade() else { return };
                    match result {
                        Ok((new_name, meta, nodes)) if !nodes.is_empty() => {
                            let previous = store.lock().unwrap().selected_profile().cloned();
                            let selected_key = previous
                                .as_ref()
                                .filter(|profile| profile.group_key() == group_id)
                                .and_then(|profile| profile.source.as_deref())
                                .map(subscription_node_key);
                            let mut guard = store.lock().unwrap();
                            // The user may have deleted the loading row while
                            // the request was in flight.
                            if !guard
                                .profiles
                                .iter()
                                .any(|profile| profile.group_key() == group_id)
                            {
                                return;
                            }
                            let current_name = guard
                                .profiles
                                .iter()
                                .find(|profile| profile.group_key() == group_id)
                                .and_then(|profile| profile.group_name.clone())
                                .unwrap_or_else(|| group_name.clone());
                            let group_name = if guard.group_name_customized.contains(&group_id) {
                                current_name
                            } else {
                                new_name.unwrap_or(current_name)
                            };
                            let mut first_id = None;
                            let mut keep_id = None;
                            let mut replacement = Vec::with_capacity(nodes.len());
                            for mut node in nodes {
                                node.group_id = Some(group_id.clone());
                                node.group_name = Some(group_name.clone());
                                node.group_url = Some(url.clone());
                                if first_id.is_none() {
                                    first_id = Some(node.id.clone());
                                }
                                if keep_id.is_none()
                                    && selected_key.as_ref()
                                        == node
                                            .source
                                            .as_deref()
                                            .map(subscription_node_key)
                                            .as_ref()
                                {
                                    keep_id = Some(node.id.clone());
                                }
                                replacement.push(node);
                            }
                            let first_id = first_id.unwrap_or_default();
                            guard.set_subscription_meta(&url, meta);
                            guard.replace_group(&group_id, replacement);
                            let order: Vec<String> = guard
                                .profiles
                                .iter()
                                .filter(|profile| profile.group_key() == group_id)
                                .map(|profile| profile.id.clone())
                                .collect();
                            guard.group_order.insert(group_id.clone(), order);
                            let selected = keep_id.unwrap_or_else(|| first_id.clone());
                            guard.selected_id = Some(selected.clone());
                            guard.selected = guard
                                .profiles
                                .iter()
                                .find(|profile| profile.id == selected)
                                .map(|profile| profile.name.clone());
                            crate::persist::save(&guard);
                            publish_groups(&ui, &guard, &pings);
                            ui.set_selected_id(selected.into());
                            let count = guard
                                .profiles
                                .iter()
                                .filter(|profile| profile.group_key() == group_id)
                                .count();
                            drop(guard);
                            push_log(&ui, &logs, format!("subscription added: {count} configs"));
                            notify_probe_bypass_change(&ui, &logs);
                            finish_group_update(
                                &ui,
                                &store,
                                &pings,
                                &group_id,
                                update_generation,
                                2,
                                &update_label,
                                String::new(),
                            );
                        }
                        Ok(_) => {
                            let mut guard = store.lock().unwrap();
                            mark_subscription_failed(
                                &mut guard,
                                &group_id,
                                "no supported configs in the response",
                            );
                            crate::persist::save(&guard);
                            publish_groups(&ui, &guard, &pings);
                            drop(guard);
                            push_log(
                                &ui,
                                &logs,
                                "subscription contains no supported configs".to_string(),
                            );
                            finish_group_update(
                                &ui,
                                &store,
                                &pings,
                                &group_id,
                                update_generation,
                                3,
                                &update_label,
                                "no supported configs in the response".to_string(),
                            );
                        }
                        Err(error) => {
                            let message = error.to_string();
                            let mut guard = store.lock().unwrap();
                            mark_subscription_failed(&mut guard, &group_id, &message);
                            crate::persist::save(&guard);
                            publish_groups(&ui, &guard, &pings);
                            drop(guard);
                            push_log(&ui, &logs, format!("subscription failed: {message}"));
                            finish_group_update(
                                &ui,
                                &store,
                                &pings,
                                &group_id,
                                update_generation,
                                3,
                                &update_label,
                                message,
                            );
                        }
                    }
                });
            });
        });
    }

    {
        let weak = ui.as_weak();
        ui.on_add_manual(move || {
            if let Some(ui) = weak.upgrade() {
                ui.set_menu_open(false);
                ui.set_manual_open(true);
            }
        });
    }

    {
        let weak = ui.as_weak();
        ui.on_add_url(move |raw| {
            let Some(ui) = weak.upgrade() else { return };
            let raw = raw.trim().to_string();
            if raw.is_empty() {
                return;
            }
            if raw.starts_with("http://") || raw.starts_with("https://") {
                ui.invoke_add_subscription_url(raw.into());
            } else {
                ui.invoke_import_link(raw.into());
            }
        });
    }

    {
        let weak = ui.as_weak();
        let store = store.clone();
        let pings = pings.clone();
        let logs = logs.clone();
        ui.on_create_manual(move |draft| -> bool {
            let Some(ui) = weak.upgrade() else {
                return false;
            };
            let (text, name_hint, native) = match manual_profile_text(&draft) {
                Ok(value) => value,
                Err(error) => {
                    push_log(&ui, &logs, format!("create profile: {error}"));
                    set_status(&ui, "Invalid profile");
                    return false;
                }
            };
            if !native {
                ui.invoke_import_link(text.into());
                return true;
            }
            let Some(profile) =
                bamdad_core::native::profile_from_config(Some(name_hint.as_str()), text.as_str())
            else {
                push_log(
                    &ui,
                    &logs,
                    "create profile: could not parse the generated config",
                );
                set_status(&ui, "Invalid profile");
                return false;
            };
            let label = profile.name.clone();
            {
                let mut guard = store.lock().unwrap();
                guard.add_profile(profile);
                crate::persist::save(&guard);
            }
            let guard = store.lock().unwrap();
            publish_groups(&ui, &guard, &pings);
            ui.set_selected_id(guard.selected_id.clone().unwrap_or_default().into());
            drop(guard);
            push_log(&ui, &logs, format!("imported {label}"));
            set_status(&ui, "Imported");
            notify_probe_bypass_change(&ui, &logs);
            true
        });
    }

    {
        let weak = ui.as_weak();
        ui.on_split_icons_width(move |width| {
            let Some(ui) = weak.upgrade() else { return };
            SPLIT_ICONS_WIDTH.store(width.to_bits(), Ordering::SeqCst);
            let apps: Vec<crate::SplitApp> = ui.get_split_apps().iter().collect();
            update_split_strip(&ui, &apps, width);
        });
    }

    {
        let weak = ui.as_weak();
        ui.on_scan_qr(move || {
            if weak.upgrade().is_some() {
                #[cfg(target_os = "android")]
                crate::scan_qr();
            }
        });
    }

    {
        let weak = ui.as_weak();
        let runtime = runtime.clone();
        let store = store.clone();
        let pings = pings.clone();
        ui.on_ping_profile(move |id| {
            begin_ping_batch(&weak, &runtime, &store, &pings, vec![id.to_string()]);
        });
    }

    {
        let weak = ui.as_weak();
        let store = store.clone();
        let pings = pings.clone();
        ui.on_toggle_group(move |id| {
            let Some(ui) = weak.upgrade() else { return };
            GROUP_STATE.with(|state| {
                let mut state = state.borrow_mut();
                let value = state.entry(id.to_string()).or_insert(true);
                *value = !*value;
            });
            let guard = store.lock().unwrap();
            publish_groups(&ui, &guard, &pings);
        });
    }

    {
        let weak = ui.as_weak();
        let runtime = runtime.clone();
        let store = store.clone();
        let pings = pings.clone();
        ui.on_ping_group(move |id| {
            let ids: Vec<String> = {
                let guard = store.lock().unwrap();
                guard
                    .profiles
                    .iter()
                    .filter(|profile| profile.group_key() == id.as_str())
                    .map(|profile| profile.id.clone())
                    .collect()
            };
            begin_ping_batch(&weak, &runtime, &store, &pings, ids);
        });
    }

    {
        let weak = ui.as_weak();
        let store = store.clone();
        let pings = pings.clone();
        let logs = logs.clone();
        ui.on_delete_group(move |id| {
            let Some(ui) = weak.upgrade() else { return };
            ui.set_group_menu_open(false);
            let removed = {
                let mut guard = store.lock().unwrap();
                let removed = guard.remove_group(id.as_str());
                if removed {
                    crate::persist::save(&guard);
                }
                removed
            };
            if removed {
                let guard = store.lock().unwrap();
                publish_groups(&ui, &guard, &pings);
                ui.set_selected_id(guard.selected_id.clone().unwrap_or_default().into());
                drop(guard);
                push_log(&ui, &logs, "subscription deleted".to_string());
            }
        });
    }

    {
        let weak = ui.as_weak();
        let store = store.clone();
        ui.on_open_group_menu(move |id| {
            let Some(ui) = weak.upgrade() else { return };
            let (name, is_default) = {
                let guard = store.lock().unwrap();
                if id.as_str() == "default" {
                    (guard.default_group_name.clone(), true)
                } else {
                    let Some(node) = guard
                        .profiles
                        .iter()
                        .find(|profile| profile.group_key() == id.as_str())
                    else {
                        return;
                    };
                    (node.group_title(), false)
                }
            };
            ui.set_group_menu_id(id.clone());
            ui.set_group_menu_name(name.into());
            ui.set_group_menu_default(is_default);
            ui.set_group_menu_open(true);
        });
    }

    {
        let weak = ui.as_weak();
        ui.on_close_group_menu(move || {
            if let Some(ui) = weak.upgrade() {
                ui.set_group_menu_open(false);
            }
        });
    }

    {
        let weak = ui.as_weak();
        let store = store.clone();
        let pings = pings.clone();
        let logs = logs.clone();
        ui.on_clear_group(move |id| {
            let Some(ui) = weak.upgrade() else { return };
            let mut guard = store.lock().unwrap();
            let before = guard.profiles.len();
            if id.as_str() == "default" {
                guard.profiles.retain(|profile| profile.group_id.is_some());
            } else {
                guard
                    .profiles
                    .retain(|profile| profile.group_key() != id.as_str());
            }
            let removed = before - guard.profiles.len();
            if removed > 0 {
                if guard
                    .selected_id
                    .as_ref()
                    .is_some_and(|selected| guard.profile_by_id(selected).is_none())
                {
                    guard.selected_id = guard.profiles.first().map(|profile| profile.id.clone());
                }
                guard.selected = guard
                    .selected_id
                    .as_ref()
                    .and_then(|selected| guard.profile_by_id(selected))
                    .map(|profile| profile.name.clone());
                crate::persist::save(&guard);
                publish_groups(&ui, &guard, &pings);
                ui.set_selected_id(guard.selected_id.clone().unwrap_or_default().into());
                drop(guard);
                push_log(&ui, &logs, format!("{removed} configs deleted"));
            }
        });
    }

    {
        let weak = ui.as_weak();
        let store = store.clone();
        let pings = pings.clone();
        ui.on_sort_group_latency(move |group_id| {
            let Some(ui) = weak.upgrade() else { return };
            let mut guard = store.lock().unwrap();
            let ping_map = pings.lock().unwrap();
            let mut nodes: Vec<(usize, String)> = guard
                .profiles
                .iter()
                .enumerate()
                .filter(|(_, profile)| profile.group_key() == group_id.as_str())
                .map(|(index, profile)| (index, profile.id.clone()))
                .collect();
            nodes.sort_by_key(|(index, id)| {
                let (rank, ms) = match ping_map.get(id) {
                    Some((text, state)) if *state == 2 || *state == 3 => {
                        (0u8, latency_ms(text).unwrap_or(u64::MAX))
                    }
                    Some((_, 1)) => (1u8, u64::MAX),
                    Some((_, 4)) => (2u8, u64::MAX),
                    _ => (3u8, u64::MAX),
                };
                (rank, ms, *index)
            });
            let ids: Vec<String> = nodes.into_iter().map(|(_, id)| id).collect();
            guard.group_order.insert(group_id.to_string(), ids);
            crate::persist::save(&guard);
            drop(ping_map);
            publish_groups(&ui, &guard, &pings);
        });
    }

    {
        let weak = ui.as_weak();
        let store = store.clone();
        let pings = pings.clone();
        let logs = logs.clone();
        ui.on_reset_config_order(move |group_id| {
            let Some(ui) = weak.upgrade() else { return };
            let mut guard = store.lock().unwrap();
            if guard.group_order.remove(group_id.as_str()).is_some() {
                crate::persist::save(&guard);
                publish_groups(&ui, &guard, &pings);
                drop(guard);
                push_log(&ui, &logs, "custom ordering reset".to_string());
            }
        });
    }

    {
        let weak = ui.as_weak();
        let store = store.clone();
        ui.on_open_config_menu(move |id| {
            let Some(ui) = weak.upgrade() else { return };
            let prepared = {
                let guard = store.lock().unwrap();
                let Some(profile) = guard.profile_by_id(id.as_str()) else {
                    return;
                };
                (
                    profile.name.clone(),
                    profile.transport == bamdad_core::Transport::OpenVpn,
                )
            };
            ui.set_config_menu_id(id.clone());
            ui.set_config_menu_name(prepared.0.into());
            ui.set_config_menu_credentials(prepared.1);
            ui.set_config_menu_open(true);
        });
    }

    {
        let weak = ui.as_weak();
        ui.on_close_config_menu(move || {
            if let Some(ui) = weak.upgrade() {
                ui.set_config_menu_open(false);
            }
        });
    }

    {
        let weak = ui.as_weak();
        let store = store.clone();
        ui.on_open_credentials(move |id| {
            let Some(ui) = weak.upgrade() else { return };
            open_credentials_dialog(&ui, &store, id.as_str());
        });
    }

    {
        let weak = ui.as_weak();
        ui.on_close_credentials(move || {
            *PENDING_CONNECT.lock().unwrap() = None;
            if let Some(ui) = weak.upgrade() {
                ui.set_credentials_open(false);
            }
        });
    }

    {
        let weak = ui.as_weak();
        let store = store.clone();
        let pings = pings.clone();
        let engine = engine.clone();
        let logs = logs.clone();
        ui.on_save_credentials(move |user, pass| {
            let Some(ui) = weak.upgrade() else { return };
            let target = CREDENTIALS_TARGET.lock().unwrap().clone();
            {
                let mut guard = store.lock().unwrap();
                let user = user.trim().to_string();
                let pass = pass.to_string();
                if let Some(profile) = guard.profiles.iter_mut().find(|p| p.id == target) {
                    profile.auth_user = if user.is_empty() { None } else { Some(user) };
                    profile.auth_pass = if pass.is_empty() { None } else { Some(pass) };
                }
                crate::persist::save(&guard);
                publish_groups(&ui, &guard, &pings);
            }
            ui.set_credentials_open(false);
            if PENDING_CONNECT.lock().unwrap().take().as_deref() == Some(target.as_str()) {
                let ready = store
                    .lock()
                    .unwrap()
                    .profile_by_id(&target)
                    .map(|profile| !openvpn_needs_auth(profile))
                    .unwrap_or(false);
                if ready {
                    start_connection(&ui, &store, &engine, &logs, false);
                }
            }
        });
    }

    {
        let weak = ui.as_weak();
        ui.on_request_rename(move |target, title, name| {
            if let Some(ui) = weak.upgrade() {
                ui.set_rename_target(target.clone());
                ui.set_rename_title(title.clone());
                ui.set_rename_name(name.clone());
                ui.set_rename_open(true);
            }
        });
    }

    {
        let weak = ui.as_weak();
        ui.on_close_rename(move || {
            if let Some(ui) = weak.upgrade() {
                ui.set_rename_open(false);
            }
        });
    }

    {
        let weak = ui.as_weak();
        let store = store.clone();
        let pings = pings.clone();
        ui.on_save_rename(move |target, name| {
            let Some(ui) = weak.upgrade() else { return };
            let name = name.trim();
            if name.is_empty() {
                return;
            }
            let mut guard = store.lock().unwrap();
            if let Some(id) = target.as_str().strip_prefix("config:") {
                if let Some(profile) = guard.profiles.iter_mut().find(|profile| profile.id == id) {
                    profile.name = name.to_string();
                    profile.name_customized = true;
                }
            } else if target.as_str() == "group:default" {
                guard.default_group_name = name.to_string();
            }
            guard.selected = guard
                .selected_id
                .as_ref()
                .and_then(|selected| guard.profile_by_id(selected))
                .map(|profile| profile.name.clone());
            crate::persist::save(&guard);
            publish_groups(&ui, &guard, &pings);
            ui.set_rename_open(false);
        });
    }

    {
        let weak = ui.as_weak();
        let store = store.clone();
        let pings = pings.clone();
        let logs = logs.clone();
        ui.on_delete_config(move |id| {
            let Some(ui) = weak.upgrade() else { return };
            let mut guard = store.lock().unwrap();
            if !guard.remove_profile(id.as_str()) {
                return;
            }
            if guard.selected_id.is_none() {
                guard.selected_id = guard.profiles.first().map(|profile| profile.id.clone());
            }
            guard.selected = guard
                .selected_id
                .as_ref()
                .and_then(|selected| guard.profile_by_id(selected))
                .map(|profile| profile.name.clone());
            crate::persist::save(&guard);
            publish_groups(&ui, &guard, &pings);
            ui.set_selected_id(guard.selected_id.clone().unwrap_or_default().into());
            drop(guard);
            push_log(&ui, &logs, "config deleted".to_string());
        });
    }

    {
        let weak = ui.as_weak();
        let store = store.clone();
        let logs = logs.clone();
        ui.on_edit_config(move |id| {
            let Some(ui) = weak.upgrade() else { return };
            let info = {
                let guard = store.lock().unwrap();
                guard.profile_by_id(id.as_str()).map(|profile| {
                    (
                        profile.name.clone(),
                        profile_config_text(profile),
                        profile.core.label().to_string(),
                        profile.protocol.clone(),
                    )
                })
            };
            let Some((name, text, core, protocol)) = info else {
                return;
            };
            if text.trim().is_empty() {
                push_log(&ui, &logs, "this config has no editable body".to_string());
                return;
            }
            ui.set_config_menu_open(false);
            #[cfg(target_os = "android")]
            {
                let theme = if ui.get_palette_black() {
                    "black"
                } else if ui.get_palette_dark() {
                    "dark"
                } else {
                    "light"
                };
                crate::edit_config_native(
                    id.as_str(),
                    name.as_str(),
                    text.as_str(),
                    ui.get_accent_mode().as_str(),
                    theme,
                );
            }
            #[cfg(not(target_os = "android"))]
            {
                *EDITOR_CONTEXT.lock().unwrap() = (core.clone(), protocol.clone());
                apply_editor_preview(&ui, &text, &core, &protocol);
                ui.set_edit_config_core(core.into());
                ui.set_edit_config_protocol(protocol.into());
                ui.set_edit_config_id(id.clone());
                ui.set_edit_config_name(name.into());
                ui.set_edit_config_text(text.into());
                ui.set_edit_config_open(true);
            }
        });
    }

    {
        let weak = ui.as_weak();
        let store = store.clone();
        let logs = logs.clone();
        ui.on_share_config(move |id| {
            let Some(ui) = weak.upgrade() else { return };
            let share = {
                let guard = store.lock().unwrap();
                guard.profile_by_id(id.as_str()).map(profile_share)
            };
            let Some((name, text)) = share else { return };
            ui.set_config_menu_open(false);
            if text.trim().is_empty() {
                push_log(&ui, &logs, "this config has no body to share".to_string());
                return;
            }
            #[cfg(target_os = "android")]
            {
                crate::share_config(&name, &text);
                push_log(&ui, &logs, format!("sharing {name}"));
            }
            #[cfg(not(target_os = "android"))]
            {
                match arboard::Clipboard::new().and_then(|mut clipboard| clipboard.set_text(text)) {
                    Ok(()) => push_log(&ui, &logs, format!("{name} copied to the clipboard")),
                    Err(error) => {
                        push_log(&ui, &logs, format!("share failed: {error}"));
                    }
                }
            }
        });
    }

    {
        let weak = ui.as_weak();
        let store = store.clone();
        let logs = logs.clone();
        ui.on_show_qr(move |id| {
            let Some(ui) = weak.upgrade() else { return };
            let share = {
                let guard = store.lock().unwrap();
                guard.profile_by_id(id.as_str()).map(profile_share)
            };
            let Some((name, text)) = share else { return };
            if text.trim().is_empty() {
                push_log(&ui, &logs, "this config has no body to share".to_string());
                return;
            }
            match qr_image(&text) {
                Some(image) => {
                    ui.set_qr_name(name.into());
                    ui.set_qr_id(id);
                    ui.set_qr_image(image);
                    ui.set_qr_open(true);
                }
                None => push_log(
                    &ui,
                    &logs,
                    "this profile is too large for a QR code; use Share instead".to_string(),
                ),
            }
        });
    }

    {
        let weak = ui.as_weak();
        ui.on_highlight_config(move |text| {
            if let Some(ui) = weak.upgrade() {
                let (core, protocol) = EDITOR_CONTEXT.lock().unwrap().clone();
                apply_editor_preview(&ui, text.as_str(), &core, &protocol);
            }
        });
    }

    {
        let weak = ui.as_weak();
        let store = store.clone();
        let pings = pings.clone();
        let logs = logs.clone();
        ui.on_save_edit_config(move |id, text| -> bool {
            let Some(ui) = weak.upgrade() else {
                return false;
            };
            let updated =
                apply_edited_config(id.as_str(), text.as_str(), &ui, &store, &pings, &logs);
            if updated {
                ui.set_edit_config_open(false);
            }
            updated
        });
    }

    {
        let weak = ui.as_weak();
        let store = store.clone();
        ui.on_edit_group(move |id| {
            let Some(ui) = weak.upgrade() else { return };
            if id.as_str() == "default" {
                return;
            }
            let (name, url, interval, provider_interval) = {
                let guard = store.lock().unwrap();
                let Some(node) = guard
                    .profiles
                    .iter()
                    .find(|profile| profile.group_key() == id.as_str())
                else {
                    return;
                };
                let url = node.group_url.clone().unwrap_or_default();
                let meta = guard.subscription_meta(&url);
                let interval = meta
                    .and_then(|meta| meta.interval_override_hours)
                    .map(|hours| hours.to_string())
                    .unwrap_or_default();
                let provider_interval = meta
                    .and_then(|meta| meta.update_interval_hours)
                    .map(|hours| hours.to_string())
                    .unwrap_or_default();
                (node.group_title(), url, interval, provider_interval)
            };
            ui.set_edit_group_id(id.clone());
            ui.set_edit_name(name.into());
            ui.set_edit_url(url.into());
            ui.set_edit_interval(interval.into());
            ui.set_edit_interval_provider(provider_interval.into());
            ui.set_group_menu_open(false);
            ui.set_edit_open(true);
        });
    }

    {
        let weak = ui.as_weak();
        ui.on_close_edit(move || {
            if let Some(ui) = weak.upgrade() {
                ui.set_edit_open(false);
            }
        });
    }

    {
        let weak = ui.as_weak();
        let store = store.clone();
        let pings = pings.clone();
        let logs = logs.clone();
        ui.on_save_group(move |id, name, url, interval| {
            let Some(ui) = weak.upgrade() else { return };
            let name = name.trim();
            if name.is_empty() {
                return;
            }
            let url = url.trim();
            let interval = interval.trim();
            let interval_override = if interval.is_empty() {
                None
            } else {
                interval.parse::<u32>().ok().filter(|hours| *hours > 0)
            };
            let mut guard = store.lock().unwrap();
            let existing_url = guard
                .profiles
                .iter()
                .find(|profile| profile.group_key() == id.as_str())
                .and_then(|profile| profile.group_url.clone());
            let renamed = guard
                .profiles
                .iter()
                .filter(|profile| profile.group_key() == id.as_str())
                .find_map(|profile| profile.group_name.as_deref())
                .is_some_and(|current| current != name);
            let mut changed = false;
            for profile in &mut guard.profiles {
                if profile.group_key() == id.as_str() {
                    profile.group_name = Some(name.to_string());
                    if !url.is_empty() {
                        profile.group_url = Some(url.to_string());
                    }
                    changed = true;
                }
            }
            if renamed {
                guard.group_name_customized.insert(id.to_string());
            }
            let effective_url = if url.is_empty() {
                existing_url
            } else {
                Some(url.to_string())
            };
            if let Some(url) = effective_url.filter(|url| !url.is_empty()) {
                let key = config::subscription_key(&url);
                guard
                    .subscriptions
                    .entry(key)
                    .or_default()
                    .interval_override_hours = interval_override;
                changed = true;
            }
            if changed {
                crate::persist::save(&guard);
                publish_groups(&ui, &guard, &pings);
            }
            drop(guard);
            ui.set_edit_open(false);
            push_log(&ui, &logs, "profile updated".to_string());
        });
    }

    {
        let weak = ui.as_weak();
        let store = store.clone();
        let pings = pings.clone();
        let logs = logs.clone();
        ui.on_refresh_group(move |id| {
            let Some(ui) = weak.upgrade() else { return };
            ui.set_group_menu_open(false);
            refresh_group_async(&ui, &store, &pings, &logs, id.to_string());
        });
    }

    {
        let weak = ui.as_weak();
        let runtime = runtime.clone();
        let store = store.clone();
        let pings = pings.clone();
        ui.on_ping_all(move || {
            let ids: Vec<String> = {
                let guard = store.lock().unwrap();
                guard
                    .profiles
                    .iter()
                    .filter(|profile| !profile.subscription_placeholder())
                    .map(|profile| profile.id.clone())
                    .collect()
            };
            begin_ping_batch(&weak, &runtime, &store, &pings, ids);
        });
    }
}

/// A stable identity for a subscription node. Provider labels live in the URL
/// fragment, so matching the whole link loses a rename whenever the provider
/// renames the node. Match the connection fields instead.
fn subscription_node_key(source: &str) -> String {
    // Native subscription URIs (awg://, ovpn://) keep the server, port and
    // credential stable across refreshes even when the provider label or the
    // pushed routes change.
    if let Some(profile) = bamdad_core::native::from_uri(None, source) {
        return match profile.transport {
            bamdad_core::Transport::OpenVpn => format!(
                "openvpn|{}|{}|{}",
                profile.address,
                profile.port,
                profile.auth_user.as_deref().unwrap_or_default()
            ),
            other => format!("{}|{}|{}", other.label(), profile.address, profile.port),
        };
    }
    let Ok(spec) = link::parse(None, source) else {
        return source.split('#').next().unwrap_or(source).to_string();
    };
    // Deliberately ignore the provider label (URL fragment), SNI, path and
    // other transport knobs: those may change in a refresh while the node is
    // still the same server/credential pair.
    format!(
        "{}|{}|{}|{}|{}",
        spec.protocol.as_str(),
        spec.address,
        spec.port,
        spec.secret,
        spec.method,
    )
}

/// Merge a refreshed subscription into the user's saved order.
///
/// Stable keys are intentionally coarse, so several nodes can share one key
/// (same server/credentials but different transport details). Use a queue per
/// key so duplicates keep their one-to-one positions instead of collapsing to
/// the last match. A genuinely new first node stays first rather than being
/// appended to the end.
fn merge_subscription_order(
    old_order: &[String],
    old_keys: &std::collections::HashMap<String, String>,
    new_profiles: &[(String, String)],
) -> Vec<String> {
    let mut by_key: std::collections::HashMap<&str, std::collections::VecDeque<&str>> =
        std::collections::HashMap::new();
    for (id, key) in new_profiles {
        by_key
            .entry(key.as_str())
            .or_default()
            .push_back(id.as_str());
    }
    let mut order: Vec<String> = old_order
        .iter()
        .filter_map(|old_id| {
            let key = old_keys.get(old_id)?;
            by_key
                .get_mut(key.as_str())?
                .pop_front()
                .map(str::to_string)
        })
        .collect();
    for (index, (id, _)) in new_profiles.iter().enumerate() {
        if order.iter().any(|existing| existing == id) {
            continue;
        }
        let insert_at = new_profiles[..index]
            .iter()
            .filter_map(|(previous, _)| order.iter().position(|existing| existing == previous))
            .max()
            .map(|position| position + 1)
            .unwrap_or(0);
        order.insert(insert_at, id.clone());
    }
    order
}

/// The `#fragment` of a subscription URL, decoded and trimmed.
fn subscription_fragment(url: &str) -> Option<String> {
    let parsed = url::Url::parse(url).ok()?;
    let fragment = parsed.fragment()?;
    let decoded = percent_encoding::percent_decode_str(fragment)
        .decode_utf8_lossy()
        .trim()
        .to_string();
    (!decoded.is_empty()).then_some(decoded)
}

/// Display name for a subscription before it has been fetched: its fragment,
/// else its host.
fn subscription_name(url: &str) -> String {
    subscription_fragment(url)
        .or_else(|| {
            url::Url::parse(url)
                .ok()
                .and_then(|url| url.host_str().map(ToOwned::to_owned))
        })
        .unwrap_or_else(|| "Subscription".to_string())
}

/// Placeholder row that keeps a new subscription visible while it is fetched.
fn subscription_placeholder(group_id: &str, group_name: &str, url: &str) -> config::Profile {
    config::Profile {
        id: config::new_id(),
        name: "Fetching subscription…".to_string(),
        core: CoreKind::Xray,
        transport: bamdad_core::Transport::Proxy,
        protocol: "subscription".to_string(),
        address: url::Url::parse(url)
            .ok()
            .and_then(|url| url.host_str().map(ToOwned::to_owned))
            .unwrap_or_default(),
        port: 0,
        config: serde_json::Value::Null,
        raw_config: None,
        source: None,
        group_id: Some(group_id.to_string()),
        group_name: Some(group_name.to_string()),
        group_url: Some(url.to_string()),
        subscription_state: Some("loading".to_string()),
        auth_user: None,
        auth_pass: None,
        name_customized: false,
        config_customized: false,
    }
}

/// Turns the loading placeholder into a retryable failed state. Returns
/// whether a placeholder was present.
fn mark_subscription_failed(store: &mut Store, group_id: &str, message: &str) -> bool {
    let mut changed = false;
    for profile in &mut store.profiles {
        if profile.group_key() == group_id && profile.subscription_placeholder() {
            profile.name = "Subscription failed".to_string();
            profile.subscription_state = Some(format!("failed:{message}"));
            changed = true;
        }
    }
    changed
}

/// When a proxy tunnel is active, fetch subscriptions through its managed HTTP
/// inbound. An HTTPS proxy request uses CONNECT, so the proxy core resolves the
/// provider hostname as well as carrying the bytes. Native tunnels already
/// carry the app's traffic (and their interface DNS), so they keep the direct
/// fetch.
fn subscription_proxy_port(ui: &AppWindow, store: &Arc<Mutex<Store>>) -> Option<u16> {
    if !ui.get_connected() || NATIVE_TUNNEL_ACTIVE.load(Ordering::SeqCst) {
        return None;
    }
    let guard = store.lock().ok()?;
    Some(guard.settings.http_port)
}

fn fetch_subscription(
    url: &str,
    proxy_port: Option<u16>,
    user_agent: &str,
) -> anyhow::Result<(
    Option<String>,
    config::SubscriptionMeta,
    Vec<config::Profile>,
)> {
    let fragment = subscription_fragment(url);
    let parsed = url::Url::parse(url).ok();
    let request_url = parsed
        .as_ref()
        .map(|parsed| {
            let mut parsed = parsed.clone();
            parsed.set_fragment(None);
            parsed.to_string()
        })
        .unwrap_or_else(|| url.to_string());
    let loopback = parsed
        .as_ref()
        .and_then(|parsed| parsed.host_str())
        .is_some_and(|host| host == "127.0.0.1" || host == "localhost" || host == "::1");
    let proxy_port = proxy_port.filter(|_| !loopback);
    let agent = match proxy_port {
        Some(port) => {
            let proxy = ureq::Proxy::new(&format!("http://127.0.0.1:{port}"))
                .map_err(|error| anyhow::anyhow!("invalid subscription proxy: {error}"))?;
            bamdad_core::http::agent_builder()
                .proxy(Some(proxy))
                .build()
                .new_agent()
        }
        None => bamdad_core::http::agent_builder().build().new_agent(),
    };
    // Providers increasingly gate the payload on device identity. Compute it
    // on this background thread: the model lookup can start a hidden `reg` or
    // `sysctl` process on the first request.
    let hwid = bamdad_core::device::hardware_id();
    let device_os = bamdad_core::device::os_name();
    let os_release = bamdad_core::device::os_version();
    let device_model = bamdad_core::device::model();
    let mut response = agent
        .get(&request_url)
        // Panels choose the payload by client; identify Bamdad explicitly.
        .header("User-Agent", user_agent)
        .header("x-hwid", &hwid)
        .header("x-device-os", device_os)
        .header("x-ver-os", &os_release)
        .header("x-device-model", &device_model)
        .config()
        .timeout_global(Some(Duration::from_secs(25)))
        .build()
        .call()
        .map_err(|error| anyhow::anyhow!("{error}"))?;
    let header_meta = subscription_meta_from_headers(&response);
    let title = response_header(&response, "profile-title").and_then(subscription_title);
    let body = response
        .body_mut()
        .read_to_string()
        .map_err(|error| anyhow::anyhow!("{error}"))?;

    // Comments can carry the same metadata for panels that cannot set
    // headers. HTTP headers always win.
    let body_meta = subscription_body_meta(&body);
    let mut meta = merge_subscription_meta(header_meta, body_meta);
    meta.updated_at = unix_now();

    let nodes = parse_subscription_body(url, &body);

    // Providers often ship a `base64:` title that decodes to the generic word
    // "Subscription"; the domain is more useful than either.
    // A fragment in the URL is an explicit name chosen by the user, so it wins
    // over the provider's `profile-title` header. The fragment is not sent to
    // the server.
    // A URL fragment is an explicit local name; then the header title, then a
    // `#profile-title:` body comment, then the provider host.
    let title = fragment
        .or(title)
        .or_else(|| meta.title.clone())
        .or_else(|| {
            parsed
                .as_ref()
                .and_then(|url| url.host_str().map(ToOwned::to_owned))
        });
    Ok((title, meta, nodes))
}

fn response_header<'a>(
    response: &'a ureq::http::Response<ureq::Body>,
    name: &str,
) -> Option<&'a str> {
    response
        .headers()
        .get(name)
        .and_then(|value| value.to_str().ok())
}

/// Decode a provider header value. Panels send non-ASCII titles/names as UTF-8
/// base64 with a `base64:` prefix so the header stays ASCII.
fn header_text(value: &str) -> String {
    let value = value.trim();
    match value
        .strip_prefix("base64:")
        .or_else(|| value.strip_prefix("BASE64:"))
    {
        Some(encoded) => {
            let cleaned: String = encoded.chars().filter(|c| !c.is_whitespace()).collect();
            [
                base64::engine::general_purpose::STANDARD,
                base64::engine::general_purpose::STANDARD_NO_PAD,
                base64::engine::general_purpose::URL_SAFE,
                base64::engine::general_purpose::URL_SAFE_NO_PAD,
            ]
            .iter()
            .find_map(|engine| {
                base64::Engine::decode(engine, cleaned.as_bytes())
                    .ok()
                    .and_then(|bytes| String::from_utf8(bytes).ok())
            })
            .unwrap_or_else(|| value.to_string())
        }
        None => value.to_string(),
    }
    .trim()
    .to_string()
}

/// Only HTTP(S) provider links are opened, so a panel cannot hand the OS an
/// arbitrary scheme (for example a local file or command handler).
fn provider_url(value: &str) -> Option<String> {
    let text = header_text(value);
    let parsed = url::Url::parse(&text).ok()?;
    matches!(parsed.scheme(), "http" | "https").then_some(text)
}

fn is_telegram_url(url: &str) -> bool {
    let Ok(parsed) = url::Url::parse(url) else {
        return false;
    };
    let Some(host) = parsed.host_str() else {
        return false;
    };
    let host = host.to_ascii_lowercase();
    host == "t.me"
        || host == "telegram.me"
        || host == "telegram.dog"
        || host == "telegram.org"
        || host.ends_with(".telegram.org")
}

fn parse_subscription_userinfo(value: &str, meta: &mut config::SubscriptionMeta) {
    for pair in value.split(';') {
        let Some((key, value)) = pair.split_once('=') else {
            continue;
        };
        let value = value.trim();
        match key.trim().to_ascii_lowercase().as_str() {
            "upload" => meta.upload = value.parse().ok().filter(|value| *value > 0),
            "download" => meta.download = value.parse().ok().filter(|value| *value > 0),
            "total" => meta.total = value.parse().ok().filter(|value| *value > 0),
            "expire" => meta.expire = value.parse::<i64>().ok().filter(|value| *value > 0),
            "reset_day" | "reset-day" => {
                meta.reset_day = value
                    .parse::<u32>()
                    .ok()
                    .filter(|day| (1..=31).contains(day))
            }
            _ => {}
        }
    }
}

fn subscription_meta_from_headers(
    response: &ureq::http::Response<ureq::Body>,
) -> config::SubscriptionMeta {
    let mut meta = config::SubscriptionMeta {
        title: response_header(response, "profile-title")
            .map(header_text)
            .filter(|text| !text.is_empty()),
        web_page: response_header(response, "profile-web-page-url").and_then(provider_url),
        support: response_header(response, "support-url").and_then(provider_url),
        update_interval_hours: response_header(response, "profile-update-interval")
            .and_then(|value| header_text(value).parse::<u32>().ok())
            .filter(|hours| *hours > 0),
        announce: response_header(response, "announce")
            .map(header_text)
            .filter(|text| !text.is_empty()),
        announce_url: response_header(response, "announce-url").and_then(provider_url),
        ..Default::default()
    };
    if let Some(userinfo) = response_header(response, "subscription-userinfo") {
        parse_subscription_userinfo(&header_text(userinfo), &mut meta);
    }
    meta
}

/// Header values override the corresponding `#key: value` comments.
fn merge_subscription_meta(
    primary: config::SubscriptionMeta,
    fallback: config::SubscriptionMeta,
) -> config::SubscriptionMeta {
    config::SubscriptionMeta {
        title: primary.title.or(fallback.title),
        web_page: primary.web_page.or(fallback.web_page),
        support: primary.support.or(fallback.support),
        update_interval_hours: primary
            .update_interval_hours
            .or(fallback.update_interval_hours),
        upload: primary.upload.or(fallback.upload),
        download: primary.download.or(fallback.download),
        total: primary.total.or(fallback.total),
        expire: primary.expire.or(fallback.expire),
        reset_day: primary.reset_day.or(fallback.reset_day),
        announce: primary.announce.or(fallback.announce),
        announce_url: primary.announce_url.or(fallback.announce_url),
        interval_override_hours: fallback.interval_override_hours,
        updated_at: 0,
    }
}

/// The text form of a link-list response, decoded from base64 when needed.
fn subscription_body_text(body: &str) -> Option<String> {
    let text = body.trim_start_matches(['\u{feff}', '\u{200b}']).trim();
    if text.is_empty() {
        return None;
    }
    if text.starts_with('#')
        || text.lines().any(|line| {
            let line = line.trim();
            line.starts_with("vless://")
                || line.starts_with("vmess://")
                || line.starts_with("trojan://")
                || line.starts_with("ss://")
                || line.starts_with("awg://")
                || line.starts_with("wg://")
                || line.starts_with("wireguard://")
                || line.starts_with("ovpn://")
        })
    {
        return Some(text.to_string());
    }
    let cleaned: String = text.chars().filter(|c| !c.is_whitespace()).collect();
    for engine in [
        base64::engine::general_purpose::STANDARD,
        base64::engine::general_purpose::STANDARD_NO_PAD,
        base64::engine::general_purpose::URL_SAFE,
        base64::engine::general_purpose::URL_SAFE_NO_PAD,
    ] {
        if let Ok(decoded) = base64::Engine::decode(&engine, cleaned.as_bytes()) {
            if let Ok(decoded) = String::from_utf8(decoded) {
                return Some(decoded);
            }
        }
    }
    None
}

/// Metadata from the leading `#key: value` comments of a link list. Values may
/// be `base64:`-prefixed UTF-8, and the same keys as the response headers are
/// accepted case-insensitively.
fn subscription_body_meta(body: &str) -> config::SubscriptionMeta {
    let mut meta = config::SubscriptionMeta::default();
    let Some(text) = subscription_body_text(body) else {
        return meta;
    };
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let Some(rest) = line.strip_prefix('#') else {
            break;
        };
        let Some((key, value)) = rest.trim().split_once(':') else {
            continue;
        };
        let value = value.trim();
        match key.trim().to_ascii_lowercase().as_str() {
            "profile-title" => {
                let text = header_text(value);
                if !text.is_empty() {
                    meta.title = Some(text);
                }
            }
            "profile-web-page-url" => meta.web_page = provider_url(value),
            "support-url" => meta.support = provider_url(value),
            "profile-update-interval" => {
                meta.update_interval_hours = header_text(value)
                    .parse::<u32>()
                    .ok()
                    .filter(|hours| *hours > 0)
            }
            "subscription-userinfo" => parse_subscription_userinfo(&header_text(value), &mut meta),
            "announce" => {
                let text = header_text(value);
                if !text.is_empty() {
                    meta.announce = Some(text);
                }
            }
            "announce-url" => meta.announce_url = provider_url(value),
            _ => {}
        }
    }
    meta
}

/// Parse a subscription response without trusting the query string. Panels
/// return a plain or base64 link list, a JSON array of complete configs, or a
/// hybrid `{"links": [...], "xray": [...]}` object depending on their inbounds
/// and on the client. The user enters one URL; all shapes must work.
fn parse_subscription_body(url: &str, body: &str) -> Vec<config::Profile> {
    let text = body.trim_start_matches(['\u{feff}', '\u{200b}']).trim();
    if text.is_empty() {
        return Vec::new();
    }

    if text.starts_with('{') || text.starts_with('[') {
        if let Ok(value) = serde_json::from_str::<serde_json::Value>(text) {
            let nodes = subscription_json_nodes(url, &value);
            if !nodes.is_empty() {
                return nodes;
            }
        }
    }

    let nodes = subscription_link_nodes(text);
    if !nodes.is_empty() {
        return nodes;
    }

    // `?format=base64` responses are a base64-encoded link list. Some panels
    // encode a whole JSON document instead, so decode and try both.
    let cleaned: String = text.chars().filter(|c| !c.is_whitespace()).collect();
    for engine in [
        base64::engine::general_purpose::STANDARD,
        base64::engine::general_purpose::STANDARD_NO_PAD,
        base64::engine::general_purpose::URL_SAFE,
        base64::engine::general_purpose::URL_SAFE_NO_PAD,
    ] {
        let Ok(decoded) = base64::Engine::decode(&engine, cleaned.as_bytes()) else {
            continue;
        };
        let Ok(decoded) = String::from_utf8(decoded) else {
            continue;
        };
        let decoded = decoded.trim_start_matches(['\u{feff}', '\u{200b}']).trim();
        if decoded.starts_with('{') || decoded.starts_with('[') {
            if let Ok(value) = serde_json::from_str::<serde_json::Value>(decoded) {
                let nodes = subscription_json_nodes(url, &value);
                if !nodes.is_empty() {
                    return nodes;
                }
            }
        }
        let nodes = subscription_link_nodes(decoded);
        if !nodes.is_empty() {
            return nodes;
        }
    }
    Vec::new()
}

/// Every line that is a supported share or native URI becomes one profile.
fn subscription_link_nodes(text: &str) -> Vec<config::Profile> {
    let mut nodes = Vec::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        if let Some(profile) = bamdad_core::native::profile_from_link(None, line) {
            nodes.push(profile);
        }
    }
    nodes
}

fn subscription_json_nodes(url: &str, value: &serde_json::Value) -> Vec<config::Profile> {
    let Some(object) = value.as_object() else {
        // Some panels wrap the link list in a JSON array of strings.
        if let Some(items) = value.as_array() {
            let mut nodes = Vec::new();
            for item in items {
                if let Some(text) = item.as_str() {
                    if let Some(profile) = bamdad_core::native::profile_from_link(None, text) {
                        nodes.push(profile);
                    }
                }
            }
            if !nodes.is_empty() {
                return nodes;
            }
        }
        return subscription_config_nodes(url, value);
    };
    let mut nodes = Vec::new();

    // Hybrid shape: native/URI links plus complete configs.
    if let Some(links) = object.get("links") {
        let mut strings = Vec::new();
        collect_link_strings(links, &mut strings);
        for line in strings {
            if let Some(profile) = bamdad_core::native::profile_from_link(None, &line) {
                nodes.push(profile);
            }
        }
    }
    if let Some(xray) = object.get("xray") {
        let config = match xray {
            serde_json::Value::String(text) => serde_json::from_str::<serde_json::Value>(text).ok(),
            other => Some(other.clone()),
        };
        if let Some(config) = config {
            nodes.extend(subscription_config_nodes(url, &config));
        }
    }
    if nodes.is_empty() && is_complete_config(value) {
        nodes.extend(subscription_config_nodes(url, value));
    }
    nodes
}

fn subscription_config_nodes(url: &str, value: &serde_json::Value) -> Vec<config::Profile> {
    let entries: Vec<&serde_json::Value> = match value {
        serde_json::Value::Array(items) => items.iter().collect(),
        other => vec![other],
    };
    let mut nodes = Vec::new();
    for (index, config) in entries.into_iter().enumerate() {
        let config: &serde_json::Value = config;
        if !is_complete_config(config) {
            continue;
        }
        let core = if config
            .get("endpoints")
            .is_some_and(serde_json::Value::is_array)
        {
            CoreKind::SingBox
        } else {
            detect_json_core(config)
        };
        let name = json_profile_name(config, "Subscription node");
        nodes.push(config::Profile {
            id: config::new_id(),
            name: name.clone(),
            core,
            transport: bamdad_core::Transport::Proxy,
            protocol: "custom".to_string(),
            address: String::new(),
            port: 0,
            config: config.clone(),
            raw_config: None,
            source: Some(format!("{url}#{name}#{index}")),
            group_id: None,
            group_name: None,
            group_url: None,
            auth_user: None,
            auth_pass: None,
            name_customized: false,
            subscription_state: None,
            config_customized: false,
        });
    }
    nodes
}

fn is_complete_config(value: &serde_json::Value) -> bool {
    value.is_object()
        && (value
            .get("outbounds")
            .is_some_and(serde_json::Value::is_array)
            || value
                .get("endpoints")
                .is_some_and(serde_json::Value::is_array))
}

fn collect_link_strings(value: &serde_json::Value, out: &mut Vec<String>) {
    match value {
        serde_json::Value::String(text) => out.push(text.clone()),
        serde_json::Value::Array(items) => {
            for item in items {
                collect_link_strings(item, out);
            }
        }
        serde_json::Value::Object(map) => {
            for key in ["link", "url", "uri"] {
                if let Some(serde_json::Value::String(text)) = map.get(key) {
                    out.push(text.clone());
                    break;
                }
            }
        }
        _ => {}
    }
}

/// Reads a `profile-title` header. `base64:` values are decoded (providers use
/// that to avoid header encoding issues); empty and generic titles fall back
/// to the subscription's domain.
fn subscription_title(value: &str) -> Option<String> {
    let value = value.trim();
    if value.is_empty() {
        return None;
    }
    let decoded = match value
        .strip_prefix("base64:")
        .or_else(|| value.strip_prefix("BASE64:"))
    {
        Some(encoded) => {
            let encoded: String = encoded.chars().filter(|c| !c.is_whitespace()).collect();
            let engines = [
                base64::engine::general_purpose::STANDARD,
                base64::engine::general_purpose::STANDARD_NO_PAD,
                base64::engine::general_purpose::URL_SAFE,
                base64::engine::general_purpose::URL_SAFE_NO_PAD,
            ];
            engines.iter().find_map(|engine| {
                base64::Engine::decode(engine, encoded.as_bytes())
                    .ok()
                    .and_then(|bytes| String::from_utf8(bytes).ok())
            })?
        }
        None => value.to_string(),
    };
    let decoded = decoded.trim();
    if decoded.is_empty() || decoded.eq_ignore_ascii_case("subscription") {
        None
    } else {
        Some(decoded.to_string())
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum PingMode {
    Skip,
    /// Run the profile's real core config with a temporary SOCKS inbound.
    Proxy,
    /// HTTP through the live proxy's SOCKS listener.
    ActiveProxy,
    /// Run a WireGuard/AmneziaWG config in a userspace netstack and measure
    /// through its temporary SOCKS listener. Never takes the VPN slot.
    Native,
    /// Run OpenVPN 3 with a packet socketpair + userspace netstack instead of
    /// the VpnService tun.
    OpenVpn,
}

fn native_pings_supported() -> bool {
    cfg!(target_os = "android") || bamdad_core::binary::resolve_desktop_wg().is_some()
}

fn openvpn_pings_supported() -> bool {
    cfg!(target_os = "android") || bamdad_core::binary::resolve_desktop_ovpn().is_some()
}

fn ping_mode(
    profile: &config::Profile,
    connected: bool,
    selected_id: Option<&str>,
    native_supported: bool,
    openvpn_supported: bool,
) -> PingMode {
    // WireGuard/AmneziaWG can be exercised end to end in a userspace netstack.
    // OpenVPN/IPSec still need the single VpnService slot, so their rows stay
    // blank instead of showing a fake handshake.
    let native = matches!(
        profile.transport,
        bamdad_core::Transport::WireGuard | bamdad_core::Transport::AmneziaWg
    ) && profile.raw_config.is_some();
    if native {
        // A userspace WG/AmneziaWG probe uses the same peer identity as the
        // profile. Running it for the live selected profile moves the server's
        // endpoint mapping to the probe and blackholes the real tunnel until
        // roaming recovers, so leave the active row unprobed.
        if connected && selected_id == Some(profile.id.as_str()) {
            return PingMode::Skip;
        }
        return if native_supported {
            PingMode::Native
        } else {
            PingMode::Skip
        };
    }

    let openvpn =
        profile.transport == bamdad_core::Transport::OpenVpn && profile.raw_config.is_some();
    if openvpn {
        // OpenVpnProbe shares the process-global native core with the live
        // OpenVpnService. Probing an OpenVPN profile during a live OpenVPN
        // tunnel would tear down the user's connection instead of measuring
        // latency, so leave the row untouched until the tunnel is stopped.
        if ACTIVE_NATIVE_OPENVPN.load(Ordering::SeqCst)
            || (connected && selected_id == Some(profile.id.as_str()))
        {
            return PingMode::Skip;
        }
        // Desktop OpenVPN probing still needs the packet-socketpair backend,
        // which only exists on Android today.
        return if openvpn_supported {
            PingMode::OpenVpn
        } else {
            PingMode::Skip
        };
    }

    let runnable = has_probe_outbound(profile);
    if profile.subscription_placeholder() || !runnable {
        PingMode::Skip
    } else if connected && selected_id == Some(profile.id.as_str()) {
        // The live proxy is already running; measure through its SOCKS.
        PingMode::ActiveProxy
    } else {
        PingMode::Proxy
    }
}

fn ping_entry(id: String, result: Result<u64, CoreError>) -> (String, String, i32) {
    match result {
        Ok(ms) => {
            let ms = ms.max(1);
            (id, format!("{ms} ms"), latency_state(ms))
        }
        Err(_) => (id, crate::i18n::tr("timeout"), 4),
    }
}

/// Run a WireGuard/AmneziaWG config in the userspace netstack, then measure
/// HTTP TTFB through its loopback SOCKS listener. The strict warm-up and
/// best-of-three rule is the same one used for proxy profiles.
#[cfg(target_os = "android")]
fn probe_native(raw: &str, dns_override: &str, timeout: Duration) -> Result<u64, CoreError> {
    let request = serde_json::json!({ "config": raw, "dns": dns_override });
    let request = serde_json::to_string(&request)
        .map_err(|error| CoreError::Spawn(format!("could not encode native probe: {error}")))?;
    let port = crate::probe_native_config(&request)
        .and_then(|value| value.trim().parse::<u16>().ok())
        .filter(|port| *port > 0)
        .ok_or_else(|| {
            crate::logcat("native probe: backend did not start");
            CoreError::Spawn("native probe backend did not start".to_string())
        })?;
    let _guard = NativeProbeGuard(port);
    let result = httpprobe::measure(httpprobe::Route::Socks(port), timeout);
    if let Err(error) = &result {
        crate::logcat(&format!("native probe: failed: {error}"));
    }
    result
}

/// Debug smoke bridge: exercise the production Android userspace-probe path.
#[cfg(target_os = "android")]
pub(crate) fn probe_native_for_smoke(raw: &str) -> Result<u64, CoreError> {
    probe_native(raw, "", Duration::from_secs(15))
}

#[cfg(target_os = "android")]
struct NativeProbeGuard(u16);

#[cfg(target_os = "android")]
impl Drop for NativeProbeGuard {
    fn drop(&mut self) {
        crate::stop_native_probe(&self.0.to_string());
    }
}

/// Desktop WireGuard/AmneziaWG probe: run the bundled userspace sidecar on a
/// temporary loopback SOCKS port, measure HTTP TTFB, then tear it down.
#[cfg(not(target_os = "android"))]
fn probe_native(raw: &str, dns_override: &str, timeout: Duration) -> Result<u64, CoreError> {
    use std::io::{BufRead, BufReader};
    use std::process::{Command, Stdio};
    use std::sync::mpsc;

    let binary = bamdad_core::binary::resolve_desktop_wg()
        .ok_or_else(|| CoreError::Spawn("WireGuard sidecar not found (bamdad-wg)".to_string()))?;
    paths::ensure_layout()
        .map_err(|error| CoreError::Spawn(format!("could not create data directory: {error}")))?;
    let config = PrivateTempFile::write(
        &paths::run_dir(),
        format!("probe-wg-{}.conf", config::new_id()),
        raw,
    )
    .map_err(CoreError::Spawn)?;
    let mut command = Command::new(&binary);
    bamdad_core::process::hide_console(&mut command);
    let dns_override = dns_override.trim();
    command
        .arg("--config")
        .arg(config.path())
        .arg("--socks-port")
        .arg("0")
        .arg("--stats-port")
        .arg("0");
    if !dns_override.is_empty() {
        command.arg("--dns").arg(dns_override);
    }
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|error| CoreError::Spawn(format!("start WireGuard sidecar: {error}")))?;
    let stdout = match child.stdout.take() {
        Some(stdout) => stdout,
        None => {
            let _ = child.kill();
            let _ = child.wait();
            return Err(CoreError::Spawn("sidecar has no stdout".to_string()));
        }
    };
    let _guard = DesktopNativeProbe { child };
    let (sender, receiver) = mpsc::channel::<Option<u16>>();
    std::thread::spawn(move || {
        let reader = BufReader::new(stdout);
        let mut announced = false;
        // Keep draining stdout after READY: the sidecar prints its STATS line
        // next, and closing the pipe early would kill the Go process with
        // SIGPIPE while the probe is connecting through its SOCKS listener.
        for line in reader.lines().map_while(Result::ok) {
            if announced {
                continue;
            }
            if let Some(port) = line
                .strip_prefix("READY ")
                .and_then(|value| value.trim().parse::<u16>().ok())
            {
                announced = true;
                let _ = sender.send(Some(port));
            }
        }
        if !announced {
            let _ = sender.send(None);
        }
    });
    let port = match receiver.recv_timeout(Duration::from_secs(12)) {
        Ok(Some(port)) => port,
        Ok(None) => {
            return Err(CoreError::Spawn(
                "WireGuard sidecar exited before becoming ready".to_string(),
            ))
        }
        Err(_) => {
            return Err(CoreError::Spawn(
                "WireGuard sidecar did not become ready".to_string(),
            ))
        }
    };
    httpprobe::measure(httpprobe::Route::Socks(port), timeout)
}

#[cfg(not(target_os = "android"))]
struct DesktopNativeProbe {
    child: std::process::Child,
}

#[cfg(not(target_os = "android"))]
impl Drop for DesktopNativeProbe {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// A temporary file that is owner-only while it exists and removed on every
/// exit path, including spawn failures and panics.
#[cfg(not(target_os = "android"))]
struct PrivateTempFile {
    path: std::path::PathBuf,
}

#[cfg(not(target_os = "android"))]
impl PrivateTempFile {
    fn write(
        run_dir: &std::path::Path,
        name: String,
        text: &str,
    ) -> std::result::Result<Self, String> {
        let path = run_dir.join(name);
        write_private_text(&path, text)?;
        Ok(Self { path })
    }

    fn path(&self) -> &std::path::Path {
        &self.path
    }
}

#[cfg(not(target_os = "android"))]
impl Drop for PrivateTempFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

#[cfg(not(target_os = "android"))]
fn probe_openvpn_desktop(
    profile: &config::Profile,
    dns_override: &str,
    timeout: Duration,
) -> Result<u64, CoreError> {
    let raw = profile
        .raw_config
        .clone()
        .ok_or_else(|| CoreError::InvalidLink("OpenVPN profile has no raw config".into()))?;
    if openvpn_uses_tap(profile) {
        return Err(CoreError::InvalidLink(
            "OpenVPN TAP (layer 2) profiles are not supported".into(),
        ));
    }
    let sidecar = binary::resolve_desktop_ovpn()
        .ok_or_else(|| CoreError::Spawn("OpenVPN sidecar not found".into()))?;
    paths::ensure_layout().map_err(CoreError::Io)?;
    let run_dir = paths::run_dir();
    std::fs::create_dir_all(&run_dir).map_err(CoreError::Io)?;
    let config = PrivateTempFile::write(
        &run_dir,
        format!("ovpn-probe-{}.ovpn", config::new_id()),
        &raw,
    )
    .map_err(CoreError::Spawn)?;

    let socks_port = config::free_port()?;
    let stats_port = config::free_port()?;
    let mut command = std::process::Command::new(sidecar);
    bamdad_core::process::hide_console(&mut command);
    command
        .arg("--config")
        .arg(config.path())
        .arg("--socks-port")
        .arg(socks_port.to_string())
        .arg("--stats-port")
        .arg(stats_port.to_string());
    if !dns_override.trim().is_empty() {
        command.arg("--dns").arg(dns_override.trim());
    }
    command
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null());
    let user = profile.auth_user.as_deref().unwrap_or_default();
    let pass = profile.auth_pass.as_deref().unwrap_or_default();
    let _auth = if !user.is_empty() || !pass.is_empty() {
        let auth_path = write_ovpn_auth_file(&run_dir, user, pass, "").map_err(CoreError::Spawn)?;
        command.arg("--auth-file").arg(&auth_path);
        Some(PrivateTempFile { path: auth_path })
    } else {
        None
    };
    let mut child = command
        .spawn()
        .map_err(|error| CoreError::Spawn(format!("OpenVPN probe: {error}")))?;
    let stdout = match child.stdout.take() {
        Some(stdout) => stdout,
        None => {
            let _ = child.kill();
            let _ = child.wait();
            return Err(CoreError::Spawn("OpenVPN probe has no stdout".into()));
        }
    };
    let _guard = DesktopNativeProbe { child };
    let (ready_tx, ready_rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        use std::io::BufRead;
        let mut announced = false;
        // Keep the pipe open until the sidecar exits so a later stdout write
        // cannot kill the Go process with SIGPIPE while the probe is running.
        for line in std::io::BufReader::new(stdout)
            .lines()
            .map_while(Result::ok)
        {
            if !announced && line.starts_with("READY ") {
                announced = true;
                let _ = ready_tx.send(());
            }
        }
    });

    if ready_rx.recv_timeout(timeout).is_ok() {
        httpprobe::measure(httpprobe::Route::Socks(socks_port), Duration::from_secs(10))
    } else {
        Err(CoreError::Spawn(
            "OpenVPN probe did not become ready".to_string(),
        ))
    }
}

/// Run OpenVPN 3 in userspace (packet socketpair + gVisor netstack), then
/// measure HTTP TTFB through its loopback SOCKS listener. The connection setup
/// is excluded from the timed samples.
#[cfg(target_os = "android")]
fn probe_openvpn(profile: &config::Profile, timeout: Duration) -> Result<u64, CoreError> {
    let Some(raw) = profile.raw_config.as_deref() else {
        return Err(CoreError::Spawn(
            "OpenVPN profile has no raw config".to_string(),
        ));
    };
    let request = serde_json::json!({
        "config": raw,
        "username": profile.auth_user.clone().unwrap_or_default(),
        "password": profile.auth_pass.clone().unwrap_or_default(),
    });
    let request = serde_json::to_string(&request)
        .map_err(|error| CoreError::Spawn(format!("could not encode OpenVPN probe: {error}")))?;
    let port = crate::probe_openvpn_config(&request)
        .and_then(|value| value.trim().parse::<u16>().ok())
        .filter(|port| *port > 0)
        .ok_or_else(|| CoreError::Spawn("OpenVPN probe backend did not start".to_string()))?;
    let _guard = OpenVpnProbeGuard;
    httpprobe::measure(httpprobe::Route::Socks(port), timeout)
}

#[cfg(target_os = "android")]
struct OpenVpnProbeGuard;

#[cfg(target_os = "android")]
impl Drop for OpenVpnProbeGuard {
    fn drop(&mut self) {
        crate::stop_openvpn_probe();
    }
}

/// Probe one or more profiles. Proxy profiles are merged into shared core
/// instances (v2rayNG/radar-node style) so a subscription with hundreds of
/// configs is measured with a handful of process starts instead of one per
/// config.
fn begin_ping_batch(
    weak: &Weak<AppWindow>,
    runtime: &tokio::runtime::Handle,
    store: &Arc<Mutex<Store>>,
    pings: &PingState,
    ids: Vec<String>,
) {
    let Some(ui) = weak.upgrade() else { return };
    let (profiles, settings, selected_id) = {
        let guard = store.lock().unwrap();
        let profiles: Vec<config::Profile> = ids
            .iter()
            .filter_map(|id| guard.profile_by_id(id).cloned())
            .collect();
        (profiles, guard.settings.clone(), guard.selected_id.clone())
    };
    if profiles.is_empty() {
        return;
    }

    let connected = ui.get_connected();
    let native_supported = native_pings_supported();
    let mut plan: Vec<(config::Profile, PingMode)> = Vec::new();
    let mut waiting = Vec::new();
    let mut dashes = Vec::new();

    for profile in profiles {
        // Saved profile endpoints stay on the physical route in tunnel mode so
        // these isolated probe cores/sidecars do not loop into the live
        // tunnel while it remains up.
        let mode = ping_mode(
            &profile,
            connected,
            selected_id.as_deref(),
            native_supported,
            openvpn_pings_supported(),
        );

        match mode {
            PingMode::Skip => dashes.push(profile.id),
            _ => {
                waiting.push(profile.id.clone());
                plan.push((profile, mode));
            }
        }
    }

    {
        let mut map = pings.lock().unwrap();
        for id in &dashes {
            map.insert(id.clone(), ("—".to_string(), 0));
        }
        for id in &waiting {
            map.insert(id.clone(), ("…".to_string(), 1));
        }
        drop(map);
        let guard = store.lock().unwrap();
        publish_groups(&ui, &guard, pings);
    }

    let weak = weak.clone();
    let pings = pings.clone();
    let store = store.clone();
    // Merged batches drop per-profile DNS/routing/mux settings. Run the full
    // config for a single profile, and for Shadowsocks/custom configs, so DNS
    // and transport failures are measured rather than hidden.
    let full_config_probe = plan
        .iter()
        .filter(|(_, mode)| *mode == PingMode::Proxy)
        .count()
        == 1;
    runtime.spawn(async move {
        #[cfg(not(target_os = "android"))]
        if connected && crate::desktop_tun::active() {
            let profiles: Vec<config::Profile> = plan
                .iter()
                .filter(|(_, mode)| !matches!(mode, PingMode::ActiveProxy | PingMode::Skip))
                .map(|(profile, _)| profile.clone())
                .collect();
            if !profiles.is_empty() {
                let _ = tokio::task::spawn_blocking(move || {
                    let cidrs = profile_endpoint_bypasses(&profiles, Duration::from_secs(2));
                    let _ = crate::desktop_tun::add_bypasses(&cidrs);
                })
                .await;
            }
        }
        let limit = Arc::new(tokio::sync::Semaphore::new(16));
        // A full-config probe starts a real core per profile, so keep fewer in
        // flight than the lightweight merged batch.
        let full_limit = Arc::new(tokio::sync::Semaphore::new(4));
        // Each native probe owns a userspace WireGuard device and netstack.
        // Keep only a couple alive so a "ping all" cannot exhaust memory.
        let native_limit = Arc::new(tokio::sync::Semaphore::new(2));
        let openvpn_limit = Arc::new(tokio::sync::Semaphore::new(1));
        let mut handles = Vec::new();
        let mut batch = Vec::new();

        for (profile, mode) in plan {
            match mode {
                PingMode::Proxy => {
                    let custom = profile.protocol == "custom";
                    let shadowsocks = matches!(profile.protocol.as_str(), "ss" | "shadowsocks");
                    let direct = profile.protocol.eq_ignore_ascii_case("direct")
                        || profile.address == "local";
                    if full_config_probe || custom || shadowsocks || direct {
                        let permit = full_limit.clone();
                        let id = profile.id;
                        let core = profile.core;
                        let config = profile.config;
                        let probe_settings = settings.clone();
                        let ui_weak = weak.clone();
                        let ui_store = store.clone();
                        let ui_pings = pings.clone();
                        handles.push(tokio::spawn(async move {
                            let _permit = permit.acquire().await.ok();
                            let result = tokio::task::spawn_blocking(move || {
                                httpprobe::measure_profile_with_settings(
                                    core,
                                    &config,
                                    &probe_settings,
                                    Duration::from_secs(10),
                                )
                            })
                            .await
                            .unwrap_or_else(|error| {
                                Err(CoreError::Spawn(format!("probe task failed: {error}")))
                            });
                            post_ping_result(ui_weak, ui_store, ui_pings, ping_entry(id, result));
                        }));
                    } else {
                        batch.push(httpprobe::BatchJob {
                            id: profile.id.clone(),
                            core: profile.core,
                            config: profile.config.clone(),
                        });
                    }
                }
                PingMode::ActiveProxy => {
                    let permit = limit.clone();
                    let port = settings.socks_port;
                    let ui_weak = weak.clone();
                    let ui_store = store.clone();
                    let ui_pings = pings.clone();
                    handles.push(tokio::spawn(async move {
                        let _permit = permit.acquire().await.ok();
                        let result = tokio::task::spawn_blocking(move || {
                            httpprobe::measure(
                                httpprobe::Route::Socks(port),
                                Duration::from_secs(5),
                            )
                        })
                        .await
                        .unwrap_or_else(|error| {
                            Err(CoreError::Spawn(format!("probe task failed: {error}")))
                        });
                        post_ping_result(
                            ui_weak,
                            ui_store,
                            ui_pings,
                            ping_entry(profile.id, result),
                        );
                    }));
                }
                PingMode::Native => {
                    if let Some(raw) = profile.raw_config {
                        let permit = native_limit.clone();
                        let id = profile.id;
                        let dns_override = settings.custom_dns.clone();
                        let ui_weak = weak.clone();
                        let ui_store = store.clone();
                        let ui_pings = pings.clone();
                        handles.push(tokio::spawn(async move {
                            let _permit = permit.acquire().await.ok();
                            let result = tokio::task::spawn_blocking(move || {
                                probe_native(&raw, &dns_override, Duration::from_secs(15))
                            })
                            .await
                            .unwrap_or_else(|error| {
                                Err(CoreError::Spawn(format!("probe task failed: {error}")))
                            });
                            post_ping_result(ui_weak, ui_store, ui_pings, ping_entry(id, result));
                        }));
                    }
                }
                PingMode::OpenVpn => {
                    #[cfg(target_os = "android")]
                    {
                        let permit = openvpn_limit.clone();
                        let profile = profile;
                        let ui_weak = weak.clone();
                        let ui_store = store.clone();
                        let ui_pings = pings.clone();
                        handles.push(tokio::spawn(async move {
                            let _permit = permit.acquire().await.ok();
                            let id = profile.id.clone();
                            let result = tokio::task::spawn_blocking(move || {
                                probe_openvpn(&profile, Duration::from_secs(20))
                            })
                            .await
                            .unwrap_or_else(|error| {
                                Err(CoreError::Spawn(format!("probe task failed: {error}")))
                            });
                            post_ping_result(ui_weak, ui_store, ui_pings, ping_entry(id, result));
                        }));
                    }
                    #[cfg(not(target_os = "android"))]
                    {
                        let permit = openvpn_limit.clone();
                        let profile = profile;
                        let dns_override = settings.custom_dns.clone();
                        let ui_weak = weak.clone();
                        let ui_store = store.clone();
                        let ui_pings = pings.clone();
                        handles.push(tokio::spawn(async move {
                            let _permit = permit.acquire().await.ok();
                            let id = profile.id.clone();
                            let result = tokio::task::spawn_blocking(move || {
                                probe_openvpn_desktop(
                                    &profile,
                                    &dns_override,
                                    Duration::from_secs(30),
                                )
                            })
                            .await
                            .unwrap_or_else(|error| {
                                Err(CoreError::Spawn(format!("probe task failed: {error}")))
                            });
                            post_ping_result(ui_weak, ui_store, ui_pings, ping_entry(id, result));
                        }));
                    }
                }
                PingMode::Skip => {}
            }
        }

        if !batch.is_empty() {
            // Paint each row as its probe finishes instead of holding the
            // whole subscription until the slowest config answers.
            let stream_weak = weak.clone();
            let stream_store = store.clone();
            let stream_pings = pings.clone();
            let on_result = move |item: httpprobe::BatchResult| {
                let weak = stream_weak.clone();
                let store = stream_store.clone();
                let pings = stream_pings.clone();
                let entry = match item.latency_ms {
                    Some(ms) => ping_entry(item.id, Ok(ms)),
                    None => (item.id, "timeout".to_string(), 4),
                };
                let _ = slint::invoke_from_event_loop(move || {
                    let Some(ui) = weak.upgrade() else { return };
                    set_ping(&ui, &store, &pings, &entry.0, entry.1, entry.2);
                });
            };
            let batch_settings = settings.clone();
            let _ = tokio::task::spawn_blocking(move || {
                httpprobe::measure_batch_stream_with_settings(
                    batch,
                    Duration::from_millis(4_000),
                    &batch_settings,
                    on_result,
                );
            })
            .await;
        }

        for handle in handles {
            let _ = handle.await;
        }
    });
}

fn mark_ping_dirty(id: &str) {
    if let Ok(mut dirty) = PING_DIRTY.lock() {
        if !dirty.iter().any(|entry| entry == id) {
            dirty.push(id.to_string());
        }
    }
}

/// Applies latency changes to the rows that changed. A full model rebuild is
/// O(all profiles) and ran up to eight times a second while Ping all streamed
/// results; `set_row_data` touches one row and its group header instead.
fn apply_ping_updates(ui: &AppWindow, store: &Arc<Mutex<Store>>, pings: &PingState) {
    let dirty: Vec<String> = {
        let mut dirty = PING_DIRTY.lock().unwrap();
        std::mem::take(&mut *dirty)
    };
    if dirty.is_empty() {
        return;
    }

    let cached = GROUP_MODEL.with(|slot| slot.borrow().is_some());
    let Ok(guard) = store.lock() else {
        return;
    };
    if !cached {
        publish_groups(ui, &guard, pings);
        return;
    }

    let Ok(map) = pings.lock() else {
        return;
    };
    GROUP_MODEL.with(|slot| {
        let mut slot = slot.borrow_mut();
        let Some(cache) = slot.as_mut() else {
            return;
        };

        let mut by_group: HashMap<usize, Vec<(usize, String)>> = HashMap::new();
        let mut dirty_groups: HashSet<usize> = HashSet::new();
        for id in dirty {
            if let Some(&(group, row)) = cache.positions.get(&id) {
                by_group.entry(group).or_default().push((row, id));
                dirty_groups.insert(group);
            } else if let Some(profile) = guard.profile_by_id(&id) {
                // Collapsed groups skip node row models but their header ping
                // still needs refreshing.
                let key = profile.group_key();
                if let Some(index) = (0..cache.model.row_count()).find(|&index| {
                    cache
                        .model
                        .row_data(index)
                        .is_some_and(|group| group.id.as_str() == key.as_str())
                }) {
                    dirty_groups.insert(index);
                }
            }
        }

        for (group_index, rows) in by_group {
            for (row_index, id) in &rows {
                let Some(profile) = guard.profile_by_id(id) else {
                    continue;
                };
                let row = node_row(profile, &map, guard.selected_id.as_deref());
                if let Some(model) = cache.rows.get(group_index) {
                    model.set_row_data(*row_index, row);
                }
            }
        }

        for group_index in dirty_groups {
            let Some(mut group_row) = cache.model.row_data(group_index) else {
                continue;
            };
            let key = group_row.id.to_string();
            let nodes: Vec<&config::Profile> = guard
                .profiles
                .iter()
                .filter(|profile| profile.group_key() == key)
                .collect();
            let (ping, ping_state) = group_ping(&nodes, &map);
            group_row.ping = ping.into();
            group_row.ping_state = ping_state;
            cache.model.set_row_data(group_index, group_row);
        }
    });
}

/// Coalesces bursts of latency results and repaints only the affected rows.
fn refresh_groups(ui: &AppWindow, store: &Arc<Mutex<Store>>, pings: &PingState) {
    let now = Instant::now();
    let throttled = {
        let last = GROUP_REFRESH_AT.lock().unwrap();
        last.is_some_and(|at| now.duration_since(at) < Duration::from_millis(120))
    };
    if throttled {
        // Make sure a refresh still happens after the window, otherwise the
        // final ping result could stay invisible.
        if !GROUP_REFRESH_PENDING.swap(true, Ordering::SeqCst) {
            let weak = ui.as_weak();
            let store = store.clone();
            let pings = pings.clone();
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(130));
                GROUP_REFRESH_PENDING.store(false, Ordering::SeqCst);
                let _ = slint::invoke_from_event_loop(move || {
                    let Some(ui) = weak.upgrade() else { return };
                    apply_ping_updates(&ui, &store, &pings);
                    *GROUP_REFRESH_AT.lock().unwrap() = Some(Instant::now());
                });
            });
        }
        return;
    }
    *GROUP_REFRESH_AT.lock().unwrap() = Some(now);
    apply_ping_updates(ui, store, pings);
}

/// Parses both `120 ms` and the endpoint-estimate form `≈ 120 ms`.
fn latency_ms(text: &str) -> Option<u64> {
    text.trim_start_matches('≈')
        .trim()
        .strip_suffix(" ms")?
        .trim()
        .parse()
        .ok()
}

fn latency_state(ms: u64) -> i32 {
    if ms < 200 {
        2
    } else if ms < 600 {
        3
    } else {
        4
    }
}

fn set_ping(
    ui: &AppWindow,
    store: &Arc<Mutex<Store>>,
    pings: &PingState,
    id: &str,
    text: String,
    state: i32,
) {
    pings.lock().unwrap().insert(id.to_string(), (text, state));
    mark_ping_dirty(id);
    refresh_groups(ui, store, pings);
}

/// Publish one finished probe result on the UI thread immediately. Individual
/// probe tasks used to collect results and paint them only after the whole
/// batch finished, so a slow config hid every faster result.
fn post_ping_result(
    weak: Weak<AppWindow>,
    store: Arc<Mutex<Store>>,
    pings: PingState,
    entry: (String, String, i32),
) {
    let _ = slint::invoke_from_event_loop(move || {
        let Some(ui) = weak.upgrade() else { return };
        set_ping(&ui, &store, &pings, &entry.0, entry.1, entry.2);
    });
}

/// A second tap this soon after a start is an accidental double-click, not a
/// request to cancel: before the click was acknowledged instantly, the second
/// tap of a double-click silently killed the connection.
fn should_ignore_toggle(busy: bool, connected: bool, since: Option<Duration>) -> bool {
    busy && !connected && since.is_some_and(|elapsed| elapsed < Duration::from_millis(700))
}

fn reconnect_delay(attempt: u32, max_delay_secs: u32, jitter_seed: u64) -> Duration {
    let cap = u64::from(max_delay_secs.max(1));
    let base = 1u64
        .checked_shl(attempt.saturating_sub(1).min(30))
        .unwrap_or(cap)
        .min(cap);
    let base_ms = base.saturating_mul(1000);
    let jitter_span = (base_ms / 4).max(1);
    Duration::from_millis(base_ms + jitter_seed % jitter_span)
}

fn reconnect_jitter_seed() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_nanos() as u64)
        .unwrap_or(0)
        ^ (u64::from(std::process::id()) << 32)
}

fn error_is_permanent(message: &str) -> bool {
    let lower = message.to_ascii_lowercase();
    [
        "authentication failed",
        "server authentication failed",
        "credentials",
        "credential",
        "certificate",
        "unsupported",
        "not supported",
        "invalid config",
        "invalid profile",
        "empty openvpn profile",
        "vpn permission denied",
        "permission denied for",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
}

fn show_waiting_for_network(ui: &AppWindow, logs: &LogBuffer, reason: &str) {
    record_connection_transition(
        ui,
        logs,
        ConnectionPhase::WaitingForNetwork,
        "network_offline",
        reason,
    );
    ui.set_connected(false);
    ui.set_busy(true);
    set_status(ui, "Waiting for network…");
    push_log(
        ui,
        logs,
        format!("connection paused ({reason}); waiting for network"),
    );
}

/// Remaining time the busy indicator must stay visible after the user tapped
/// connect. Work that already exceeded the minimum clears busy immediately.
fn busy_hold_remaining(elapsed: Duration) -> Duration {
    Duration::from_millis(450).saturating_sub(elapsed)
}

fn clear_busy_after_click_floor(ui: &AppWindow) {
    let busy_hold = BUSY_SINCE
        .lock()
        .unwrap()
        .take()
        .map(|started| busy_hold_remaining(started.elapsed()))
        .unwrap_or_default();
    let connected_session = session();
    if busy_hold.is_zero() {
        ui.set_busy(false);
    } else {
        let weak_busy = ui.as_weak();
        std::thread::spawn(move || {
            std::thread::sleep(busy_hold);
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(ui) = weak_busy.upgrade() {
                    if session() == connected_session && ui.get_connected() {
                        ui.set_busy(false);
                    }
                }
            });
        });
    }
}

fn spawn_stable_budget_reset(ui: &AppWindow) {
    if RECONNECT.attempts() == 0 {
        return;
    }
    let stable_epoch = RECONNECT.epoch();
    let stable_session = session();
    let weak_stable = ui.as_weak();
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_secs(30));
        let _ = slint::invoke_from_event_loop(move || {
            let Some(ui) = weak_stable.upgrade() else {
                return;
            };
            if session() == stable_session
                && ui.get_connected()
                && RECONNECT.is_stable_epoch(stable_epoch)
            {
                RECONNECT.mark_stable();
            }
        });
    });
}

/// Reports a failure that ended a live/failed attempt and stops the core
/// engine. Synthetic failures (proxy verification, platform setup, helper
/// supervision) previously left the core process running when no reconnect
/// was scheduled.
fn report_session_failure(
    ui: &AppWindow,
    engine: &EngineHandle,
    logs: &LogBuffer,
    store: &Arc<Mutex<Store>>,
    failure_session: u64,
    detail: impl Into<String>,
    summary: &str,
) {
    if session() != failure_session
        || matches!(
            connection_phase(),
            ConnectionPhase::Disconnected | ConnectionPhase::Failed
        )
    {
        return;
    }
    let detail = detail.into();
    if !detail.is_empty() && detail != summary {
        push_log(ui, logs, detail);
    }
    IGNORE_ENGINE_STOP_SESSION.store(failure_session, Ordering::SeqCst);
    apply_event(
        ui,
        engine,
        logs,
        store,
        EngineEvent::State(EngineState::Error(summary.to_string())),
    );
    engine.stop();
}

/// Marks a proxy session Connected only after both the core HTTPS check and
/// the platform path carrying user traffic are ready.
fn mark_proxy_connected(
    ui: &AppWindow,
    store: &Arc<Mutex<Store>>,
    engine: &EngineHandle,
    logs: &LogBuffer,
    connected_session: u64,
) {
    if session() != connected_session
        || matches!(
            connection_phase(),
            ConnectionPhase::Disconnected | ConnectionPhase::Failed
        )
    {
        return;
    }
    PROXY_READY_SESSION.store(connected_session, Ordering::SeqCst);
    let newly_connected =
        record_connection_transition(ui, logs, ConnectionPhase::Connected, "proxy_ready", "");
    if newly_connected && RECONNECT.on_connected() {
        push_log(ui, logs, "reconnected".to_string());
    }
    if newly_connected {
        spawn_stable_budget_reset(ui);
    }
    ui.set_connected(true);
    set_status(ui, "Connected");
    if newly_connected {
        set_traffic_totals(ui, 0, 0);
        start_spark_animation(ui.as_weak());
    }
    clear_busy_after_click_floor(ui);
    let port = VPN_SOCKS_PORT.load(Ordering::Relaxed);
    spawn_through_tunnel_health_check(ui, store, engine, logs, port, connected_session);
    spawn_exit_ip_lookup(ui.as_weak(), port, connected_session);
}

/// Verifies a freshly started proxy core end to end through its local SOCKS
/// listener, then starts the platform path before the UI may show Connected.
fn spawn_proxy_verification(
    ui: &AppWindow,
    store: &Arc<Mutex<Store>>,
    engine: &EngineHandle,
    logs: &LogBuffer,
) {
    let probe_session = session();
    let port = VPN_SOCKS_PORT.load(Ordering::Relaxed);
    let http_port = store
        .lock()
        .map(|guard| guard.settings.http_port)
        .unwrap_or(0);
    PROXY_VERIFY_SESSION.store(probe_session, Ordering::SeqCst);
    let weak = ui.as_weak();
    let logs = logs.clone();
    let store = store.clone();
    let engine = engine.clone();
    std::thread::spawn(move || {
        enum Outcome {
            Verified {
                message: String,
                tunnel_setup: Option<DesktopTunnelSetup>,
            },
            Failed {
                message: String,
                summary: &'static str,
            },
        }
        let mut tunnel_setup: Option<DesktopTunnelSetup> = None;
        let probe_result: Result<String, (String, &'static str)> = (|| {
            if !wait_local_tcp(port, Duration::from_secs(5)) {
                return Err((
                    format!("proxy check: SOCKS 127.0.0.1:{port} never opened"),
                    "Proxy unreachable",
                ));
            }
            // A desktop tunnel captures the proxy core's own DNS sockets too.
            // Bring up the helper (and its loopback DNS relay) before probing
            // the core so the generated config's relay DNS upstream is live.
            #[cfg(not(target_os = "android"))]
            {
                let tunnel_mode = store
                    .lock()
                    .map(|guard| guard.settings.tunnel_mode)
                    .unwrap_or(false);
                if tunnel_mode {
                    if session() != probe_session {
                        return Err((
                            "connection attempt was superseded".to_string(),
                            "Proxy unreachable",
                        ));
                    }
                    let setup = setup_desktop_tunnel(&store, &logs, port, probe_session).map_err(
                        |error| (format!("tunnel mode: {error}"), "Desktop tunnel failed"),
                    )?;
                    tunnel_setup = Some(setup);
                }
            }
            match proxy_probe(port) {
                ProxyProbe::Ok(message) => {
                    if http_port > 0 && http_port != port {
                        if !wait_local_tcp(http_port, Duration::from_secs(3)) {
                            Err((
                                format!(
                                    "proxy check: HTTP proxy 127.0.0.1:{http_port} never opened"
                                ),
                                "HTTP proxy unreachable",
                            ))
                        } else {
                            match http_proxy_probe(http_port) {
                                Ok(()) => Ok(message),
                                Err(error) => Err((
                                    format!(
                                        "proxy check FAILED via HTTP proxy 127.0.0.1:{http_port}: {error}"
                                    ),
                                    "HTTP proxy unreachable",
                                )),
                            }
                        }
                    } else {
                        Ok(message)
                    }
                }
                ProxyProbe::Dns(message) => Err((message, "Proxy DNS issue")),
                ProxyProbe::Failed(message) => Err((message, "Proxy unreachable")),
            }
        })();
        let outcome = match probe_result {
            Ok(message) => Outcome::Verified {
                message,
                tunnel_setup,
            },
            Err((message, summary)) => Outcome::Failed { message, summary },
        };
        let _ = slint::invoke_from_event_loop(move || {
            if PROXY_VERIFY_SESSION.load(Ordering::SeqCst) == probe_session {
                PROXY_VERIFY_SESSION.store(0, Ordering::SeqCst);
            }
            if session() != probe_session {
                return;
            }
            if matches!(
                connection_phase(),
                ConnectionPhase::Disconnected | ConnectionPhase::Failed
            ) {
                return;
            }
            match outcome {
                Outcome::Verified {
                    message,
                    tunnel_setup,
                } => {
                    PROXY_VERIFIED_SESSION.store(probe_session, Ordering::SeqCst);
                    #[cfg(target_os = "android")]
                    crate::logcat(&message);
                    if let Some(ui) = weak.upgrade() {
                        push_log(&ui, &logs, message);
                        spawn_proxy_post_connect(
                            &ui,
                            &store,
                            &engine,
                            &logs,
                            port,
                            probe_session,
                            tunnel_setup,
                        );
                    }
                    // With no Activity attached, reattach sees the verified
                    // marker and resumes spawn_proxy_post_connect.
                }
                Outcome::Failed { message, summary } => {
                    #[cfg(target_os = "android")]
                    crate::logcat(&message);
                    if let Some(ui) = weak.upgrade() {
                        report_session_failure(
                            &ui,
                            &engine,
                            &logs,
                            &store,
                            probe_session,
                            message,
                            summary,
                        );
                    } else {
                        background_session_failure();
                        #[cfg(target_os = "android")]
                        crate::tunnel::emit_event(EngineEvent::State(EngineState::Error(
                            summary.to_string(),
                        )));
                    }
                }
            }
        });
    });
}

/// Runs the platform handoff after the proxy core is verified: Android
/// VpnService/tun2socks or desktop TUN/system proxy. Connected is only painted
/// once this path is live (Android reports ProxyReady; desktop finalizes here).
fn spawn_proxy_post_connect(
    ui: &AppWindow,
    store: &Arc<Mutex<Store>>,
    engine: &EngineHandle,
    logs: &LogBuffer,
    port: u16,
    probe_session: u64,
    prepared_tunnel: Option<DesktopTunnelSetup>,
) {
    PROXY_HANDOFF_SESSION.store(probe_session, Ordering::SeqCst);
    #[cfg(target_os = "android")]
    {
        let _ = (ui, store, engine, logs, prepared_tunnel);
        std::thread::spawn(move || {
            wait_android_tunnel_bypasses_current(Duration::from_millis(2200));
            if session() != probe_session {
                return;
            }
            // MainActivity releases the no-leak sinkhole only after the VPN
            // consent step, immediately before starting the replacement VPN.
            crate::start_android_vpn(port, probe_session);
        });
    }

    #[cfg(not(target_os = "android"))]
    {
        struct SetupFailure {
            detail: String,
            summary: &'static str,
        }
        let weak = ui.as_weak();
        let logs = logs.clone();
        let store = store.clone();
        let engine = engine.clone();
        std::thread::spawn(move || {
            if session() != probe_session {
                return;
            }
            let settings = store.lock().unwrap().settings.clone();
            let proxy_settings = ProxySettings {
                socks_port: settings.socks_port,
                http_port: settings.http_port,
            };
            let full_tunnel = settings.tunnel_mode && settings.tunnel_routes.trim().is_empty();
            let mut tunnel_setup: Option<DesktopTunnelSetup> = prepared_tunnel;
            let result: Result<(), SetupFailure> = (|| {
                if settings.tunnel_mode && tunnel_setup.is_none() {
                    if session() != probe_session {
                        return Ok(());
                    }
                    tunnel_setup = Some(
                        setup_desktop_tunnel(&store, &logs, port, probe_session).map_err(
                            |error| SetupFailure {
                                detail: format!("tunnel mode: {error}"),
                                summary: "Desktop tunnel failed",
                            },
                        )?,
                    );
                }
                if session() != probe_session {
                    return Ok(());
                }
                if settings.system_proxy && full_tunnel {
                    // Full TUN captures everything; a stale OS proxy pointing
                    // at an old local port would only break apps.
                    let _ = system_proxy::disable();
                } else if settings.system_proxy {
                    if let Err(error) = system_proxy::enable(proxy_settings) {
                        let _ = system_proxy::disable();
                        if settings.tunnel_mode {
                            push_log_via_current(
                                &logs,
                                format!("system proxy: {error} (split tunnel remains active)"),
                            );
                        } else {
                            return Err(SetupFailure {
                                detail: format!("system proxy: {error}"),
                                summary: "System proxy failed",
                            });
                        }
                    }
                    if session() != probe_session {
                        let _ = system_proxy::disable();
                        return Ok(());
                    }
                }
                if settings.tunnel_mode && crate::desktop_tun::active() {
                    let expected_v4 = std::net::IpAddr::V4(crate::desktop_tun::TUN_ADDRESS_V4);
                    let expected_v6 = std::net::IpAddr::V6(crate::desktop_tun::TUN_ADDRESS_V6);
                    verify_desktop_tun_path(
                        expected_v4,
                        expected_v6,
                        &settings.tunnel_routes,
                        Duration::from_secs(6),
                    )
                    .map_err(|error| SetupFailure {
                        detail: format!("desktop tunnel traffic check: {error}"),
                        summary: "Desktop tunnel failed",
                    })?;
                }
                Ok(())
            })();
            let _ = slint::invoke_from_event_loop(move || {
                if session() != probe_session {
                    return;
                }
                let Some(ui) = weak.upgrade() else { return };
                match result {
                    Ok(()) => {
                        if let Some(setup) = tunnel_setup {
                            push_log(&ui, &logs, setup.message);
                            if !setup.profiles_for_bg.is_empty() {
                                let bg_session = probe_session;
                                let profiles = setup.profiles_for_bg;
                                std::thread::spawn(move || {
                                    let cidrs = profile_endpoint_bypasses(
                                        &profiles,
                                        Duration::from_secs(2),
                                    );
                                    if !cidrs.is_empty()
                                        && session() == bg_session
                                        && crate::desktop_tun::active()
                                    {
                                        let _ = crate::desktop_tun::add_bypasses(&cidrs);
                                    }
                                });
                            }
                        }
                        let profile = store.lock().unwrap().selected_profile().cloned();
                        if let Some(profile) = profile {
                            resolve_endpoint_async(&ui, &profile);
                        }
                        mark_proxy_connected(&ui, &store, &engine, &logs, probe_session);
                        if settings.tunnel_mode {
                            spawn_desktop_tunnel_supervisor(&ui, &logs, &store, probe_session);
                        }
                    }
                    Err(failure) => report_session_failure(
                        &ui,
                        &engine,
                        &logs,
                        &store,
                        probe_session,
                        failure.detail,
                        failure.summary,
                    ),
                }
            });
        });
    }
}

#[cfg(not(target_os = "android"))]
struct DesktopTunnelSetup {
    message: String,
    profiles_for_bg: Vec<config::Profile>,
}

#[cfg(target_os = "android")]
struct DesktopTunnelSetup;

#[cfg(not(target_os = "android"))]
fn setup_desktop_tunnel(
    store: &Arc<Mutex<Store>>,
    logs: &LogBuffer,
    port: u16,
    _started: u64,
) -> Result<DesktopTunnelSetup, String> {
    let (enabled, bypass, profiles, selected_id, dns, relay_dns, routes) = {
        let guard = store.lock().unwrap();
        let enabled = guard.settings.tunnel_mode;
        let bypass = effective_bypass(&guard.settings);
        let mut dns: Vec<String> = guard
            .settings
            .custom_dns
            .split(|character: char| character == ',' || character.is_whitespace())
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(ToOwned::to_owned)
            .collect();
        if dns.is_empty() {
            dns = vec!["1.1.1.1".to_string(), "8.8.8.8".to_string()];
        }
        let relay_dns = guard
            .selected_profile()
            .filter(|profile| profile.is_proxy())
            .map(|profile| {
                config::desktop_dns_upstreams(profile.core, &profile.config, &guard.settings)
            })
            .unwrap_or_else(|| dns.clone());
        let routes: Vec<String> = guard
            .settings
            .tunnel_routes
            .split(',')
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(ToOwned::to_owned)
            .collect();
        (
            enabled,
            bypass,
            guard.profiles.clone(),
            guard.selected_id.clone(),
            dns,
            relay_dns,
            routes,
        )
    };
    if !enabled {
        return Err("tunnel mode is disabled".to_string());
    }
    let mut bypass = bypass;
    for cidr in profile_endpoint_bypasses_selected(
        &profiles,
        selected_id.as_deref(),
        Duration::from_secs(2),
    ) {
        if !bypass.contains(&cidr) {
            bypass.push(cidr);
        }
    }
    let profiles_for_bg = profiles.clone();
    if bypass.len() > 1000 {
        push_log_via_current(
            logs,
            format!(
                "installing {} bypass prefixes; the first connect may take a little longer",
                bypass.len()
            ),
        );
    }
    let result = if crate::desktop_tun::active_matches(port, &dns, &routes, &bypass, &relay_dns) {
        // Keep the live TUN across a reconnect so the routing gap stays
        // blocked; the helper can absorb newly added endpoint bypasses
        // through its control file.
        let message = match crate::desktop_tun::add_bypasses(&bypass) {
            Ok(()) => "desktop tunnel kept across reconnect".to_string(),
            Err(error) => {
                format!("desktop tunnel kept across reconnect (bypass refresh failed: {error})")
            }
        };
        Ok(message)
    } else {
        crate::desktop_tun::start(port, &bypass, &dns, &routes, &relay_dns)
    };
    result.map(|message| DesktopTunnelSetup {
        message,
        profiles_for_bg,
    })
}

/// Parses a split-tunnel IPv4 CIDR into a destination that follows the same
/// route (the network address is avoided for /0../30 prefixes).
#[cfg(not(target_os = "android"))]
fn parse_ipv4_route_target(raw: &str) -> Result<std::net::Ipv4Addr, String> {
    use std::net::Ipv4Addr;
    let (address, prefix) = raw
        .split_once('/')
        .ok_or_else(|| format!("split route {raw} has no prefix"))?;
    let address: Ipv4Addr = address
        .parse()
        .map_err(|error| format!("bad split route {raw}: {error}"))?;
    let prefix: u32 = prefix
        .parse()
        .map_err(|error| format!("bad split route {raw}: {error}"))?;
    if prefix > 32 {
        return Err(format!("bad split route {raw}: prefix > 32"));
    }
    let mask = if prefix == 0 {
        0
    } else {
        u32::MAX << (32 - prefix)
    };
    let network = u32::from(address) & mask;
    let target = if prefix < 31 {
        network.saturating_add(1)
    } else {
        network
    };
    Ok(Ipv4Addr::from(target))
}

#[cfg(not(target_os = "android"))]
fn parse_ipv6_route_target(raw: &str) -> Result<std::net::Ipv6Addr, String> {
    use std::net::Ipv6Addr;
    let (address, prefix) = raw
        .split_once('/')
        .ok_or_else(|| format!("split route {raw} has no prefix"))?;
    let address: Ipv6Addr = address
        .parse()
        .map_err(|error| format!("bad split route {raw}: {error}"))?;
    let prefix: u32 = prefix
        .parse()
        .map_err(|error| format!("bad split route {raw}: {error}"))?;
    if prefix > 128 {
        return Err(format!("bad split route {raw}: prefix > 128"));
    }
    let mask = if prefix == 0 {
        0
    } else {
        u128::MAX << (128 - prefix)
    };
    let network = u128::from(address) & mask;
    let target = if prefix < 127 { network | 1 } else { network };
    Ok(Ipv6Addr::from(target))
}

/// Kernel route lookup without sending packets: a connected UDP socket
/// selects its local source address from the route table.
#[cfg(not(target_os = "android"))]
fn udp_route_source(target: IpAddr) -> Result<Option<IpAddr>, String> {
    use std::net::UdpSocket;
    let bind = if target.is_ipv4() {
        "0.0.0.0:0"
    } else {
        "[::]:0"
    };
    let socket = UdpSocket::bind(bind).map_err(|error| format!("probe socket: {error}"))?;
    match socket.connect((target, 9)) {
        Ok(()) => socket
            .local_addr()
            .map(|local| Some(local.ip()))
            .map_err(|error| format!("probe source address: {error}")),
        Err(_) => Ok(None),
    }
}

#[cfg(not(target_os = "android"))]
fn parse_native_openvpn_addresses(text: &str) -> (IpAddr, IpAddr) {
    let mut v4 = IpAddr::V4(crate::desktop_tun::TUN_ADDRESS_V4);
    let mut v6 = IpAddr::V6(crate::desktop_tun::TUN_ADDRESS_V6);
    for line in text.lines() {
        let Some(rest) = line.trim().strip_prefix("replace-addr ") else {
            continue;
        };
        let Some(address) = rest
            .split_whitespace()
            .next()
            .and_then(|cidr| cidr.split('/').next())
            .and_then(|value| value.parse::<IpAddr>().ok())
        else {
            continue;
        };
        match address {
            IpAddr::V4(_) => v4 = address,
            IpAddr::V6(_) => v6 = address,
        }
    }
    (v4, v6)
}

#[cfg(not(target_os = "android"))]
fn native_openvpn_tun_addresses() -> (IpAddr, IpAddr) {
    let text =
        std::fs::read_to_string(paths::run_dir().join("ovpn-native.control")).unwrap_or_default();
    parse_native_openvpn_addresses(&text)
}

#[cfg(not(target_os = "android"))]
fn parse_installed_split_routes(state: &str) -> Vec<String> {
    state
        .lines()
        .filter_map(|line| line.strip_prefix("route="))
        .map(str::trim)
        .filter(|route| {
            !route.is_empty()
                && !route.starts_with("bypass:")
                && !route.starts_with("host:")
                && route.contains('/')
        })
        .map(ToOwned::to_owned)
        .collect()
}

/// Every configured split prefix can be covered by bypass routes. The helper
/// then installs no TUN route, so verifying an empty set would vacuously pass
/// and report Connected while system traffic stays on the physical network.
#[cfg(not(target_os = "android"))]
fn ensure_split_routes_effective(installed: &[String]) -> Result<(), String> {
    if installed.is_empty() {
        Err("split tunnel has no effective routes after bypass subtraction".to_string())
    } else {
        Ok(())
    }
}

/// Keep an active desktop helper TUN across an engine stop only when it is
/// acting as the kill-switch blackhole for an automatic reconnect.
#[cfg(not(target_os = "android"))]
fn should_keep_desktop_tunnel_on_stop(
    kill_switch: bool,
    active: bool,
    external_takeover: bool,
) -> bool {
    kill_switch && active && !external_takeover
}

/// Verifies that system traffic actually enters the desktop TUN:
/// - split tunnels: every configured CIDR resolves to the TUN source address;
/// - full tunnels: a real system DNS + TCP connection resolves and connects
///   with the expected TUN source address, and an available IPv6 default route
///   selects the TUN IPv6 source.
#[cfg(not(target_os = "android"))]
fn verify_desktop_tun_path(
    expected_v4: IpAddr,
    expected_v6: IpAddr,
    tunnel_routes: &str,
    timeout: Duration,
) -> Result<(), String> {
    use std::net::TcpStream;
    let routes: Vec<&str> = tunnel_routes
        .split(',')
        .map(str::trim)
        .filter(|route| !route.is_empty())
        .collect();
    if !routes.is_empty() {
        // Verify the effective routes the helper actually installed. The
        // helper subtracts bypass prefixes, so probing the raw configured CIDR
        // could target a bypass address and fail a valid tunnel; native
        // OpenVPN server-pushed routes are appended to state as well.
        let state = std::fs::read_to_string(paths::run_dir().join("tun.state"))
            .map_err(|error| format!("tunnel state unavailable for split routes: {error}"))?;
        let installed = parse_installed_split_routes(&state);
        ensure_split_routes_effective(&installed)?;
        for route in &installed {
            if route.contains(':') {
                let target = parse_ipv6_route_target(route)?;
                let source = udp_route_source(IpAddr::V6(target))?;
                if source != Some(expected_v6) {
                    return Err(format!(
                        "split route {route} left via {} instead of the tunnel",
                        source
                            .map(|value| value.to_string())
                            .unwrap_or_else(|| "no route".to_string())
                    ));
                }
            } else {
                let target = parse_ipv4_route_target(route)?;
                let source = udp_route_source(IpAddr::V4(target))?;
                if source != Some(expected_v4) {
                    return Err(format!(
                        "split route {route} left via {} instead of the tunnel",
                        source
                            .map(|value| value.to_string())
                            .unwrap_or_else(|| "no route".to_string())
                    ));
                }
            }
        }
        return Ok(());
    }

    let mut last = "no address attempted".to_string();
    let mut ipv4_verified = false;
    'hosts: for host in ["example.com", "www.gstatic.com"] {
        let addrs = match (host, 443).to_socket_addrs() {
            Ok(addrs) => addrs,
            Err(error) => {
                last = format!("system DNS failed for {host}: {error}");
                continue;
            }
        };
        for addr in addrs.filter(|address| address.is_ipv4()) {
            match TcpStream::connect_timeout(&addr, timeout) {
                Ok(stream) => match stream.local_addr() {
                    Ok(local) if local.ip() == expected_v4 => {
                        ipv4_verified = true;
                        break 'hosts;
                    }
                    Ok(local) => {
                        last = format!(
                            "traffic to {addr} left via {} instead of the tunnel",
                            local.ip()
                        );
                    }
                    Err(error) => last = format!("local address failed: {error}"),
                },
                Err(error) => last = format!("TCP connect to {addr} failed: {error}"),
            }
        }
    }

    // If IPv6 is available at all, its route must select the TUN address; a
    // host with no IPv6 route returns None here and has no v6 path to leak.
    if let Ok(Some(source)) = udp_route_source(
        "2606:4700:4700::1111"
            .parse::<IpAddr>()
            .expect("valid IPv6 literal"),
    ) {
        if source != expected_v6 {
            return Err(format!(
                "IPv6 traffic leaves via {source} instead of the tunnel"
            ));
        }
    }
    if ipv4_verified {
        Ok(())
    } else {
        Err(last)
    }
}

/// Resolves the public exit address after a proxy connection is fully ready.
fn spawn_exit_ip_lookup(weak: Weak<AppWindow>, port: u16, probe_session: u64) {
    std::thread::spawn(move || {
        let (fast_v4, fast_v6) = fetch_exit_ips_fast(Some(port));
        let (ipv4, ipv6) = if fast_v4.is_none() && fast_v6.is_none() {
            match fetch_exit_ips(port) {
                Some((v4, v6)) => (v4, v6),
                None => (None, None),
            }
        } else {
            (fast_v4, fast_v6)
        };
        if ipv4.is_none() && ipv6.is_none() {
            return;
        }
        let country = ipv4
            .or(ipv6)
            .and_then(|ip| crate::country::lookup(ip).map(str::to_string));
        let v4 = ipv4.map(|ip| ip.to_string());
        let v6 = ipv6.map(|ip| ip.to_string());
        #[cfg(target_os = "android")]
        crate::logcat(&format!(
            "public exit: {} {} (via socks)",
            v4.as_deref().unwrap_or("-"),
            v6.as_deref().unwrap_or("-")
        ));
        let _ = slint::invoke_from_event_loop(move || {
            let Some(ui) = weak.upgrade() else {
                return;
            };
            if session() != probe_session
                || !ui.get_connected()
                || NATIVE_TUNNEL_ACTIVE.load(Ordering::SeqCst)
            {
                return;
            }
            set_last_network(v4.as_deref(), v6.as_deref(), country.as_deref());
            set_network_text(
                &ui,
                v4.as_deref().unwrap_or_default(),
                v6.as_deref().unwrap_or_default(),
            );
            set_outbound_location(&ui, country.as_deref());
        });
    });
}

fn should_schedule_reconnect(
    was_connected: bool,
    want_connected: bool,
    external_takeover: bool,
    attempts: u32,
    max_attempts: u32,
) -> bool {
    was_connected
        && want_connected
        && !external_takeover
        && (max_attempts == 0 || attempts < max_attempts)
}

/// Stops any pending or active automatic reconnect before a deliberate
/// disconnect or process shutdown.
pub(crate) fn cancel_reconnect() {
    RECONNECT.cancel();
}

fn schedule_reconnect(
    ui: &AppWindow,
    store: &Arc<Mutex<Store>>,
    engine: &EngineHandle,
    logs: &LogBuffer,
    reason: &str,
    was_connected: bool,
    external_takeover: bool,
) -> bool {
    let (max_attempts, max_delay_secs) = store
        .lock()
        .map(|guard| {
            (
                guard.settings.reconnect_attempts,
                guard.settings.reconnect_max_delay_secs,
            )
        })
        .unwrap_or((
            config::DEFAULT_RECONNECT_ATTEMPTS,
            config::DEFAULT_RECONNECT_MAX_DELAY_SECS,
        ));
    if !should_schedule_reconnect(
        was_connected,
        RECONNECT.wants_connection(),
        external_takeover,
        RECONNECT.attempts(),
        max_attempts,
    ) {
        return false;
    }
    if !NETWORK_ONLINE.load(Ordering::SeqCst) {
        if RECONNECT.begin_waiting() {
            show_waiting_for_network(ui, logs, reason);
        }
        return true;
    }
    let Some((attempt, epoch)) =
        RECONNECT.start_next(was_connected, external_takeover, max_attempts)
    else {
        return false;
    };
    record_connection_transition(
        ui,
        logs,
        ConnectionPhase::Reconnecting,
        "reconnect_scheduled",
        format!("attempt={attempt} reason={reason}"),
    );
    let delay = reconnect_delay(attempt, max_delay_secs, reconnect_jitter_seed());
    let attempt_label = if max_attempts == 0 {
        format!("{attempt} (unlimited)")
    } else {
        format!("{attempt}/{max_attempts}")
    };
    ui.set_connected(false);
    ui.set_busy(true);
    set_status(ui, "Reconnecting…");
    push_log(
        ui,
        logs,
        format!(
            "connection dropped ({reason}); reconnecting attempt {attempt_label} in {:.1}s",
            delay.as_secs_f32()
        ),
    );
    let weak = ui.as_weak();
    let logs = logs.clone();
    let store = store.clone();
    let engine = engine.clone();
    std::thread::spawn(move || {
        std::thread::sleep(delay);
        let _ = slint::invoke_from_event_loop(move || {
            let Some(ui) = weak.upgrade() else { return };
            if !NETWORK_ONLINE.load(Ordering::SeqCst) {
                if RECONNECT.defer_attempt(epoch) {
                    show_waiting_for_network(&ui, &logs, "network offline");
                }
                return;
            }
            if !RECONNECT.is_current_attempt(epoch) || ui.get_connected() {
                return;
            }
            start_connection_inner(&ui, &store, &engine, &logs, false, true);
        });
    });
    true
}

/// Fails a start that never reaches `Running`: without this the bar can sit in
/// "Connecting…" forever, which is exactly when users start double-clicking.
fn spawn_start_watchdog(
    ui: &AppWindow,
    store: &Arc<Mutex<Store>>,
    engine: &EngineHandle,
    logs: &LogBuffer,
    native: bool,
    wait: Duration,
) {
    let weak = ui.as_weak();
    let logs = logs.clone();
    let store = store.clone();
    let engine = engine.clone();
    let started = session();
    std::thread::spawn(move || {
        std::thread::sleep(wait);
        let _ = slint::invoke_from_event_loop(move || {
            let Some(ui) = weak.upgrade() else { return };
            if session() != started || ui.get_connected() || !ui.get_busy() {
                return;
            }
            if PROXY_VERIFY_SESSION.load(Ordering::SeqCst) == started
                || PROXY_VERIFIED_SESSION.load(Ordering::SeqCst) == started
            {
                // The core reached Running and verification/platform setup owns
                // its own bounded timeout and failure path.
                return;
            }
            if native && NATIVE_CONNECTED_SESSION.load(Ordering::SeqCst) == started {
                return;
            }
            *BUSY_SINCE.lock().unwrap() = None;
            let reconnecting = RECONNECT.is_active();
            let reason = "connection timed out".to_string();
            record_connection_transition(
                &ui,
                &logs,
                ConnectionPhase::Failed,
                "start_timeout",
                &reason,
            );
            push_log(&ui, &logs, reason.clone());
            if native {
                // Keep no gate open for a backend that is being abandoned:
                // a late UP would otherwise turn the bar green after the
                // timeout was already reported.
                NATIVE_TUNNEL_ACTIVE.store(false, Ordering::SeqCst);
                ACTIVE_NATIVE_OPENVPN.store(false, Ordering::SeqCst);
                NATIVE_CONNECTED_SESSION.store(0, Ordering::SeqCst);
                ACTIVE_HTTP_PROXY_PORT.store(0, Ordering::Relaxed);
                crate::stop_native_tunnel();
                if KILL_SWITCH.load(Ordering::SeqCst) {
                    crate::start_kill_switch();
                }
            } else {
                engine.stop();
            }
            if schedule_reconnect(&ui, &store, &engine, &logs, &reason, reconnecting, false) {
                return;
            }
            RECONNECT.cancel();
            ui.set_busy(false);
            set_status(&ui, "Connection timed out");
        });
    });
}

/// Leave the busy state when a start is aborted before the core launches.
/// Restores the previous visual state because an aborted switch leaves the
/// running tunnel untouched.
fn cancel_starting(ui: &AppWindow, was_connected: bool) {
    let snapshot = START_SNAPSHOT.lock().unwrap().take();
    if let Some(snapshot) = snapshot {
        SESSION.store(snapshot.session, Ordering::SeqCst);
        if let Ok(mut machine) = connection_machine().lock() {
            machine.set_session(snapshot.session);
            machine.transition(snapshot.phase, "start_cancelled", "");
        }
        PROXY_VERIFY_SESSION.store(snapshot.proxy_verify_session, Ordering::SeqCst);
        PROXY_VERIFIED_SESSION.store(snapshot.proxy_verified_session, Ordering::SeqCst);
        PROXY_READY_SESSION.store(snapshot.proxy_ready_session, Ordering::SeqCst);
        set_active_profile_name(&snapshot.active_profile_name);
        set_active_profile_id(&snapshot.active_profile_id);
        ui.set_active_profile(snapshot.active_profile_name.into());
    } else if let Ok(mut machine) = connection_machine().lock() {
        machine.transition(
            if was_connected {
                ConnectionPhase::Connected
            } else {
                ConnectionPhase::Disconnected
            },
            "start_cancelled",
            "",
        );
    }
    *BUSY_SINCE.lock().unwrap() = None;
    ui.set_busy(false);
    ui.set_connected(was_connected);
    if !was_connected {
        RECONNECT.cancel();
    }
    set_status(
        &ui,
        if was_connected {
            "Connected"
        } else {
            "Disconnected"
        },
    );
    // Entering the busy state stops the sinkhole; an aborted start (no profile,
    // credentials dialog) must hand the VPN slot back when disconnected.
    if !was_connected && KILL_SWITCH.load(Ordering::SeqCst) {
        crate::start_kill_switch();
    }
}

/// Watches the privileged desktop helper after a successful start. If the
/// helper or tun2socks exits while the connection is still wanted, feed a
/// normal engine error through the state machine so reconnect policy and
/// kill-switch handling run exactly as for a core crash.
#[cfg(not(target_os = "android"))]
fn spawn_desktop_tunnel_supervisor(
    ui: &AppWindow,
    logs: &LogBuffer,
    store: &Arc<Mutex<Store>>,
    supervised_session: u64,
) {
    let weak = ui.as_weak();
    let logs = logs.clone();
    let store = store.clone();
    let monitor_generation = HEALTH_MONITOR_GENERATION.fetch_add(1, Ordering::SeqCst) + 1;
    std::thread::spawn(move || loop {
        std::thread::sleep(Duration::from_millis(500));
        if HEALTH_MONITOR_GENERATION.load(Ordering::SeqCst) != monitor_generation {
            return;
        }
        if session() != supervised_session
            || connection_phase() != ConnectionPhase::Connected
            || !crate::desktop_tun::active()
        {
            return;
        }
        if let Some(detail) = crate::desktop_tun::take_payload_failure() {
            let weak = weak.clone();
            let logs = logs.clone();
            let store = store.clone();
            let _ = slint::invoke_from_event_loop(move || {
                let Some(ui) = weak.upgrade() else { return };
                if session() != supervised_session
                    || !ui.get_connected()
                    || !crate::desktop_tun::active()
                {
                    return;
                }
                let engine = ENGINE_HANDLE.lock().unwrap().clone();
                if let Some(engine) = engine {
                    report_session_failure(
                        &ui,
                        &engine,
                        &logs,
                        &store,
                        supervised_session,
                        format!(
                            "desktop tunnel payload exited unexpectedly ({detail}); reconnecting"
                        ),
                        "Desktop tunnel stopped",
                    );
                }
            });
            return;
        }
        if crate::desktop_tun::helper_running() {
            continue;
        }
        let weak = weak.clone();
        let logs = logs.clone();
        let store = store.clone();
        let _ = slint::invoke_from_event_loop(move || {
            let Some(ui) = weak.upgrade() else { return };
            if session() != supervised_session
                || !ui.get_connected()
                || !crate::desktop_tun::active()
            {
                return;
            }
            crate::desktop_tun::invalidate_live();
            let engine = ENGINE_HANDLE.lock().unwrap().clone();
            if let Some(engine) = engine {
                report_session_failure(
                    &ui,
                    &engine,
                    &logs,
                    &store,
                    supervised_session,
                    "desktop tunnel helper exited unexpectedly; reconnecting".to_string(),
                    "Desktop tunnel stopped",
                );
            }
        });
        return;
    });
}

/// Periodic OS-route probe for the experimental desktop native OpenVPN TUN.
#[cfg(not(target_os = "android"))]
fn spawn_desktop_native_health_check(
    ui: &AppWindow,
    store: &Arc<Mutex<Store>>,
    engine: &EngineHandle,
    logs: &LogBuffer,
    supervised_session: u64,
) {
    let tunnel_routes = store
        .lock()
        .map(|guard| guard.settings.tunnel_routes.clone())
        .unwrap_or_default();
    let weak = ui.as_weak();
    let store = store.clone();
    let engine = engine.clone();
    let logs = logs.clone();
    let monitor_generation = HEALTH_MONITOR_GENERATION.fetch_add(1, Ordering::SeqCst) + 1;
    std::thread::spawn(move || {
        let mut health = HealthHysteresis::new(3, 2);
        loop {
            std::thread::sleep(Duration::from_secs(15));
            if HEALTH_MONITOR_GENERATION.load(Ordering::SeqCst) != monitor_generation {
                return;
            }
            if session() != supervised_session
                || connection_phase() != ConnectionPhase::Connected
                || !crate::desktop_tun::active()
            {
                return;
            }
            let (expected_v4, expected_v6) = native_openvpn_tun_addresses();
            let ok = verify_desktop_tun_path(
                expected_v4,
                expected_v6,
                &tunnel_routes,
                Duration::from_secs(6),
            )
            .is_ok();
            match health.record(ok) {
                Some(HealthChange::BecameUnhealthy) => {
                    let weak = weak.clone();
                    let store = store.clone();
                    let engine = engine.clone();
                    let logs = logs.clone();
                    let _ = slint::invoke_from_event_loop(move || {
                        let Some(ui) = weak.upgrade() else { return };
                        if session() != supervised_session
                            || !ui.get_connected()
                            || connection_phase() != ConnectionPhase::Connected
                            || !crate::desktop_tun::active()
                        {
                            return;
                        }
                        report_session_failure(
                            &ui,
                            &engine,
                            &logs,
                            &store,
                            supervised_session,
                            "native OpenVPN traffic check failed 3 times; reconnecting".to_string(),
                            "Native tunnel unhealthy",
                        );
                    });
                    return;
                }
                Some(HealthChange::Recovered) => {
                    let weak = weak.clone();
                    let logs = logs.clone();
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(ui) = weak.upgrade() {
                            push_log(
                                &ui,
                                &logs,
                                "native OpenVPN traffic check recovered".to_string(),
                            );
                        }
                    });
                }
                None => {}
            }
        }
    });
}

/// Writes a native-tunnel profile or credentials file with user-only access.
#[cfg(not(target_os = "android"))]
fn write_private_text(path: &std::path::Path, text: &str) -> Result<(), String> {
    use std::io::Write as _;
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(path).map_err(|error| error.to_string())?;
    let result = (|| -> Result<(), String> {
        bamdad_core::paths::restrict_private_file(path).map_err(|error| error.to_string())?;
        file.write_all(text.as_bytes())
            .map_err(|error| error.to_string())?;
        file.flush().map_err(|error| error.to_string())
    })();
    if result.is_err() {
        drop(file);
        let _ = std::fs::remove_file(path);
    }
    result
}

/// Polls the OpenVPN sidecar's /traffic endpoint while a native TUN session is
/// active. The endpoint returns per-poll deltas.
#[cfg(not(target_os = "android"))]
fn start_native_telemetry(ui: Weak<AppWindow>, port: u16, generation: u64) {
    let runtime = NATIVE_RUNTIME.lock().unwrap().clone();
    let Some(runtime) = runtime else {
        return;
    };
    runtime.spawn(async move {
        let mut total_up = 0u64;
        let mut total_down = 0u64;
        loop {
            tokio::time::sleep(Duration::from_secs(1)).await;
            if NATIVE_GENERATION.load(Ordering::SeqCst) != generation {
                break;
            }
            if let Ok((up, down)) = bamdad_core::stats::query_clash_traffic("127.0.0.1", port).await
            {
                total_up = total_up.saturating_add(up);
                total_down = total_down.saturating_add(down);
                let weak = ui.clone();
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(ui) = weak.upgrade() {
                        set_traffic_totals(&ui, total_up, total_down);
                    }
                });
            }
        }
    });
}

/// Tails the helper log (which includes the OpenVPN core log) into the UI log.
#[cfg(not(target_os = "android"))]
fn start_native_log_tail(ui: Weak<AppWindow>, logs: LogBuffer, generation: u64) {
    std::thread::spawn(move || {
        use std::io::{Read, Seek, SeekFrom};
        let path = paths::run_dir().join("tun.log");
        let mut offset = 0u64;
        let mut partial = String::new();
        loop {
            if NATIVE_GENERATION.load(Ordering::SeqCst) != generation {
                break;
            }
            if let Ok(mut file) = std::fs::File::open(&path) {
                if file.seek(SeekFrom::Start(offset)).is_ok() {
                    let mut text = String::new();
                    if file.read_to_string(&mut text).is_ok() && !text.is_empty() {
                        offset = offset.saturating_add(text.len() as u64);
                        partial.push_str(&text);
                        let mut lines = Vec::new();
                        while let Some(index) = partial.find('\n') {
                            let line: String = partial.drain(..=index).collect();
                            let line = line.trim_end().to_string();
                            if !line.is_empty() {
                                lines.push(line);
                            }
                        }
                        if !lines.is_empty() {
                            let weak = ui.clone();
                            let logs = logs.clone();
                            let _ = slint::invoke_from_event_loop(move || {
                                if let Some(ui) = weak.upgrade() {
                                    for line in lines {
                                        push_log(&ui, &logs, line);
                                    }
                                }
                            });
                        }
                    }
                }
            }
            std::thread::sleep(Duration::from_millis(500));
        }
    });
}

/// Restores desktop routing when the tunnel is no longer wanted.
#[cfg(not(target_os = "android"))]
fn stop_desktop_tunnel() {
    crate::desktop_tun::stop();
}

/// `desktop_tun::stop` waits up to a few seconds for the helper to exit, so it
/// must never run on the Slint thread.
#[cfg(not(target_os = "android"))]
fn stop_desktop_tunnel_async() {
    let token = crate::desktop_tun::request_stop();
    std::thread::spawn(move || crate::desktop_tun::stop_token(token));
}

fn new_session() -> u64 {
    let session = SESSION.fetch_add(1, Ordering::SeqCst) + 1;
    PROXY_VERIFY_SESSION.store(0, Ordering::SeqCst);
    PROXY_VERIFIED_SESSION.store(0, Ordering::SeqCst);
    PROXY_READY_SESSION.store(0, Ordering::SeqCst);
    PROXY_HANDOFF_SESSION.store(0, Ordering::SeqCst);
    if let Ok(mut machine) = connection_machine().lock() {
        machine.set_session(session);
    }
    session
}

fn session() -> u64 {
    SESSION.load(Ordering::SeqCst)
}

fn enter_starting_state(ui: &AppWindow, logs: &LogBuffer, switching: bool, reconnecting: bool) {
    let _ = new_session();
    *BUSY_SINCE.lock().unwrap() = Some(Instant::now());
    record_connection_transition(
        ui,
        logs,
        if switching {
            ConnectionPhase::Switching
        } else if reconnecting {
            ConnectionPhase::Reconnecting
        } else {
            ConnectionPhase::Connecting
        },
        if switching {
            "switch_requested"
        } else if reconnecting {
            "reconnect_requested"
        } else {
            "connect_requested"
        },
        "",
    );
    ui.set_connected(false);
    ui.set_busy(true);
    set_status(
        &ui,
        if switching {
            "Switching…"
        } else if reconnecting {
            "Reconnecting…"
        } else {
            "Connecting…"
        },
    );
    ui.set_total_down_text("0 B".into());
    ui.set_total_up_text("0 B".into());
    ui.set_tunnel_ip("".into());
    set_network_text(ui, "", "");
    set_outbound_location(ui, None);
    clear_last_network();
}

/// Layer-2 (TAP) profiles cannot use the userspace IP netstack. Detect the
/// common directives so the UI can explain the limitation before spawning the
/// core instead of surfacing a generic tun error.
/// Write OpenVPN credentials to a private file instead of passing them on the
/// command line. The sidecar forwards the path to the core and removes the
/// file when the connection ends.
fn write_ovpn_auth_file(
    run_dir: &std::path::Path,
    user: &str,
    pass: &str,
    response: &str,
) -> Result<std::path::PathBuf, String> {
    let path = run_dir.join(format!("ovpn-auth-{}.txt", config::new_id()));
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    use std::io::Write as _;
    let mut file = options.open(&path).map_err(|error| error.to_string())?;
    let written = (|| -> Result<(), String> {
        writeln!(file, "{user}").map_err(|error| error.to_string())?;
        writeln!(file, "{pass}").map_err(|error| error.to_string())?;
        if !response.is_empty() {
            writeln!(file, "{response}").map_err(|error| error.to_string())?;
        }
        file.flush().map_err(|error| error.to_string())
    })();
    if let Err(error) = written {
        drop(file);
        let _ = std::fs::remove_file(&path);
        return Err(error);
    }
    Ok(path)
}

fn openvpn_uses_tap(profile: &config::Profile) -> bool {
    if profile.transport != bamdad_core::Transport::OpenVpn {
        return false;
    }
    let Some(raw) = profile.raw_config.as_deref() else {
        return false;
    };
    raw.lines().any(|line| {
        let line = line.trim_start();
        if line.starts_with('#') || line.starts_with(';') {
            return false;
        }
        let Some((key, value)) = line.split_once(char::is_whitespace) else {
            return false;
        };
        let value = value.trim();
        (key.eq_ignore_ascii_case("dev") || key.eq_ignore_ascii_case("dev-type"))
            && value.eq_ignore_ascii_case("tap")
    }) || raw.contains("<tun>tap</tun>")
}

fn openvpn_needs_auth(profile: &config::Profile) -> bool {
    if profile.transport != bamdad_core::Transport::OpenVpn {
        return false;
    }
    let Some(raw) = profile.raw_config.as_deref() else {
        return false;
    };
    if raw.contains("<auth-user-pass>") {
        return false;
    }
    let has_directive = raw
        .lines()
        .any(|line| line.trim_start().starts_with("auth-user-pass"));
    if !has_directive {
        return false;
    }
    let empty = |value: Option<&String>| value.map(|value| value.trim().is_empty()).unwrap_or(true);
    empty(profile.auth_user.as_ref()) || empty(profile.auth_pass.as_ref())
}

fn open_credentials_dialog(ui: &AppWindow, store: &Arc<Mutex<Store>>, id: &str) {
    let prepared = {
        let guard = store.lock().unwrap();
        let Some(profile) = guard.profile_by_id(id) else {
            return;
        };
        (
            profile.id.clone(),
            profile.name.clone(),
            profile.auth_user.clone().unwrap_or_default(),
            profile.auth_pass.clone().unwrap_or_default(),
        )
    };
    *CREDENTIALS_TARGET.lock().unwrap() = prepared.0;
    ui.set_credentials_name(prepared.1.into());
    ui.set_credentials_user(prepared.2.into());
    ui.set_credentials_pass(prepared.3.into());
    ui.set_credentials_open(true);
}

#[cfg(not(target_os = "android"))]
fn desktop_custom_dns_csv(settings: &config::AppSettings) -> Option<String> {
    let values: Vec<&str> = settings
        .custom_dns
        .split(|character: char| character == ',' || character.is_whitespace())
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .collect();
    if values.is_empty() {
        None
    } else {
        Some(values.join(","))
    }
}

#[cfg(not(target_os = "android"))]
fn desktop_wireguard_sidecar_args(settings: &config::AppSettings, stats_port: u16) -> Vec<String> {
    let mut args = vec![
        "--socks-port".to_string(),
        settings.socks_port.to_string(),
        "--http-port".to_string(),
        settings.http_port.to_string(),
        "--stats-port".to_string(),
        stats_port.to_string(),
    ];
    if let Some(custom_dns) = desktop_custom_dns_csv(settings) {
        args.push("--dns".to_string());
        args.push(custom_dns);
    }
    args
}

fn start_connection(
    ui: &AppWindow,
    store: &Arc<Mutex<Store>>,
    engine: &EngineHandle,
    logs: &LogBuffer,
    switching: bool,
) {
    start_connection_inner(ui, store, engine, logs, switching, false);
}

fn start_connection_inner(
    ui: &AppWindow,
    store: &Arc<Mutex<Store>>,
    engine: &EngineHandle,
    logs: &LogBuffer,
    switching: bool,
    reconnecting: bool,
) {
    if !reconnecting {
        RECONNECT.begin_user_attempt();
    }
    // Flip the bar into the yellow connecting state before locking the store
    // or doing any engine work: the click must be acknowledged on the next
    // frame even when another thread holds the store lock.
    let was_connected = ui.get_connected();
    *START_SNAPSHOT.lock().unwrap() = Some(StartSnapshot {
        session: session(),
        phase: connection_phase(),
        active_profile_name: ui.get_active_profile().to_string(),
        active_profile_id: active_profile_id(),
        proxy_verify_session: PROXY_VERIFY_SESSION.load(Ordering::SeqCst),
        proxy_verified_session: PROXY_VERIFIED_SESSION.load(Ordering::SeqCst),
        proxy_ready_session: PROXY_READY_SESSION.load(Ordering::SeqCst),
    });
    // A new session invalidates any native-tunnel pollers and the previous
    // helper. Starting the native path below re-creates the helper.
    NATIVE_GENERATION.fetch_add(1, Ordering::SeqCst);
    enter_starting_state(ui, logs, switching, reconnecting);

    let (settings, profile, profiles) = {
        let guard = store.lock().unwrap();
        (
            guard.settings.clone(),
            guard.selected_profile().cloned(),
            guard.profiles.clone(),
        )
    };

    let Some(profile) = profile else {
        push_log(ui, logs, "no profile selected".to_string());
        cancel_starting(ui, was_connected);
        return;
    };
    if profile.subscription_placeholder() {
        push_log(ui, logs, "subscription is still loading".to_string());
        cancel_starting(ui, was_connected);
        return;
    }
    #[cfg(target_os = "android")]
    if settings.split_mode == "allow" {
        let self_package = "com.mehrnet.bamdad";
        let has_effective_app = settings.split_apps.iter().any(|raw| {
            let package = raw.trim();
            !package.is_empty() && package != self_package
        });
        if !has_effective_app {
            push_log(
                ui,
                logs,
                "select at least one app for allow-only split tunneling".to_string(),
            );
            cancel_starting(ui, was_connected);
            if !was_connected {
                set_status(&ui, "Select apps for split tunneling");
            }
            return;
        }
    }
    ui.set_active_profile(profile.name.clone().into());
    set_active_profile_name(&profile.name);
    set_active_profile_id(&profile.id);
    #[cfg(target_os = "android")]
    let tunnel_bypass_generation = apply_tunnel_options(&settings, &profiles);

    // OpenVPN profiles that need auth-user-pass but have neither an inline
    // block nor saved credentials ask before anything starts; the bar falls
    // back to its previous state while the dialog is open.
    if openvpn_needs_auth(&profile) {
        cancel_starting(ui, was_connected);
        *PENDING_CONNECT.lock().unwrap() = Some(profile.id.clone());
        open_credentials_dialog(ui, store, &profile.id);
        return;
    }

    if !profile.is_proxy() {
        if openvpn_uses_tap(&profile) {
            let message =
                "This OpenVPN profile uses TAP (layer 2); Bamdad supports IP (layer 3) profiles only";
            push_log(ui, logs, message.to_string());
            set_status(&ui, "OpenVPN TAP is not supported");
            cancel_starting(ui, was_connected);
            return;
        }
        #[cfg(target_os = "android")]
        {
            let Some(mut request) = profile.tunnel_profile() else {
                push_log(ui, logs, "native profile has no raw config".to_string());
                cancel_starting(ui, was_connected);
                return;
            };
            if request.config.trim().is_empty() {
                push_log(ui, logs, "native profile has an empty config".to_string());
                cancel_starting(ui, was_connected);
                return;
            }
            request.accent = settings.accent.clone();
            request.session = session();
            let json = match serde_json::to_string(&request) {
                Ok(json) => json,
                Err(error) => {
                    push_log(ui, logs, format!("could not encode native tunnel: {error}"));
                    cancel_starting(ui, was_connected);
                    return;
                }
            };
            NATIVE_TUNNEL_ACTIVE.store(true, Ordering::SeqCst);
            NATIVE_CONNECTED_SESSION.store(0, Ordering::SeqCst);
            ACTIVE_NATIVE_OPENVPN.store(
                profile.transport == bamdad_core::Transport::OpenVpn,
                Ordering::SeqCst,
            );
            ACTIVE_HTTP_PROXY_PORT.store(0, Ordering::Relaxed);
            crate::reset_native_event_state();
            engine.stop();
            crate::stop_android_vpn();
            // MainActivity releases the sinkhole only after VPN consent and
            // immediately before starting the native backend.
            push_log(
                ui,
                logs,
                format!(
                    "starting {} via {} (direct VpnService)",
                    profile.name,
                    profile.transport_label()
                ),
            );
            // Resolve any hostname endpoint bypasses before Kotlin snapshots
            // TunnelOptions into the VpnService routes. Numeric endpoints are
            // already installed synchronously, so this usually returns fast
            // (and the timeout guarantees a bad DNS server cannot block
            // connecting forever).
            let started = session();
            let start_json = json;
            let start_generation = tunnel_bypass_generation;
            std::thread::spawn(move || {
                wait_android_tunnel_bypasses(start_generation, Duration::from_millis(2200));
                if session() != started || !NATIVE_TUNNEL_ACTIVE.load(Ordering::SeqCst) {
                    return;
                }
                crate::start_native_tunnel(&start_json);
            });
            spawn_start_watchdog(ui, store, engine, logs, true, Duration::from_secs(20));
            return;
        }
        #[cfg(not(target_os = "android"))]
        {
            if profile.transport == bamdad_core::Transport::OpenVpn {
                let Some(raw) = profile.raw_config.clone() else {
                    push_log(ui, logs, "OpenVPN profile has no raw config".to_string());
                    cancel_starting(ui, was_connected);
                    return;
                };
                let Some(sidecar) = binary::resolve_desktop_ovpn() else {
                    push_log(
                        ui,
                        logs,
                        "OpenVPN sidecar not found (bamdad-ovpn)".to_string(),
                    );
                    set_status(&ui, "OpenVPN sidecar missing");
                    cancel_starting(ui, was_connected);
                    return;
                };
                if let Err(error) = paths::ensure_layout() {
                    push_log(
                        ui,
                        logs,
                        format!("could not create data directory: {error}"),
                    );
                    cancel_starting(ui, was_connected);
                    return;
                }
                // Experimental: let the official core own a helper-created
                // kernel TUN. Gated by an env until the lifecycle is exercised
                // on real desktops; the SOCKS path remains the default.
                if settings.tunnel_mode
                    && cfg!(any(target_os = "linux", target_os = "macos"))
                    && std::env::var("BAMDAD_NATIVE_OPENVPN").is_ok()
                {
                    let stats_port = match config::free_port() {
                        Ok(port) => port,
                        Err(error) => {
                            push_log(ui, logs, format!("could not reserve stats port: {error}"));
                            cancel_starting(ui, was_connected);
                            return;
                        }
                    };
                    let (native_raw, remote_bypasses) =
                        rewrite_openvpn_remote_hosts(&raw, &resolve_native_openvpn_remote);
                    let config_path =
                        paths::run_dir().join(format!("ovpn-native-{}.ovpn", config::new_id()));
                    if let Err(error) = write_private_text(&config_path, &native_raw) {
                        push_log(ui, logs, format!("could not write OpenVPN config: {error}"));
                        cancel_starting(ui, was_connected);
                        return;
                    }
                    let user = profile.auth_user.as_deref().unwrap_or_default();
                    let pass = profile.auth_pass.as_deref().unwrap_or_default();
                    let auth_path = if !user.is_empty() || !pass.is_empty() {
                        match write_ovpn_auth_file(&paths::run_dir(), user, pass, "") {
                            Ok(path) => Some(path),
                            Err(error) => {
                                let _ = std::fs::remove_file(&config_path);
                                push_log(ui, logs, format!("could not store credentials: {error}"));
                                cancel_starting(ui, was_connected);
                                return;
                            }
                        }
                    } else {
                        None
                    };
                    let mut bypass = effective_bypass(&settings);
                    for cidr in profile_endpoint_bypasses_selected(
                        &profiles,
                        Some(profile.id.as_str()),
                        Duration::from_secs(2),
                    ) {
                        if !bypass.contains(&cidr) {
                            bypass.push(cidr);
                        }
                    }
                    for cidr in remote_bypasses {
                        if !bypass.contains(&cidr) {
                            bypass.push(cidr);
                        }
                    }
                    // Loopback is already local; a host route via the physical
                    // gateway would break the OpenVPN transport itself.
                    bypass.retain(|cidr| !cidr.starts_with("127.") && !cidr.starts_with("::1"));
                    let dns: Vec<String> = settings
                        .custom_dns
                        .split(|character: char| character == ',' || character.is_whitespace())
                        .map(str::trim)
                        .filter(|value| !value.is_empty())
                        .map(ToOwned::to_owned)
                        .collect();
                    // An empty list tells the helper/sidecar to use the DNS
                    // servers pushed by OpenVPN (fallback 1.1.1.1/8.8.8.8 via
                    // the native control update when the server pushes none).
                    let routes: Vec<String> = settings
                        .tunnel_routes
                        .split(',')
                        .map(str::trim)
                        .filter(|value| !value.is_empty())
                        .map(ToOwned::to_owned)
                        .collect();
                    push_log(
                        ui,
                        logs,
                        format!(
                            "starting {} via native OpenVPN TUN (experimental)",
                            profile.name
                        ),
                    );
                    let generation = NATIVE_GENERATION.fetch_add(1, Ordering::SeqCst) + 1;
                    let weak = ui.as_weak();
                    let logs = logs.clone();
                    let store = store.clone();
                    let engine = engine.clone();
                    let started = session();
                    let sidecar = sidecar.clone();
                    let split_routes = routes.join(",");
                    engine.stop();
                    std::thread::spawn(move || {
                        let result = crate::desktop_tun::start_native_openvpn(
                            &sidecar,
                            &config_path,
                            auth_path.as_deref(),
                            stats_port,
                            &bypass,
                            &dns,
                            &routes,
                        )
                        .and_then(|message| {
                            let (expected_v4, expected_v6) = native_openvpn_tun_addresses();
                            verify_desktop_tun_path(
                                expected_v4,
                                expected_v6,
                                &split_routes,
                                Duration::from_secs(6),
                            )
                            .map_err(|error| {
                                format!("desktop tunnel traffic check failed: {error}")
                            })?;
                            Ok(message)
                        });
                        // The core has parsed the config and credentials by the
                        // time start_native_openvpn returns (or the launch
                        // failed and was torn down); never leave private profile
                        // material or credentials in the run directory.
                        let _ = std::fs::remove_file(&config_path);
                        if let Some(path) = &auth_path {
                            let _ = std::fs::remove_file(path);
                        }
                        let _ = slint::invoke_from_event_loop(move || {
                            if session() != started {
                                return;
                            }
                            let Some(ui) = weak.upgrade() else { return };
                            match result {
                                Ok(message) => {
                                    let newly_connected = record_connection_transition(
                                        &ui,
                                        &logs,
                                        ConnectionPhase::Connected,
                                        "native_openvpn_ready",
                                        "",
                                    );
                                    if newly_connected && RECONNECT.on_connected() {
                                        push_log(&ui, &logs, "reconnected".to_string());
                                    }
                                    if newly_connected {
                                        spawn_stable_budget_reset(&ui);
                                    }
                                    ui.set_connected(true);
                                    ui.set_busy(false);
                                    set_status(&ui, "Connected");
                                    *BUSY_SINCE.lock().unwrap() = None;
                                    clear_last_network();
                                    ui.set_total_down_text("0 B".into());
                                    ui.set_total_up_text("0 B".into());
                                    start_spark_animation(ui.as_weak());
                                    if let Ok(text) = std::fs::read_to_string(
                                        paths::run_dir().join("ovpn-native.control"),
                                    ) {
                                        if let Some(address) = text
                                            .lines()
                                            .find_map(|line| line.strip_prefix("replace-addr "))
                                        {
                                            let address = address
                                                .split_whitespace()
                                                .next()
                                                .unwrap_or(address);
                                            let ip = address.split('/').next().unwrap_or(address);
                                            ui.set_tunnel_ip(ip.into());
                                        }
                                    }
                                    push_log(&ui, &logs, message);
                                    spawn_desktop_tunnel_supervisor(&ui, &logs, &store, started);
                                    spawn_desktop_native_health_check(
                                        &ui, &store, &engine, &logs, started,
                                    );
                                    start_native_telemetry(ui.as_weak(), stats_port, generation);
                                    start_native_log_tail(ui.as_weak(), logs.clone(), generation);
                                }
                                Err(error) => report_session_failure(
                                    &ui,
                                    &engine,
                                    &logs,
                                    &store,
                                    started,
                                    format!("native OpenVPN tunnel: {error}"),
                                    "Native tunnel failed",
                                ),
                            }
                        });
                    });
                    return;
                }
                let stats_port = match config::free_port() {
                    Ok(port) => port,
                    Err(error) => {
                        push_log(ui, logs, format!("could not reserve stats port: {error}"));
                        cancel_starting(ui, was_connected);
                        return;
                    }
                };
                let mut extra_args = vec![
                    "--socks-port".to_string(),
                    settings.socks_port.to_string(),
                    "--http-port".to_string(),
                    settings.http_port.to_string(),
                    "--stats-port".to_string(),
                    stats_port.to_string(),
                ];
                let user = profile.auth_user.as_deref().unwrap_or_default();
                let pass = profile.auth_pass.as_deref().unwrap_or_default();
                if !user.is_empty() || !pass.is_empty() {
                    // Keep the password out of argv; the sidecar reads this
                    // 0600 file and removes it when the connection ends.
                    match write_ovpn_auth_file(&paths::run_dir(), user, pass, "") {
                        Ok(path) => {
                            extra_args.push("--auth-file".to_string());
                            extra_args.push(path.display().to_string());
                        }
                        Err(error) => {
                            push_log(ui, logs, format!("could not store credentials: {error}"));
                            cancel_starting(ui, was_connected);
                            return;
                        }
                    }
                }
                if let Some(custom_dns) = desktop_custom_dns_csv(&settings) {
                    extra_args.push("--dns".to_string());
                    extra_args.push(custom_dns);
                }
                VPN_SOCKS_PORT.store(settings.socks_port, Ordering::Relaxed);
                ACTIVE_HTTP_PROXY_PORT.store(settings.http_port, Ordering::Relaxed);
                push_log(
                    ui,
                    logs,
                    format!("starting {} via OpenVPN 3 (userspace SOCKS)", profile.name),
                );
                let spec = LaunchSpec {
                    core: CoreKind::SingBox,
                    binary: sidecar,
                    config: serde_json::Value::Null,
                    assets_dir: binary::asset_dir(),
                    work_dir: paths::run_dir(),
                    api_addr: settings.api_addr.clone(),
                    api_port: stats_port,
                    ready_port: Some(settings.socks_port),
                    mode: LaunchMode::Sidecar(SidecarSpec {
                        label: "OpenVPN".to_string(),
                        config_flag: "--config".to_string(),
                        config: raw,
                        extra_args,
                        ready_timeout: Some(Duration::from_secs(120)),
                        require_ready: true,
                    }),
                };
                #[cfg(not(target_os = "android"))]
                if !settings.tunnel_mode {
                    stop_desktop_tunnel_async();
                }
                engine.start(spec);
                spawn_start_watchdog(ui, store, engine, logs, false, Duration::from_secs(120));
                return;
            }
            let desktop_sidecar = matches!(
                profile.transport,
                bamdad_core::Transport::WireGuard | bamdad_core::Transport::AmneziaWg
            );
            if desktop_sidecar {
                let Some(raw) = profile.raw_config.clone() else {
                    push_log(ui, logs, "native profile has no raw config".to_string());
                    cancel_starting(ui, was_connected);
                    return;
                };
                let Some(sidecar) = binary::resolve_desktop_wg() else {
                    push_log(
                        ui,
                        logs,
                        "WireGuard sidecar not found (bamdad-wg)".to_string(),
                    );
                    set_status(&ui, "WireGuard sidecar missing");
                    cancel_starting(ui, was_connected);
                    return;
                };
                if let Err(error) = paths::ensure_layout() {
                    push_log(
                        ui,
                        logs,
                        format!("could not create data directory: {error}"),
                    );
                    cancel_starting(ui, was_connected);
                    return;
                }
                let stats_port = match config::free_port() {
                    Ok(port) => port,
                    Err(error) => {
                        push_log(ui, logs, format!("could not reserve stats port: {error}"));
                        cancel_starting(ui, was_connected);
                        return;
                    }
                };
                VPN_SOCKS_PORT.store(settings.socks_port, Ordering::Relaxed);
                ACTIVE_HTTP_PROXY_PORT.store(settings.http_port, Ordering::Relaxed);
                let spec = LaunchSpec {
                    core: CoreKind::SingBox,
                    binary: sidecar,
                    config: serde_json::Value::Null,
                    assets_dir: binary::asset_dir(),
                    work_dir: paths::run_dir(),
                    api_addr: settings.api_addr.clone(),
                    api_port: stats_port,
                    ready_port: Some(settings.socks_port),
                    mode: LaunchMode::Sidecar(SidecarSpec {
                        label: profile.transport_label().to_string(),
                        config_flag: "--config".to_string(),
                        config: raw,
                        extra_args: desktop_wireguard_sidecar_args(&settings, stats_port),
                        ready_timeout: None,
                        require_ready: false,
                    }),
                };
                #[cfg(not(target_os = "android"))]
                if !settings.tunnel_mode {
                    stop_desktop_tunnel_async();
                }
                engine.start(spec);
                spawn_start_watchdog(ui, store, engine, logs, false, Duration::from_secs(20));
                return;
            }
            push_log(
                ui,
                logs,
                format!(
                    "{} profiles are Android-only for now",
                    profile.transport_label()
                ),
            );
            cancel_starting(ui, was_connected);
            return;
        }
    }

    // Log the transport shape (never credentials) so reports can identify
    // slow XHTTP modes, missing ALPN or a fallback transport.
    if let Some(outbound) = profile
        .config
        .get("outbounds")
        .and_then(serde_json::Value::as_array)
        .and_then(|outbounds| outbounds.first())
    {
        if let Some(stream) = outbound.get("streamSettings") {
            let network = stream
                .get("network")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("-");
            let security = stream
                .get("security")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("-");
            let mode = stream
                .get("xhttpSettings")
                .and_then(|settings| settings.get("mode"))
                .and_then(serde_json::Value::as_str)
                .unwrap_or("-");
            let alpn = stream
                .get("tlsSettings")
                .and_then(|tls| tls.get("alpn"))
                .map(|value| value.to_string())
                .unwrap_or_else(|| "-".to_string());
            let extra = stream
                .get("xhttpSettings")
                .and_then(|settings| settings.get("extra"))
                .map(|value| value.to_string())
                .unwrap_or_else(|| "-".to_string());
            push_log(
                ui,
                logs,
                format!("transport: {network}/{security} mode={mode} alpn={alpn} extra={extra}"),
            );
        } else {
            let kind = outbound
                .get("type")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("-");
            let transport = outbound
                .get("transport")
                .and_then(|value| value.get("type"))
                .and_then(serde_json::Value::as_str)
                .unwrap_or("-");
            push_log(ui, logs, format!("transport: {kind}/{transport}"));
        }
    }

    let Some(binary_path) = binary::resolve_kind(profile.core) else {
        push_log(
            ui,
            logs,
            format!(
                "{} not found. Run scripts/fetch-{} or place it at {}",
                profile.core.label(),
                if profile.core == CoreKind::Xray {
                    "xray.sh"
                } else {
                    "singbox.sh"
                },
                profile.core.managed_path().display()
            ),
        );
        set_status(&ui, format!("{} missing", profile.core.label()));
        cancel_starting(ui, was_connected);
        return;
    };

    let api_port = match config::free_port() {
        Ok(port) => port,
        Err(error) => {
            push_log(ui, logs, format!("could not reserve API port: {error}"));
            cancel_starting(ui, was_connected);
            return;
        }
    };

    let prepared = match config::prepare_config(profile.core, &profile.config, &settings, api_port)
    {
        Ok(config) => config,
        Err(error) => {
            push_log(ui, logs, format!("invalid config: {error}"));
            cancel_starting(ui, was_connected);
            return;
        }
    };
    let mut prepared = prepared;
    if std::env::var("BAMDAD_E2E_XRAY_DEBUG").is_ok() && profile.core == CoreKind::Xray {
        if let Some(log) = prepared
            .get_mut("log")
            .and_then(|value| value.as_object_mut())
        {
            log.insert("loglevel".into(), serde_json::json!("debug"));
        }
    }

    if let Err(error) = paths::ensure_layout() {
        push_log(
            ui,
            logs,
            format!("could not create data directory: {error}"),
        );
        cancel_starting(ui, was_connected);
        return;
    }

    if NATIVE_TUNNEL_ACTIVE.swap(false, Ordering::SeqCst) {
        ACTIVE_NATIVE_OPENVPN.store(false, Ordering::SeqCst);
        NATIVE_CONNECTED_SESSION.store(0, Ordering::SeqCst);
        crate::stop_native_tunnel();
    }
    #[cfg(not(target_os = "android"))]
    if !settings.tunnel_mode {
        stop_desktop_tunnel_async();
    }
    VPN_SOCKS_PORT.store(settings.socks_port, Ordering::Relaxed);
    ACTIVE_HTTP_PROXY_PORT.store(settings.http_port, Ordering::Relaxed);

    let spec = LaunchSpec {
        core: profile.core,
        binary: binary_path,
        config: prepared,
        assets_dir: binary::asset_dir(),
        work_dir: paths::run_dir(),
        api_addr: settings.api_addr.clone(),
        api_port,
        ready_port: Some(settings.socks_port),
        mode: LaunchMode::Core,
    };

    engine.start(spec);
    spawn_start_watchdog(ui, store, engine, logs, false, Duration::from_secs(20));
}

fn stop_connection(
    ui: &AppWindow,
    store: &Arc<Mutex<Store>>,
    engine: &EngineHandle,
    logs: &LogBuffer,
) {
    cancel_reconnect();
    NATIVE_GENERATION.fetch_add(1, Ordering::SeqCst);
    ACTIVE_HTTP_PROXY_PORT.store(0, Ordering::Relaxed);
    let _ = new_session();
    *BUSY_SINCE.lock().unwrap() = None;
    record_connection_transition(
        ui,
        logs,
        ConnectionPhase::Disconnected,
        "disconnect_requested",
        "",
    );
    stop_spark_animation();
    if NATIVE_TUNNEL_ACTIVE.swap(false, Ordering::SeqCst) {
        ACTIVE_NATIVE_OPENVPN.store(false, Ordering::SeqCst);
        NATIVE_CONNECTED_SESSION.store(0, Ordering::SeqCst);
        crate::stop_native_tunnel();
    }
    engine.stop();
    crate::stop_android_vpn();
    #[cfg(not(target_os = "android"))]
    stop_desktop_tunnel_async();
    // Flip the bar before the engine reaps the child. The Stopped event can
    // lag by the termination grace time and made the button feel stuck.
    ui.set_connected(false);
    ui.set_busy(false);
    set_status(&ui, "Disconnected");
    ui.set_tunnel_ip("".into());
    set_network_text(ui, "", "");
    set_outbound_location(ui, None);

    let system_proxy_enabled = store.lock().unwrap().settings.system_proxy;
    if system_proxy_enabled {
        let weak = ui.as_weak();
        let logs = logs.clone();
        std::thread::spawn(move || {
            if let Err(error) = system_proxy::disable() {
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(ui) = weak.upgrade() {
                        push_log(
                            &ui,
                            &logs,
                            format!("could not restore system proxy: {error}"),
                        );
                    }
                });
            }
        });
    }
    schedule_idle_user_ip_refresh(ui.as_weak());
}

fn start_bridge(
    weak: Weak<AppWindow>,
    engine: EngineHandle,
    events: Receiver<EngineEvent>,
    logs: LogBuffer,
    store: Arc<Mutex<Store>>,
) {
    std::thread::spawn(move || {
        while let Ok(event) = events.recv() {
            let weak = weak.clone();
            let engine = engine.clone();
            let logs = logs.clone();
            let store = store.clone();
            let fallback = event.clone();
            let delivered = slint::invoke_from_event_loop(move || {
                if let Some(ui) = weak.upgrade() {
                    apply_event(&ui, &engine, &logs, &store, event);
                }
            });
            if delivered.is_err() {
                queue_pending_ui_event(fallback);
            }
        }
    });
}

enum ProxyProbe {
    Ok(String),
    Dns(String),
    Failed(String),
}

fn wait_local_tcp(port: u16, timeout: Duration) -> bool {
    use std::net::{SocketAddr, TcpStream};
    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    let deadline = Instant::now() + timeout;
    loop {
        if TcpStream::connect_timeout(&addr, Duration::from_millis(150)).is_ok() {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// Require a complete HTTPS response through an explicit local proxy or the
/// direct OS route (None).
///
/// Some cores acknowledge a SOCKS `CONNECT` before the remote transport is
/// actually usable. Waiting only for the SOCKS reply therefore showed a green
/// Connected bar with upload-only traffic. A TLS handshake plus HTTP response
/// proves bytes travel end to end.
fn https_probe_via(proxy_uri: Option<&str>, url: &str, timeout: Duration) -> Result<(), String> {
    let mut builder = bamdad_core::http::agent_builder()
        .timeout_connect(Some(timeout))
        .timeout_global(Some(timeout));
    if let Some(uri) = proxy_uri {
        let proxy = ureq::Proxy::new(uri).map_err(|error| format!("bad proxy {uri}: {error}"))?;
        builder = builder.proxy(Some(proxy));
    }
    let agent = builder.build().new_agent();
    let mut response = agent
        .get(url)
        .header("User-Agent", "Bamdad-proxy-check")
        .call()
        .map_err(|error| error.to_string())?;
    let status = response.status().as_u16();
    if !(200..400).contains(&status) {
        return Err(format!("{url} returned HTTP {status}"));
    }
    if status == 204 {
        return Ok(());
    }
    let body = response
        .body_mut()
        .read_to_string()
        .map_err(|error| error.to_string())?;
    if body.trim().is_empty() {
        return Err(format!("{url} returned an empty response"));
    }
    Ok(())
}

fn socks_proxy_uri(port: u16) -> String {
    format!("socks5h://127.0.0.1:{port}")
}

fn http_proxy_uri(port: u16) -> String {
    format!("http://127.0.0.1:{port}")
}

/// Domain-based HTTPS probe through a proxy. Both targets carry real HTTP
/// responses; the fixed-IP fallback is diagnostic only and never health.
fn domain_probe_via(proxy_uri: &str, timeout: Duration) -> Result<(), String> {
    match https_probe_via(Some(proxy_uri), "https://example.com/", timeout) {
        Ok(()) => Ok(()),
        Err(first) => match https_probe_via(
            Some(proxy_uri),
            "https://www.gstatic.com/generate_204",
            timeout,
        ) {
            Ok(()) => Ok(()),
            Err(second) => Err(format!("{first}; gstatic: {second}")),
        },
    }
}

const PROXY_HTTPS_TARGETS: &[(&str, &str)] = &[
    ("example.com:443", "https://example.com/"),
    (
        "www.gstatic.com:443",
        "https://www.gstatic.com/generate_204",
    ),
];

fn http_proxy_probe(port: u16) -> Result<(), String> {
    let uri = http_proxy_uri(port);
    let mut last_error = String::new();
    for (attempt, timeout) in [Duration::from_secs(4), Duration::from_secs(2)]
        .into_iter()
        .enumerate()
    {
        for (label, url) in PROXY_HTTPS_TARGETS {
            match https_probe_via(Some(&uri), url, timeout) {
                Ok(()) => return Ok(()),
                Err(error) => last_error = format!("{label}: {error}"),
            }
        }
        if attempt == 0 {
            std::thread::sleep(Duration::from_millis(100));
        }
    }
    Err(last_error)
}

/// Verify the running core end to end. Real HTTPS responses to at least one
/// domain prove remote DNS, TCP, TLS and HTTP payload through the proxy; the
/// fixed-IP HTTPS fallback only classifies a remote DNS problem and is still
/// reported as a failure.
fn proxy_probe(port: u16) -> ProxyProbe {
    let uri = socks_proxy_uri(port);
    let mut last_error = String::new();
    for (attempt, timeout) in [Duration::from_secs(4), Duration::from_secs(2)]
        .into_iter()
        .enumerate()
    {
        for (label, url) in PROXY_HTTPS_TARGETS {
            match https_probe_via(Some(&uri), url, timeout) {
                Ok(()) => {
                    return ProxyProbe::Ok(format!(
                        "proxy check: SOCKS CONNECT {label} ok via 127.0.0.1:{port} (HTTPS verified)"
                    ));
                }
                Err(error) => last_error = format!("{label}: {error}"),
            }
        }
        if attempt == 0 {
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    match https_probe_via(
        Some(&uri),
        "https://1.1.1.1/cdn-cgi/trace",
        Duration::from_secs(3),
    ) {
        Ok(()) => ProxyProbe::Dns(format!(
            "proxy check FAILED (DNS/domain): all HTTPS domain targets failed ({last_error}); 1.1.1.1:443 works — fix the config's DNS or set Custom DNS"
        )),
        Err(ip_error) => ProxyProbe::Failed(format!(
            "proxy check FAILED via SOCKS 127.0.0.1:{port}: {last_error}; 1.1.1.1 fallback: {ip_error}"
        )),
    }
}

/// Periodically verify the live proxy tunnel end to end through the local
/// SOCKS listener, and in desktop full-tunnel mode through the actual TUN and
/// system DNS path. A single failed probe is ignored; three consecutive
/// failures tear the core down so the normal reconnect state machine can
/// rebuild it.
fn spawn_through_tunnel_health_check(
    ui: &AppWindow,
    store: &Arc<Mutex<Store>>,
    engine: &EngineHandle,
    logs: &LogBuffer,
    port: u16,
    probe_session: u64,
) {
    let weak = ui.as_weak();
    let store = store.clone();
    let engine = engine.clone();
    let logs = logs.clone();
    let monitor_generation = HEALTH_MONITOR_GENERATION.fetch_add(1, Ordering::SeqCst) + 1;
    std::thread::spawn(move || {
        let mut health = HealthHysteresis::new(3, 2);
        loop {
            std::thread::sleep(Duration::from_secs(15));
            if HEALTH_MONITOR_GENERATION.load(Ordering::SeqCst) != monitor_generation {
                return;
            }
            if session() != probe_session || connection_phase() != ConnectionPhase::Connected {
                return;
            }
            let settings = store.lock().ok().map(|guard| guard.settings.clone());
            let http_port = settings.as_ref().map(|s| s.http_port).unwrap_or(0);
            let uri = socks_proxy_uri(port);
            let mut detail = String::new();
            let mut ok = match domain_probe_via(&uri, Duration::from_secs(8)) {
                Ok(()) => true,
                Err(error) => {
                    detail = format!(" (core: {error})");
                    false
                }
            };
            if ok && http_port > 0 && http_port != port {
                if let Err(error) = http_proxy_probe(http_port) {
                    ok = false;
                    detail = format!(" (http: {error})");
                }
            }
            #[cfg(not(target_os = "android"))]
            if ok {
                let tunnel = store
                    .lock()
                    .map(|guard| {
                        if guard.settings.tunnel_mode {
                            Some(guard.settings.tunnel_routes.clone())
                        } else {
                            None
                        }
                    })
                    .unwrap_or(None);
                if let Some(routes) = tunnel {
                    if crate::desktop_tun::active() {
                        let expected_v4 = std::net::IpAddr::V4(crate::desktop_tun::TUN_ADDRESS_V4);
                        let expected_v6 = std::net::IpAddr::V6(crate::desktop_tun::TUN_ADDRESS_V6);
                        if let Err(error) = verify_desktop_tun_path(
                            expected_v4,
                            expected_v6,
                            &routes,
                            Duration::from_secs(6),
                        ) {
                            ok = false;
                            detail = format!(" (tun: {error})");
                        }
                    }
                }
            }
            match health.record(ok) {
                Some(HealthChange::BecameUnhealthy) => {
                    if session() != probe_session
                        || connection_phase() != ConnectionPhase::Connected
                    {
                        return;
                    }
                    let weak = weak.clone();
                    let logs = logs.clone();
                    let detail = detail.clone();
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(ui) = weak.upgrade() {
                            if session() == probe_session
                                && ui.get_connected()
                                && connection_phase() == ConnectionPhase::Connected
                            {
                                push_log(
                                    &ui,
                                    &logs,
                                    format!(
                                        "through-tunnel health check failed 3 times{detail}; restarting tunnel"
                                    ),
                                );
                            }
                        }
                    });
                    // Health failures must stop the core even when the
                    // Android activity/UI is detached.
                    engine.stop();
                    #[cfg(target_os = "android")]
                    {
                        crate::stop_android_vpn();
                        if KILL_SWITCH.load(Ordering::SeqCst) {
                            crate::start_kill_switch();
                        }
                    }
                    return;
                }
                Some(HealthChange::Recovered) => {
                    let weak = weak.clone();
                    let logs = logs.clone();
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(ui) = weak.upgrade() {
                            push_log(
                                &ui,
                                &logs,
                                "through-tunnel health check recovered".to_string(),
                            );
                        }
                    });
                }
                None => {}
            }
        }
    });
}

/// Periodic data-plane check for native Android tunnels (WireGuard,
/// AmneziaWG, OpenVPN and IPsec). The app's own sockets are captured by the
/// native VpnService unless an allow-list excludes this package; in that case
/// the probe would bypass the tunnel and is skipped rather than claiming
/// health it cannot see.
#[cfg(target_os = "android")]
fn spawn_native_health_check(
    ui: &AppWindow,
    store: &Arc<Mutex<Store>>,
    engine: &EngineHandle,
    logs: &LogBuffer,
    probe_session: u64,
) {
    let _ = (store, engine);
    let weak = ui.as_weak();
    let logs = logs.clone();
    let monitor_generation = HEALTH_MONITOR_GENERATION.fetch_add(1, Ordering::SeqCst) + 1;
    std::thread::spawn(move || {
        let mut health = HealthHysteresis::new(3, 2);
        loop {
            std::thread::sleep(Duration::from_secs(15));
            if HEALTH_MONITOR_GENERATION.load(Ordering::SeqCst) != monitor_generation {
                return;
            }
            if session() != probe_session
                || connection_phase() != ConnectionPhase::Connected
                || !NATIVE_TUNNEL_ACTIVE.load(Ordering::SeqCst)
            {
                return;
            }
            if !crate::android_vpn_captures_app_traffic() {
                // Split tunneling in allow-only mode excludes Bamdad itself;
                // a direct probe would leave physically and falsely look
                // healthy. Kotlin's WireGuard stall watchdog covers the
                // excluded-app case for WireGuard/AmneziaWG.
                continue;
            }
            let ok = https_probe_via(None, "https://example.com/", Duration::from_secs(8)).is_ok()
                || https_probe_via(
                    None,
                    "https://www.gstatic.com/generate_204",
                    Duration::from_secs(8),
                )
                .is_ok();
            match health.record(ok) {
                Some(HealthChange::BecameUnhealthy) => {
                    if session() != probe_session
                        || connection_phase() != ConnectionPhase::Connected
                        || !NATIVE_TUNNEL_ACTIVE.load(Ordering::SeqCst)
                    {
                        return;
                    }
                    let weak = weak.clone();
                    let logs = logs.clone();
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(ui) = weak.upgrade() {
                            if session() == probe_session
                                && ui.get_connected()
                                && connection_phase() == ConnectionPhase::Connected
                            {
                                push_log(
                                    &ui,
                                    &logs,
                                    "native tunnel health check failed 3 times; restarting tunnel"
                                        .to_string(),
                                );
                            }
                        }
                    });
                    // Stop the native service and publish the failure even
                    // when no activity is attached; the relay updates the
                    // session snapshot and the next attached UI shows Error.
                    crate::stop_native_tunnel();
                    crate::tunnel::emit_event(EngineEvent::State(EngineState::Error(
                        "Native tunnel health check failed".to_string(),
                    )));
                    #[cfg(target_os = "android")]
                    if KILL_SWITCH.load(Ordering::SeqCst) {
                        crate::start_kill_switch();
                    }
                    return;
                }
                Some(HealthChange::Recovered) => {
                    let weak = weak.clone();
                    let logs = logs.clone();
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(ui) = weak.upgrade() {
                            push_log(
                                &ui,
                                &logs,
                                "native tunnel health check recovered".to_string(),
                            );
                        }
                    });
                }
                None => {}
            }
        }
    });
}

fn apply_event(
    ui: &AppWindow,
    engine: &EngineHandle,
    logs: &LogBuffer,
    store: &Arc<Mutex<Store>>,
    event: EngineEvent,
) {
    match event {
        EngineEvent::State(state) => match state {
            EngineState::Stopped => {
                // A start in flight emits Stopped from the engine it just
                // stopped (the actor answers Stop with Stopped when there is
                // no session yet). Applying that would flip a fresh native
                // connect to "Disconnected", clear NATIVE_TUNNEL_ACTIVE and
                // drop every event the new backend sends. It must also not
                // clear the new proxy's local inbound port, or updates and
                // subscription fetches fall back to a direct connection that
                // bypasses the live proxy VPN.
                let ignored = IGNORE_ENGINE_STOP_SESSION.swap(0, Ordering::SeqCst);
                if ignored != 0 {
                    // Proxy verification failure already reported the error and
                    // performed cleanup before stopping this core. The next
                    // stop pair is that core's teardown even if a new session
                    // has already begun.
                    return;
                }
                if connection_is_starting() || connection_is_switching() {
                    return;
                }
                let had_live_tunnel = NATIVE_TUNNEL_ACTIVE.load(Ordering::SeqCst)
                    && NATIVE_CONNECTED_SESSION.load(Ordering::SeqCst) != 0;
                let was_connected = ui.get_connected() || had_live_tunnel;
                if RECONNECT.is_active() && !was_connected {
                    // A reconnect attempt's old backend is finishing teardown.
                    return;
                }
                ACTIVE_HTTP_PROXY_PORT.store(0, Ordering::Relaxed);
                ui.set_connected(false);
                ui.set_busy(false);
                clear_last_network();
                ui.set_total_down_text("0 B".into());
                ui.set_total_up_text("0 B".into());
                ui.set_tunnel_ip("".into());
                set_network_text(ui, "", "");
                set_outbound_location(ui, None);
                let native_released = NATIVE_TUNNEL_ACTIVE.swap(false, Ordering::SeqCst);
                ACTIVE_NATIVE_OPENVPN.store(false, Ordering::SeqCst);
                NATIVE_CONNECTED_SESSION.store(0, Ordering::SeqCst);
                let external_takeover = EXTERNAL_TAKEOVER.swap(false, Ordering::SeqCst);
                record_connection_transition(
                    ui,
                    logs,
                    ConnectionPhase::Disconnected,
                    if external_takeover {
                        "external_takeover"
                    } else {
                        "engine_stopped"
                    },
                    "",
                );
                crate::stop_android_vpn();
                if native_released {
                    // A native backend that reports DOWN without the user
                    // disconnecting still owns a foreground service and
                    // notification. Stop it before handing the slot to the
                    // sinkhole.
                    crate::stop_native_tunnel();
                }
                #[cfg(not(target_os = "android"))]
                if !KILL_SWITCH.load(Ordering::SeqCst) {
                    // With the kill switch on, keep the helper TUN in place
                    // across the reconnect gap so traffic never drops back to
                    // the physical interface while the core is being rebuilt.
                    stop_desktop_tunnel_async();
                }
                schedule_idle_user_ip_refresh(ui.as_weak());
                *BUSY_SINCE.lock().unwrap() = None;
                if KILL_SWITCH.load(Ordering::SeqCst) && !external_takeover {
                    // Kotlin waits on the real VPN-service release signal and
                    // arms the sinkhole as soon as the slot is free, instead
                    // of pausing on a fixed 350 ms handoff delay.
                    crate::start_kill_switch();
                }
                let _ = system_proxy::disable();
                if schedule_reconnect(
                    &ui,
                    store,
                    engine,
                    logs,
                    "connection closed",
                    was_connected,
                    external_takeover,
                ) {
                    return;
                }
                RECONNECT.cancel();
                set_status(&ui, "Disconnected");
            }
            EngineState::Starting => {
                if !connection_is_switching() {
                    record_connection_transition(
                        ui,
                        logs,
                        ConnectionPhase::Starting,
                        "engine_starting",
                        "",
                    );
                }
                clear_last_network();
                ui.set_connected(false);
                ui.set_busy(true);
                set_status(
                    &ui,
                    if connection_is_switching() {
                        "Switching…"
                    } else if RECONNECT.is_active() {
                        "Reconnecting…"
                    } else {
                        "Connecting…"
                    },
                );
                ui.set_total_down_text("0 B".into());
                ui.set_total_up_text("0 B".into());
                ui.set_tunnel_ip("".into());
                set_network_text(ui, "", "");
                set_outbound_location(ui, None);
            }
            EngineState::Reconnecting => {
                record_connection_transition(
                    ui,
                    logs,
                    ConnectionPhase::Reconnecting,
                    "engine_reconnecting",
                    "",
                );
                clear_last_network();
                ui.set_connected(false);
                ui.set_busy(true);
                set_status(&ui, "Reconnecting…");
                ui.set_tunnel_ip("".into());
                set_network_text(ui, "", "");
                set_outbound_location(ui, None);
            }
            EngineState::Running => {
                if NATIVE_TUNNEL_ACTIVE.load(Ordering::SeqCst) {
                    let newly_connected = record_connection_transition(
                        ui,
                        logs,
                        ConnectionPhase::Connected,
                        "engine_running",
                        "",
                    );
                    if newly_connected && RECONNECT.on_connected() {
                        push_log(ui, logs, "reconnected".to_string());
                    }
                    if newly_connected {
                        spawn_stable_budget_reset(ui);
                    }
                    ui.set_connected(true);
                    set_status(ui, "Connected");
                    if newly_connected {
                        set_traffic_totals(ui, 0, 0);
                        start_spark_animation(ui.as_weak());
                    }
                    clear_busy_after_click_floor(ui);
                    NATIVE_CONNECTED_SESSION.store(session(), Ordering::SeqCst);
                    refresh_native_exit_ips(ui);
                    #[cfg(target_os = "android")]
                    spawn_native_health_check(ui, store, engine, logs, session());
                } else {
                    // Core Running only means the local SOCKS listener is up.
                    // Keep Connecting/Reconnecting until a real through-proxy
                    // probe succeeds so an unreachable server never shows a
                    // green Connected state.
                    ui.set_connected(false);
                    ui.set_busy(true);
                    set_status(
                        ui,
                        if RECONNECT.is_active() {
                            "Reconnecting…"
                        } else {
                            "Connecting…"
                        },
                    );
                    let current = session();
                    if PROXY_VERIFY_SESSION.load(Ordering::SeqCst) != current
                        && PROXY_VERIFIED_SESSION.load(Ordering::SeqCst) != current
                    {
                        spawn_proxy_verification(ui, store, engine, logs);
                    }
                }
            }
            EngineState::Stopping => {
                if IGNORE_ENGINE_STOP_SESSION.load(Ordering::SeqCst) != 0 {
                    // Stopping is the first half of an engine stop requested
                    // after proxy verification already reported the failure.
                    return;
                }
                let switching = connection_is_switching();
                if !switching {
                    ACTIVE_HTTP_PROXY_PORT.store(0, Ordering::Relaxed);
                }
                if switching {
                    ui.set_busy(true);
                    set_status(&ui, "Switching…");
                    return;
                }
                record_connection_transition(
                    ui,
                    logs,
                    ConnectionPhase::Stopping,
                    "engine_stopping",
                    "",
                );
                ui.set_busy(true);
                set_status(&ui, "Stopping…");
                crate::stop_android_vpn();
                #[cfg(not(target_os = "android"))]
                // With the kill switch enabled, keep the helper TUN holding
                // the route while a health-failure stop is being replaced by a
                // reconnect, matching Error/Stopped. An explicit disconnect
                // stops the helper directly before requesting this stop.
                if !should_keep_desktop_tunnel_on_stop(
                    KILL_SWITCH.load(Ordering::SeqCst),
                    crate::desktop_tun::active(),
                    EXTERNAL_TAKEOVER.load(Ordering::SeqCst),
                ) {
                    stop_desktop_tunnel_async();
                }
            }
            EngineState::Error(message) => {
                let had_live_tunnel = NATIVE_TUNNEL_ACTIVE.load(Ordering::SeqCst)
                    && NATIVE_CONNECTED_SESSION.load(Ordering::SeqCst) != 0;
                let was_connected = ui.get_connected() || RECONNECT.is_active() || had_live_tunnel;
                ACTIVE_HTTP_PROXY_PORT.store(0, Ordering::Relaxed);
                let proxy_failure = PROXY_FAILURE.swap(false, Ordering::SeqCst);
                let forwarder_failure = PROXY_FORWARDER_FAILURE.swap(false, Ordering::SeqCst);
                record_connection_transition(
                    ui,
                    logs,
                    ConnectionPhase::Failed,
                    "engine_error",
                    message.clone(),
                );
                let native_failure = NATIVE_TUNNEL_ACTIVE.swap(false, Ordering::SeqCst);
                ACTIVE_NATIVE_OPENVPN.store(false, Ordering::SeqCst);
                NATIVE_CONNECTED_SESSION.store(0, Ordering::SeqCst);
                let external_takeover = EXTERNAL_TAKEOVER.swap(false, Ordering::SeqCst);
                if native_failure {
                    crate::stop_native_tunnel();
                }
                if proxy_failure || forwarder_failure {
                    crate::stop_android_vpn();
                    IGNORE_ENGINE_STOP_SESSION.store(session(), Ordering::SeqCst);
                    engine.stop();
                }
                *BUSY_SINCE.lock().unwrap() = None;
                clear_last_network();
                ui.set_connected(false);
                ui.set_busy(false);
                let blocked = {
                    #[cfg(target_os = "android")]
                    {
                        false
                    }
                    #[cfg(not(target_os = "android"))]
                    {
                        // Only claim traffic is blocked while a live TUN is
                        // actually holding the route; a failed tunnel start
                        // has nothing blocking the physical interface yet.
                        KILL_SWITCH.load(Ordering::SeqCst) && crate::desktop_tun::active()
                    }
                };
                // On desktop the TUN can hold the traffic while the core is
                // gone; only keep it when the user asked for a kill switch.
                #[cfg(not(target_os = "android"))]
                if !blocked {
                    stop_desktop_tunnel_async();
                }
                set_network_text(ui, "", "");
                set_outbound_location(ui, None);
                #[cfg(not(target_os = "android"))]
                let _ = system_proxy::disable();
                // A failed proxy VpnService never held the slot: on Android the
                // usual "the TUN stays up as a blackhole" does not apply, so
                // hand the slot to the sinkhole explicitly.
                #[cfg(target_os = "android")]
                if (proxy_failure || native_failure || forwarder_failure || !crate::vpn_slot_busy())
                    && KILL_SWITCH.load(Ordering::SeqCst)
                    && !external_takeover
                {
                    crate::start_kill_switch();
                }
                // Android: for core failures the existing TUN stays up as a
                // blackhole so apps cannot fall back to the physical network.
                push_log(ui, logs, message.clone());
                let permanent = was_connected && error_is_permanent(&message);
                if permanent {
                    push_log(
                        ui,
                        logs,
                        "connection failed permanently; automatic reconnect disabled".to_string(),
                    );
                }
                if !permanent
                    && schedule_reconnect(
                        &ui,
                        store,
                        engine,
                        logs,
                        &message,
                        was_connected,
                        external_takeover,
                    )
                {
                    return;
                }
                // Terminal failure: no reconnect owns the core/VPN anymore.
                // Stop a retained Android TUN/tun2socks rather than leaving a
                // permanent blackhole/notification with a dead SOCKS backend.
                #[cfg(target_os = "android")]
                {
                    crate::stop_android_vpn();
                    if KILL_SWITCH.load(Ordering::SeqCst) && !external_takeover {
                        crate::start_kill_switch();
                    }
                }
                if was_connected && !permanent && RECONNECT.wants_connection() {
                    let max_attempts = store
                        .lock()
                        .map(|guard| guard.settings.reconnect_attempts)
                        .unwrap_or(config::DEFAULT_RECONNECT_ATTEMPTS);
                    push_log(
                        ui,
                        logs,
                        format!("reconnect failed after {max_attempts} attempts"),
                    );
                }
                RECONNECT.cancel();
                // A short, user-facing reason (VPN permission denied, slot
                // busy) is more useful than a generic "Core error"; long
                // engine diagnostics stay in the log.
                let short = !message.is_empty() && message.chars().count() <= 48;
                set_status(
                    &ui,
                    if short {
                        message.clone()
                    } else if blocked {
                        "Core error · traffic blocked".to_string()
                    } else {
                        "Core error".to_string()
                    },
                );
            }
        },
        EngineEvent::ProxyReady {
            socks_port,
            generation,
        } => {
            let current = session();
            if current != 0
                && generation == current
                && !NATIVE_TUNNEL_ACTIVE.load(Ordering::SeqCst)
                && PROXY_VERIFIED_SESSION.load(Ordering::SeqCst) == current
                && socks_port == VPN_SOCKS_PORT.load(Ordering::Relaxed)
            {
                mark_proxy_connected(ui, store, engine, logs, current);
            }
        }
        EngineEvent::ProxyError {
            message,
            generation,
        } => {
            let current = session();
            if current == 0 || generation != current {
                return;
            }
            proxy_vpn_failed();
            apply_event(
                ui,
                engine,
                logs,
                store,
                EngineEvent::State(EngineState::Error(message)),
            );
        }
        EngineEvent::ProxyForwarderFailed { generation } => {
            let current = session();
            if current == 0
                || generation != current
                || PROXY_VERIFIED_SESSION.load(Ordering::SeqCst) != current
                || matches!(
                    connection_phase(),
                    ConnectionPhase::Disconnected
                        | ConnectionPhase::Failed
                        | ConnectionPhase::Stopping
                        | ConnectionPhase::Disconnecting
                )
            {
                return;
            }
            PROXY_FORWARDER_FAILURE.store(true, Ordering::SeqCst);
            apply_event(
                ui,
                engine,
                logs,
                store,
                EngineEvent::State(EngineState::Error(
                    "Android traffic forwarder failed".to_string(),
                )),
            );
        }
        EngineEvent::NetworkAvailable(online) => {
            NETWORK_ONLINE.store(online, Ordering::SeqCst);
            if online {
                if RECONNECT.is_waiting() && RECONNECT.wants_connection() && !ui.get_connected() {
                    schedule_reconnect(&ui, store, engine, logs, "network restored", true, false);
                }
            } else if !ui.get_connected() && RECONNECT.defer_current_attempt() {
                show_waiting_for_network(ui, logs, "network lost");
            }
        }
        EngineEvent::Log { stream, line } => {
            let prefix = match stream {
                LogStream::Stdout => "[core] ",
                LogStream::Stderr => "[err ] ",
                LogStream::App => "[app ] ",
            };
            push_log(ui, logs, format!("{prefix}{line}"));
        }
        EngineEvent::Traffic {
            total_up,
            total_down,
            ..
        } => {
            set_traffic_totals(ui, total_up, total_down);
        }
        EngineEvent::TunnelInfo { local_address } => {
            ui.set_tunnel_ip(local_address.into());
        }
    }
}

fn redact_log_line(line: &str) -> String {
    let mut out = String::new();
    let mut rest = line;
    loop {
        let http = rest.find("http://");
        let https = rest.find("https://");
        let (position, _) = match (http, https) {
            (Some(left), Some(right)) if left < right => (left, "http"),
            (_, Some(right)) => (right, "https"),
            (Some(left), None) => (left, "http"),
            (None, None) => {
                out.push_str(rest);
                break;
            }
        };
        out.push_str(&rest[..position]);
        let candidate = &rest[position..];
        let end = candidate
            .find(|character: char| {
                character.is_whitespace() || matches!(character, ')' | ']' | '}' | '>' | '"' | '\'')
            })
            .unwrap_or(candidate.len());
        let raw = &candidate[..end];
        if let Ok(url) = url::Url::parse(raw) {
            if let Some(host) = url.host_str() {
                out.push_str(url.scheme());
                out.push_str("://");
                out.push_str(host);
                if let Some(port) = url.port() {
                    out.push(':');
                    out.push_str(&port.to_string());
                }
                out.push_str("/…");
            } else {
                out.push_str("<redacted-url>");
            }
        } else {
            out.push_str("<redacted-url>");
        }
        rest = &candidate[end..];
    }
    out
}

fn redacted_log_text(logs: &LogBuffer) -> String {
    let mut state = logs.lock().unwrap();
    state.ensure_redacted();
    state.redacted.join("\n")
}

fn session_minutes() -> u64 {
    let started = SESSION_START.get_or_init(Instant::now);
    started.elapsed().as_secs().div_ceil(60).max(1)
}

fn open_warning(
    ui: &AppWindow,
    action: PendingWarning,
    title: &str,
    body: String,
    confirm_label: &str,
) {
    open_warning_with(ui, action, title, body, confirm_label, true);
}

fn open_warning_with(
    ui: &AppWindow,
    action: PendingWarning,
    title: &str,
    body: String,
    confirm_label: &str,
    allow_dont_show: bool,
) {
    *WARNING_ACTION.lock().unwrap() = Some(action);
    ui.set_warn_title(crate::i18n::tr(title).into());
    ui.set_warn_body(crate::i18n::tr(&body).into());
    ui.set_warn_confirm_label(crate::i18n::tr(confirm_label).into());
    ui.set_warn_dont_show(false);
    ui.set_warn_allow_dont_show(allow_dont_show);
    ui.set_warn_open(true);
}

fn log_backup_event(line: &str) {
    #[cfg(target_os = "android")]
    crate::logcat(line);
    #[cfg(not(target_os = "android"))]
    let _ = line;
}

fn request_backup_import(
    ui: &AppWindow,
    store: &Arc<Mutex<Store>>,
    pings: &PingState,
    logs: &LogBuffer,
    text: String,
) {
    log_backup_event(&format!("backup import: received {} bytes", text.len()));
    let mut imported = match crate::backup::parse(&text) {
        Ok(store) => {
            log_backup_event(&format!(
                "backup import: parsed {} profiles, {} subscriptions",
                store.profiles.len(),
                store.subscriptions.len()
            ));
            store
        }
        Err(error) => {
            log_backup_event(&format!("backup import: parse failed: {error}"));
            push_log(ui, logs, format!("backup import: {error}"));
            set_status(&ui, "Invalid backup");
            show_toast(ui, "Invalid backup".to_string(), 3);
            return;
        }
    };
    if ui.get_connected() {
        log_backup_event("backup import: blocked while connected");
        push_log(ui, logs, "disconnect before importing a backup".to_string());
        set_status(&ui, "Disconnect first");
        show_toast(ui, "Disconnect first".to_string(), 3);
        return;
    }
    if let Ok(current) = store.lock() {
        crate::backup::keep_device_local(&mut imported, &current);
    }
    let _ = pings;
    log_backup_event("backup import: opening confirmation");
    open_warning_with(
        ui,
        PendingWarning::BackupImport(imported),
        "Import backup?",
        "This replaces all profiles, subscriptions and preferences in Bamdad. Export the current state first if you need it.".to_string(),
        "Import backup",
        false,
    );
}

fn apply_backup(
    ui: &AppWindow,
    store: &Arc<Mutex<Store>>,
    pings: &PingState,
    logs: &LogBuffer,
    imported: Store,
) {
    log_backup_event(&format!(
        "backup import: confirming {} profiles",
        imported.profiles.len()
    ));
    if ui.get_connected() {
        log_backup_event("backup import: blocked while connected at confirm");
        push_log(ui, logs, "disconnect before importing a backup".to_string());
        set_status(&ui, "Disconnect first");
        show_toast(ui, "Disconnect first".to_string(), 3);
        return;
    }
    let (theme, accent, language, compact) = {
        let mut guard = store.lock().unwrap();
        *guard = imported;
        crate::persist::save(&guard);
        let settings = &guard.settings;
        (
            settings.theme.clone(),
            settings.accent.clone(),
            settings.language.clone(),
            settings.compact_layout,
        )
    };
    crate::i18n::apply_preference(ui, &language);
    seed(ui, store, pings);
    let text_scale = store.lock().unwrap().settings.text_scale.clone();
    apply_font_scale(ui, &text_scale);
    apply_theme(ui, &theme, &accent);
    ui.set_theme_mode(theme.into());
    ui.set_accent_mode(accent.into());
    ui.set_language(crate::i18n::normalize_preference(&language).into());
    ui.set_compact_layout(compact);
    ui.set_settings_scroll_y(0.0);
    set_status(&ui, "Backup imported");
    push_log(ui, logs, "backup imported".to_string());
    log_backup_event("backup import: applied and queued save");
}

/// Opt-in local diagnostics: versions, boolean state, and the redacted log.
/// It never includes profile addresses, credentials, subscription URLs, or raw
/// configs, and it is only written when the user asks for it.
fn diagnostics_text(ui: &AppWindow, store: &Arc<Mutex<Store>>, logs: &LogBuffer) -> String {
    let guard = store.lock().unwrap();
    let mut out = String::new();
    out.push_str("Bamdad diagnostics\n");
    out.push_str("==================\n\n");
    out.push_str(&format!("version: {}\n", env!("CARGO_PKG_VERSION")));
    out.push_str(&format!(
        "platform: {} {}\n",
        std::env::consts::OS,
        std::env::consts::ARCH
    ));
    out.push_str(&format!("status: {}\n", ui.get_status_text().as_str()));
    out.push_str(&format!(
        "connected: {}\nbusy: {}\n",
        ui.get_connected(),
        ui.get_busy()
    ));
    out.push_str(&format!("profiles: {}\n", guard.profiles.len()));
    if let Some(profile) = guard.selected_profile() {
        out.push_str(&format!("selected core: {:?}\n", profile.core));
        out.push_str(&format!("selected protocol: {}\n", profile.protocol));
    } else {
        out.push_str("selected: none\n");
    }
    out.push_str(&format!(
        "window frame: {}\n",
        if guard.settings.custom_csd {
            "custom"
        } else {
            "system"
        }
    ));
    out.push_str(&format!(
        "device: {} {} · {}\nsubscription UA: {}\nrenderer: {}\nwindow: {}x{}\n",
        bamdad_core::device::os_name(),
        bamdad_core::device::os_version(),
        bamdad_core::device::model(),
        config::subscription_user_agent(&guard.settings),
        std::env::var("SLINT_BACKEND").unwrap_or_else(|_| "default".to_string()),
        ui.window().size().width,
        ui.window().size().height
    ));
    out.push_str(&format!(
        "system proxy: {}\ntunnel mode: {}\nkill switch: {}\nallow LAN: {}\n",
        guard.settings.system_proxy,
        guard.settings.tunnel_mode,
        guard.settings.kill_switch,
        guard.settings.allow_lan
    ));
    out.push_str(&format!(
        "acceleration: {}\n",
        bamdad_core::capabilities::detect().summary()
    ));
    out.push_str(&format!(
        "custom DNS: {}\nbypass CIDRs: {}\ntunnel routes: {}\nsplit mode: {}\n",
        guard.settings.custom_dns,
        guard.settings.bypass_cidrs,
        guard.settings.tunnel_routes,
        guard.settings.split_mode
    ));
    out.push_str(&format!(
        "bypass countries: {}\n",
        guard.settings.bypass_countries.join(", ")
    ));
    out.push_str("\ncores\n");
    for (name, version) in [
        ("xray", ui.get_xray_version()),
        ("sing-box", ui.get_singbox_version()),
        ("wireguard", ui.get_wireguard_version()),
        ("openvpn", ui.get_openvpn_version()),
    ] {
        out.push_str(&format!("{name}: {}\n", version.as_str()));
    }
    if let Ok(machine) = connection_machine().lock() {
        out.push_str(&format!(
            "connection phase: {}\nconnection session: {}\n",
            machine.phase().as_str(),
            machine.session()
        ));
        let history = machine.history_text();
        if !history.is_empty() {
            out.push_str("\nconnection transitions\n");
            for line in history.lines() {
                out.push_str(&redact_log_line(line));
                out.push('\n');
            }
        }
    }
    out.push_str("\nlogs (redacted)\n");
    out.push_str(&redacted_log_text(logs));
    out.push('\n');
    // The in-memory view is empty after a process kill/restart. The
    // persistent tail covers that gap on every platform.
    if let Ok(text) = std::fs::read_to_string(bamdad_core::paths::data_dir().join("bamdad.log")) {
        let lines: Vec<String> = text.lines().map(redact_log_line).collect();
        if !lines.is_empty() {
            out.push_str("\npersistent log tail (redacted)\n");
            let start = lines.len().saturating_sub(200);
            out.push_str(&lines[start..].join("\n"));
            out.push('\n');
        }
    }
    if let Ok(crash) = std::fs::read_to_string(bamdad_core::paths::data_dir().join("crash.log")) {
        if !crash.trim().is_empty() {
            out.push_str("\nrecent crashes and exits (redacted)\n");
            let lines: Vec<String> = crash.lines().map(redact_log_line).collect();
            // Show both ends: a Rust panic starts with the panic message and
            // its backtrace, while a Java/native exit recorded by Android is
            // appended later. Truncating only the tail hid the actual cause
            // behind repeated diagnostics.
            if lines.len() <= 160 {
                out.push_str(&lines.join("\n"));
            } else {
                out.push_str(&lines[..80].join("\n"));
                out.push_str("\n… crash log truncated …\n");
                out.push_str(&lines[lines.len() - 80..].join("\n"));
            }
            out.push('\n');
        }
    }
    out
}

fn save_diagnostics_file(ui: &AppWindow, logs: &LogBuffer, text: &str) {
    #[cfg(not(target_os = "android"))]
    {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|duration| duration.as_secs())
            .unwrap_or(0);
        let Some(path) = rfd::FileDialog::new()
            .add_filter("Bamdad diagnostics", &["txt"])
            .set_file_name(format!("bamdad-diagnostics-{stamp}.txt"))
            .save_file()
        else {
            push_log(ui, logs, "diagnostics export cancelled".to_string());
            return;
        };
        match std::fs::write(&path, text) {
            Ok(()) => push_log(ui, logs, format!("diagnostics saved to {}", path.display())),
            Err(error) => {
                push_log(ui, logs, format!("diagnostics export failed: {error}"));
                set_status(&ui, "Diagnostics failed");
            }
        }
    }
    #[cfg(target_os = "android")]
    {
        let _ = (ui, logs);
        crate::share_logs(text);
    }
}

fn save_backup_file(ui: &AppWindow, logs: &LogBuffer, json: &str) {
    #[cfg(not(target_os = "android"))]
    {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|duration| duration.as_secs())
            .unwrap_or(0);
        let Some(path) = rfd::FileDialog::new()
            .add_filter("Bamdad backup", &["json"])
            .set_file_name(format!("bamdad-backup-{stamp}.json"))
            .save_file()
        else {
            push_log(ui, logs, "backup export cancelled".to_string());
            return;
        };
        match std::fs::write(&path, json) {
            Ok(()) => push_log(ui, logs, format!("backup saved to {}", path.display())),
            Err(error) => {
                push_log(ui, logs, format!("backup export failed: {error}"));
                set_status(&ui, "Backup failed");
            }
        }
    }
    #[cfg(target_os = "android")]
    {
        let _ = (ui, logs);
        crate::export_backup(json);
    }
}

fn pick_backup_file() {
    #[cfg(not(target_os = "android"))]
    {
        let Some(path) = rfd::FileDialog::new()
            .add_filter("Bamdad backup", &["json"])
            .pick_file()
        else {
            return;
        };
        match std::fs::read_to_string(&path) {
            Ok(text) => import_backup_text(text),
            Err(error) => {
                if let Some(ui) = IMPORT_CONTEXT
                    .lock()
                    .ok()
                    .and_then(|guard| guard.as_ref().and_then(|context| context.ui.upgrade()))
                {
                    let logs = IMPORT_CONTEXT
                        .lock()
                        .ok()
                        .and_then(|guard| guard.as_ref().map(|context| context.logs.clone()));
                    if let Some(logs) = logs {
                        push_log(&ui, &logs, format!("backup read failed: {error}"));
                    }
                }
            }
        }
    }
    #[cfg(target_os = "android")]
    crate::open_backup_file();
}

fn queue_pending_backup_import(text: String) {
    if let Ok(mut pending) = PENDING_BACKUP_IMPORT.lock() {
        *pending = Some(text);
    }
}

fn take_pending_backup_import() -> Option<String> {
    PENDING_BACKUP_IMPORT
        .lock()
        .ok()
        .and_then(|mut pending| pending.take())
}

pub(crate) fn import_backup_text(text: String) {
    let Some(context) = IMPORT_CONTEXT.lock().ok().and_then(|slot| {
        slot.as_ref().map(|context| ImportContext {
            ui: context.ui.clone(),
            store: context.store.clone(),
            pings: context.pings.clone(),
            logs: context.logs.clone(),
        })
    }) else {
        log_backup_event("backup import: queued; UI import context is not ready");
        queue_pending_backup_import(text);
        return;
    };
    // Android calls this from the Java main thread while Slint's UI lives on
    // its own event-loop thread. Upgrading the UI weak directly here fails
    // there (and used to drop the import silently), so always dispatch through
    // the Slint event loop just like QR/native-config results do.
    let slot = Arc::new(Mutex::new(Some(text)));
    let slot_for_ui = slot.clone();
    let result = slint::invoke_from_event_loop(move || {
        let text = slot_for_ui
            .lock()
            .ok()
            .and_then(|mut slot| slot.take());
        let Some(text) = text else { return };
        let Some(ui) = context.ui.upgrade() else {
            log_backup_event("backup import: queued; UI is gone");
            queue_pending_backup_import(text);
            return;
        };
        request_backup_import(&ui, &context.store, &context.pings, &context.logs, text);
    });
    if result.is_err() {
        log_backup_event("backup import: queued; Slint event loop is not ready");
        if let Some(text) = slot.lock().ok().and_then(|mut slot| slot.take()) {
            queue_pending_backup_import(text);
        }
    }
}

pub(crate) fn backup_import_read_failed(error: String) {
    log_backup_event(&format!("backup import: {error}"));
    let Some(context) = IMPORT_CONTEXT.lock().ok().and_then(|slot| {
        slot.as_ref().map(|context| ImportContext {
            ui: context.ui.clone(),
            store: context.store.clone(),
            pings: context.pings.clone(),
            logs: context.logs.clone(),
        })
    }) else {
        return;
    };
    let _ = slint::invoke_from_event_loop(move || {
        let Some(ui) = context.ui.upgrade() else { return };
        push_log(&ui, &context.logs, format!("backup import: {error}"));
        set_status(&ui, "Invalid backup");
        show_toast(&ui, "Invalid backup".to_string(), 3);
    });
}

fn share_raw_logs(ui: &AppWindow, logs: &LogBuffer) {
    let text = logs.lock().unwrap().join("\n");
    crate::share_logs(&text);
    push_log(ui, logs, "raw logs ready to share".to_string());
}

fn logs_view_visible(ui: &AppWindow) -> bool {
    ui.get_logs_visible()
}

fn publish_logs(ui: &AppWindow, logs: &LogBuffer) {
    // The Logs page is only one of six pages. Publishing up to 600 rows every
    // 200 ms while the user is looking at Profiles caused connection-time jank
    // on Android. Keep hidden updates in the buffer, cache redaction per line,
    // and skip rebuilding the Slint model when nothing changed.
    if !logs_view_visible(ui) {
        return;
    }
    let mut state = logs.lock().unwrap();
    if state.revision == state.published_revision
        && state.redacted.len() == state.lines.len()
    {
        return;
    }
    let items = state.redacted_items();
    state.published_revision = state.revision;
    drop(state);
    ui.set_logs(ModelRc::new(VecModel::from(items)));
}

/// Publish the log model at a bounded rate. Rebuilding a large model on every
/// single line makes the settings ScrollView jump while the user scrolls it.
/// A process kill loses the in-memory log buffer on every platform. Keep a
/// bounded file copy so the next diagnostics export can show what happened
/// before a crash or system kill.
fn persistent_log(line: &str) {
    use std::sync::{mpsc, OnceLock};

    static SINK: OnceLock<mpsc::Sender<String>> = OnceLock::new();
    let tx = SINK.get_or_init(|| {
        let path = paths::data_dir().join("bamdad.log");
        let (tx, rx) = mpsc::channel::<String>();
        std::thread::spawn(move || {
            use std::io::Write;
            const LIMIT: u64 = 512 * 1024;
            while let Ok(line) = rx.recv() {
                let too_large = std::fs::metadata(&path)
                    .map(|meta| meta.len() > LIMIT)
                    .unwrap_or(false);
                if too_large {
                    if let Ok(text) = std::fs::read_to_string(&path) {
                        let half = text.len() / 2;
                        let keep_from = text
                            .char_indices()
                            .map(|(index, _)| index)
                            .find(|index| *index >= half)
                            .unwrap_or(text.len());
                        let _ = std::fs::write(&path, &text[keep_from..]);
                    }
                }
                if let Ok(mut file) = std::fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(&path)
                {
                    let _ = writeln!(file, "{line}");
                }
            }
        });
        tx
    });
    let _ = tx.send(line.to_string());
}

/// Bounds Kotlin/JNI log traffic per second. OpenVPN emits certificate dumps
/// and reconnect diagnostics from its own thread; forwarding every line
/// synchronously into the Slint event loop can freeze the UI during a churn.
/// Returns the lines that should still be emitted, including a single
/// suppression summary when a new window opens.
pub(crate) fn throttle_native_log(line: String) -> Vec<String> {
    let now = Instant::now();
    let mut guard = NATIVE_LOG_WINDOW.lock().unwrap();
    let window = guard.get_or_insert_with(|| NativeLogWindow {
        started: now,
        forwarded: 0,
        suppressed: 0,
    });
    let mut out = Vec::new();
    if now.duration_since(window.started) >= Duration::from_secs(1) {
        if window.suppressed > 0 {
            out.push(format!("{} log lines suppressed", window.suppressed));
            window.suppressed = 0;
        }
        window.started = now;
        window.forwarded = 0;
    }
    let event = line.contains(": event ");
    if event || window.forwarded < NATIVE_LOG_LIMIT {
        let line = if line.len() > 4000 {
            let mut end = 4000;
            while end > 0 && !line.is_char_boundary(end) {
                end -= 1;
            }
            format!("{}…", &line[..end])
        } else {
            line
        };
        out.push(line);
        if !event {
            window.forwarded += 1;
        }
    } else {
        window.suppressed = window.suppressed.saturating_add(1);
    }
    out
}

fn push_log(ui: &AppWindow, logs: &LogBuffer, line: impl Into<String>) {
    // Wall-clock local time makes copied logs useful for correlating with a
    // provider's server-side events. The session date is not repeated.
    let stamp = chrono::Local::now().format("%H:%M:%S");
    let line = format!("[{stamp}] {}", line.into());
    persistent_log(&line);
    // Caged runs cannot scroll the log view, so mirror every line to a file
    // when the preview flag is set.
    static PREVIEW_LOG: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    if *PREVIEW_LOG.get_or_init(|| std::env::var("BAMDAD_PREVIEW_LOG_FILE").is_ok()) {
        if let Ok(mut file) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(paths::data_dir().join("preview.log"))
        {
            use std::io::Write;
            let _ = writeln!(file, "{line}");
        }
    }
    logs.lock().unwrap().push_line(line);

    // Nothing to publish while the logs surface is hidden. Opening the Logs
    // page/dialog syncs the whole buffer once, so skipping the throttle timer
    // and event-loop wakeups here avoids background threads during normal use.
    if !logs_view_visible(ui) {
        return;
    }

    let now = Instant::now();
    let due = {
        let mut last = LOG_LAST_PUBLISH.lock().unwrap();
        let due = last.is_none_or(|at| now.duration_since(at) >= Duration::from_millis(250));
        if due {
            *last = Some(now);
        }
        due
    };
    if due {
        publish_logs(ui, logs);
        return;
    }

    if LOG_FLUSH_PENDING.swap(true, Ordering::SeqCst) {
        return;
    }
    let weak = ui.as_weak();
    let logs = logs.clone();
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(270));
        LOG_FLUSH_PENDING.store(false, Ordering::SeqCst);
        let _ = slint::invoke_from_event_loop(move || {
            if let Some(ui) = weak.upgrade() {
                publish_logs(&ui, &logs);
            }
        });
    });
}

fn prefetch_dns(store: &Arc<Mutex<Store>>, runtime: &tokio::runtime::Handle) {
    let endpoints: Vec<(String, u16)> = {
        let guard = store.lock().unwrap();
        guard
            .profiles
            .iter()
            .filter(|profile| {
                !profile.address.is_empty()
                    && profile.address != "local"
                    && profile.port != 0
                    && !profile.protocol.eq_ignore_ascii_case("direct")
            })
            .map(|profile| (profile.address.clone(), profile.port))
            .collect()
    };
    for (host, port) in endpoints {
        runtime.spawn(async move {
            probe::prefetch_dns(&host, port).await;
        });
    }
}

fn set_traffic_totals(ui: &AppWindow, up: u64, down: u64) {
    ui.set_total_down_text(format_bytes(down).into());
    ui.set_total_up_text(format_bytes(up).into());
    let reset = up == 0 && down == 0;
    let build_paths = reset || ui.get_spark_visible();
    if let Some((down_path, up_path, down_fill, up_fill)) =
        traffic_sparklines(up, down, build_paths)
    {
        ui.set_sparkline_down_path(down_path.into());
        ui.set_sparkline_up_path(up_path.into());
        ui.set_sparkline_down_fill(down_fill.into());
        ui.set_sparkline_up_fill(up_fill.into());
    }
}

/// Redraw the traffic graph with a sub-sample scroll offset. The 1 s traffic
/// events append a sample; this runs at 20 fps so the newest point enters from
/// the right and the line moves left instead of jumping one slot per update.
fn spark_anim_state() -> &'static SparkAnimState {
    SPARK_ANIM_STATE.get_or_init(|| SparkAnimState {
        inner: Mutex::new(SparkAnimInner {
            weak: None,
            visible: false,
            active: false,
        }),
        wake: std::sync::Condvar::new(),
    })
}

fn set_spark_animation_visible(visible: bool) {
    let state = spark_anim_state();
    if let Ok(mut inner) = state.inner.lock() {
        inner.visible = visible;
    }
    state.wake.notify_all();
}

fn animate_sparklines(ui: &AppWindow) {
    if !ui.get_spark_visible() {
        return;
    }
    let guard = TRAFFIC_HISTORY.lock().unwrap();
    let Some(history) = guard.as_ref() else {
        return;
    };
    if history.down_samples.is_empty() && history.up_samples.is_empty() {
        return;
    }
    let elapsed = history
        .last_append
        .map(|last| last.elapsed().as_secs_f64())
        .unwrap_or(0.0);
    let interval = history.interval.max(0.2);
    let phase = (elapsed / interval).clamp(0.0, 1.0);
    let shift = phase * 300.0 / 89.0;
    let max = history.max.max(1.0);
    let (down_path, down_fill) = sparkline_paths(&history.down_samples, max, 90, shift);
    let (up_path, up_fill) = sparkline_paths(&history.up_samples, max, 90, shift);
    ui.set_sparkline_down_path(down_path.into());
    ui.set_sparkline_up_path(up_path.into());
    ui.set_sparkline_down_fill(down_fill.into());
    ui.set_sparkline_up_fill(up_fill.into());
}

fn run_spark_animation() {
    let state = spark_anim_state();
    loop {
        let weak = {
            let mut inner = match state.inner.lock() {
                Ok(guard) => guard,
                Err(_) => return,
            };
            while (!inner.active || !inner.visible) || inner.weak.is_none() {
                inner = match state.wake.wait(inner) {
                    Ok(guard) => guard,
                    Err(_) => return,
                };
            }
            match inner.weak.clone() {
                Some(weak) => weak,
                None => continue,
            }
        };
        // 10 fps is enough for the one-second sub-sample scroll. The animation
        // thread sleeps on the condition variable while no Inspector sparkline
        // is visible, so phone Profiles and Settings pages do no event-loop
        // work at all.
        std::thread::sleep(Duration::from_millis(100));
        {
            let Ok(inner) = state.inner.lock() else {
                return;
            };
            if !inner.active || !inner.visible {
                continue;
            }
        }
        let _ = slint::invoke_from_event_loop(move || {
            let Some(ui) = weak.upgrade() else {
                return;
            };
            if ui.get_connected() && ui.get_spark_visible() {
                animate_sparklines(&ui);
            }
        });
    }
}

fn start_spark_animation(weak: Weak<AppWindow>) {
    let state = spark_anim_state();
    if let Ok(mut inner) = state.inner.lock() {
        inner.weak = Some(weak);
        inner.active = true;
    }
    if !SPARK_ANIM_THREAD.swap(true, Ordering::SeqCst) {
        std::thread::spawn(run_spark_animation);
    }
    state.wake.notify_all();
}

fn stop_spark_animation() {
    let state = spark_anim_state();
    if let Ok(mut inner) = state.inner.lock() {
        inner.active = false;
        inner.visible = false;
        inner.weak = None;
    }
    state.wake.notify_all();
}

/// Compute the stroke and fill paths from one sample scan so the animation
/// does not duplicate point projection for every frame.
fn sparkline_paths(
    samples: &VecDeque<f64>,
    max: f64,
    capacity: usize,
    shift: f64,
) -> (String, String) {
    if samples.is_empty() {
        return ("M 0 20 L 300 20".to_string(), String::new());
    }
    let count = samples.len();
    let capacity = capacity.max(count).max(2);
    let points: Vec<(f64, f64)> = samples
        .iter()
        .enumerate()
        .map(|(index, sample)| {
            let x = (index + capacity - count) as f64 / (capacity - 1) as f64 * 300.0 - shift;
            let y = 38.0 - (sample / max).sqrt() * 32.0;
            (x, y)
        })
        .collect();
    let stroke = if points.len() == 1 {
        format!("M {:.1} {:.1}", points[0].0, points[0].1)
    } else {
        let mut path = format!("M {:.1} {:.1}", points[0].0, points[0].1);
        for index in 1..points.len() - 1 {
            let (x, y) = points[index];
            let (next_x, next_y) = points[index + 1];
            let mid_x = (x + next_x) / 2.0;
            let mid_y = (y + next_y) / 2.0;
            path.push_str(&format!(" Q {x:.1} {y:.1} {mid_x:.1} {mid_y:.1}"));
        }
        let last = points[points.len() - 1];
        path.push_str(&format!(" L {:.1} {:.1}", last.0, last.1));
        path
    };
    let first = points[0];
    let last = points[points.len() - 1];
    let mut fill = format!("M {:.1} 40 L {:.1} {:.1}", first.0, first.0, first.1);
    for point in points.iter().skip(1) {
        fill.push_str(&format!(" L {:.1} {:.1}", point.0, point.1));
    }
    fill.push_str(&format!(" L {:.1} 40 Z", last.0));
    (stroke, fill)
}

/// Keep short upload/download rate histories and turn them into two 300x40
/// paths on a shared scale.
fn traffic_sparklines(
    up: u64,
    down: u64,
    build_paths: bool,
) -> Option<(String, String, String, String)> {
    let mut guard = TRAFFIC_HISTORY.lock().unwrap();
    if up == 0 && down == 0 {
        *guard = None;
        return Some((
            "M 0 20 L 300 20".to_string(),
            "M 0 20 L 300 20".to_string(),
            String::new(),
            String::new(),
        ));
    }
    let now = Instant::now();
    let history = guard.get_or_insert_with(TrafficHistory::default);
    if history.down > down || history.up > up {
        history.down_samples.clear();
        history.up_samples.clear();
    }
    if let Some(last) = history.last {
        let elapsed = now.duration_since(last).as_secs_f64();
        if elapsed >= 0.2 {
            history
                .down_samples
                .push_back(down.saturating_sub(history.down) as f64 / elapsed);
            history
                .up_samples
                .push_back(up.saturating_sub(history.up) as f64 / elapsed);
            if let Some(previous) = history.last_append {
                let gap = now.duration_since(previous).as_secs_f64();
                if gap > 0.05 {
                    history.interval = if history.interval > 0.0 {
                        history.interval * 0.7 + gap * 0.3
                    } else {
                        gap
                    };
                }
            }
            history.last_append = Some(now);
            while history.down_samples.len() > 90 {
                history.down_samples.pop_front();
            }
            while history.up_samples.len() > 90 {
                history.up_samples.pop_front();
            }
        }
    }
    history.last = Some(now);
    history.down = down;
    history.up = up;
    let max = history
        .down_samples
        .iter()
        .chain(history.up_samples.iter())
        .copied()
        .fold(0.0_f64, f64::max)
        .max(1.0);
    history.max = max;
    if !build_paths {
        return None;
    }
    let (down_path, down_fill) = sparkline_paths(&history.down_samples, max, 90, 0.0);
    let (up_path, up_fill) = sparkline_paths(&history.up_samples, max, 90, 0.0);
    Some((down_path, up_path, down_fill, up_fill))
}

pub(crate) fn format_bytes(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{} {}", bytes, UNITS[unit])
    } else {
        format!("{value:.1} {}", UNITS[unit])
    }
}

#[cfg(test)]
mod tests {
    use super::{
        display_name, error_is_permanent, group_model, inline_openvpn_auth_refs, mask_ipv4,
        mask_ipv6, openvpn_needs_auth, openvpn_uses_tap, reconnect_delay, should_ignore_toggle,
        should_schedule_reconnect,
    };
    use bamdad_core::config::{self, Store};
    use bamdad_core::CoreKind;
    use base64::Engine as _;
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use slint::Model;

    #[test]
    fn profile_endpoints_are_bypassed_for_probes() {
        let mut ipv4 = config::default_profile();
        ipv4.address = "203.0.113.9".into();
        ipv4.port = 51820;
        let mut ipv6 = ipv4.clone();
        ipv6.address = "2001:db8::7".into();
        let mut duplicate = ipv4.clone();
        duplicate.id = "dup".into();
        let bypass = super::profile_endpoint_bypasses(
            &[ipv4, ipv6, duplicate],
            std::time::Duration::from_millis(100),
        );
        assert_eq!(
            bypass,
            vec!["2001:db8::7/128".to_string(), "203.0.113.9/32".to_string()]
        );
    }

    #[test]
    fn country_flags_become_atlas_name_parts() {
        let parts = super::flag_name_parts("🇩🇪 Germany 🇮🇷 تهران");
        assert!(parts[0].is_flag);
        assert_eq!(parts[0].flag_code.as_str(), "DE");
        assert!(parts[0].flag_x >= 0);
        assert!(!parts[1].is_flag);
        assert!(parts[1].text.contains("Germany"));
        assert!(parts
            .iter()
            .any(|part| part.is_flag && part.flag_code == "IR"));
        assert!(!super::split_name_lines(super::flag_name_parts("🇸🇪 Sweden"), 22).is_empty());
    }

    #[test]
    fn names_select_the_bundled_font_family() {
        assert_eq!(super::name_font_family("🇩🇪 Germany"), "");
        assert_eq!(super::name_font_family("🇩🇪 𝔾𝔼ℝ𝕄𝔸ℕ𝕐 𝗧𝘂𝗻"), "Noto Sans Math");
        assert_eq!(super::name_font_family("🇮🇷 تهران | سرور"), "Vazirmatn");
        // Arabic takes priority when a name also contains mathematical letters
        // so the Arabic run is shaped by Vazirmatn; math characters then use
        // the bundled math fallback.
        assert_eq!(super::name_font_family("𝔾𝔼ℝ𝕄𝔸ℕ𝕐 تهران"), "Vazirmatn");
    }

    #[test]
    fn keeps_math_alphanumerics_and_superscripts() {
        assert_eq!(display_name("🇫🇮 | 𝔽𝕀ℕ𝕃𝔸ℕ𝔻²"), "🇫🇮 | 𝔽𝕀ℕ𝕃𝔸ℕ𝔻²");
        assert_eq!(display_name("🇹🇷 | TR > 𝗧𝘂𝗻 [1]"), "🇹🇷 | TR > 𝗧𝘂𝗻 [1]");
        // Letterlike symbols and fullwidth forms still normalize for fonts
        // that lack those presentation forms.
        assert_eq!(display_name("ℂ Ａ"), "ℂ A");
    }

    #[test]
    fn applies_custom_group_order() {
        let mut first = config::default_profile();
        first.id = "first".to_string();
        first.name = "First".to_string();
        let mut second = config::default_profile();
        second.id = "second".to_string();
        second.name = "Second".to_string();
        let mut store = Store {
            profiles: vec![first, second],
            ..Default::default()
        };
        store
            .group_order
            .insert("default".to_string(), vec!["second".into(), "first".into()]);
        let pings = Arc::new(Mutex::new(HashMap::new()));
        let groups = group_model(&store, &pings);
        let nodes = groups.model.row_data(0).unwrap().nodes;
        assert_eq!(nodes.row_data(0).unwrap().id.as_str(), "second");
        assert_eq!(nodes.row_data(1).unwrap().id.as_str(), "first");
    }

    #[test]
    fn targeted_row_update_changes_one_cell() {
        let mut store = Store::default();
        let mut first = config::default_profile();
        first.id = "first".into();
        first.name = "First".into();
        let mut second = config::default_profile();
        second.id = "second".into();
        second.name = "Second".into();
        second.group_id = Some("sub".into());
        second.group_name = Some("Subscription".into());
        store.profiles = vec![first, second];
        super::GROUP_STATE.with(|state| {
            state.borrow_mut().insert("sub".to_string(), true);
        });

        let pings: super::PingState = Arc::new(Mutex::new(HashMap::from([
            ("first".to_string(), ("120 ms".to_string(), 2)),
            ("second".to_string(), ("130 ms".to_string(), 2)),
        ])));
        let model = group_model(&store, &pings);
        let nodes = model.model.row_data(1).unwrap().nodes;

        pings
            .lock()
            .unwrap()
            .insert("second".into(), ("42 ms".to_string(), 2));
        let profile = store.profile_by_id("second").unwrap();
        let row = super::node_row(profile, &pings.lock().unwrap(), None);
        // The cached row model and the published group share one VecModel.
        model.rows[1].set_row_data(0, row);

        assert_eq!(nodes.row_data(0).unwrap().ping.as_str(), "42 ms");
        assert_eq!(model.model.row_data(0).unwrap().nodes.row_count(), 1);
    }

    #[test]
    fn group_header_understands_approximate_latency() {
        let mut profile = config::default_profile();
        profile.id = "a".into();
        let nodes = vec![&profile];
        let pings = HashMap::from([("a".to_string(), ("≈ 150 ms".to_string(), 2))]);
        assert_eq!(super::group_ping(&nodes, &pings), ("150 ms".to_string(), 2));
    }

    #[test]
    fn model_build_and_store_clone_cost() {
        // Rough cost of the operations that run on the UI thread when a ping
        // result arrives. Printed with --nocapture; no timing assertion so it
        // cannot flake on a loaded runner.
        let mut store = Store::default();
        // Roughly the size of a real link-derived Xray outbound (~1.5 KB).
        let filler: String = "x".repeat(1_200);
        let config = serde_json::json!({
            "outbounds": [{
                "protocol": "vless",
                "settings": { "vnext": [{
                    "address": "example.com",
                    "port": 443,
                    "users": [{ "id": "00000000-0000-0000-0000-000000000000", "encryption": "none" }]
                }] },
                "streamSettings": {
                    "network": "xhttp",
                    "security": "tls",
                    "tlsSettings": { "serverName": "example.com", "alpn": ["h2", "http/1.1"] },
                    "xhttpSettings": { "path": "/a-fairly-long-path", "host": "example.com", "extra": filler }
                }
            }]
        });
        for index in 0..300 {
            store.profiles.push(config::Profile {
                id: format!("p{index}"),
                name: format!("🇩🇪 Node {index} · a reasonably long profile name"),
                core: CoreKind::Xray,
                transport: bamdad_core::Transport::Proxy,
                protocol: "vless".into(),
                address: "example.com".into(),
                port: 443,
                config: config.clone(),
                raw_config: None,
                source: None,
                group_id: Some("sub".into()),
                group_name: Some("Subscription".into()),
                group_url: None,
                auth_user: None,
                auth_pass: None,
                name_customized: false,
                subscription_state: None,
                config_customized: false,
            });
        }
        let pings: super::PingState = Arc::new(Mutex::new(
            (0..300)
                .map(|index| (format!("p{index}"), ("120 ms".to_string(), 2)))
                .collect::<HashMap<_, _>>(),
        ));

        let rounds = 10u32;
        let start = std::time::Instant::now();
        for _ in 0..rounds {
            let model = group_model(&store, &pings);
            assert_eq!(model.model.row_count(), 2);
        }
        eprintln!("group_model(300): {:?}", start.elapsed() / rounds);

        let start = std::time::Instant::now();
        for _ in 0..rounds {
            let _ = store.clone();
        }
        eprintln!("store.clone(300): {:?}", start.elapsed() / rounds);
    }

    fn manual_draft(protocol: &str) -> crate::ManualDraft {
        crate::ManualDraft {
            protocol: protocol.into(),
            name: "".into(),
            address: "".into(),
            port: "443".into(),
            secret: "".into(),
            method: "aes-256-gcm".into(),
            security: "tls".into(),
            sni: "".into(),
            fingerprint: "chrome".into(),
            alpn: "".into(),
            flow: "".into(),
            network: "tcp".into(),
            host: "".into(),
            path: "".into(),
            header_type: "none".into(),
            xhttp_mode: "auto".into(),
            reality_public_key: "".into(),
            reality_short_id: "".into(),
            spider_x: "".into(),
            allow_insecure: false,
            grpc_multi: false,
            ws_early_data: "".into(),
            ws_early_data_header: "".into(),
            vmess_alter_id: "0".into(),
            vmess_encryption: "auto".into(),
            wg_private_key: "".into(),
            wg_address: "10.0.0.2/32".into(),
            wg_peer_key: "".into(),
            wg_endpoint: "".into(),
            wg_allowed_ips: "0.0.0.0/0, ::/0".into(),
            wg_dns: "".into(),
            wg_mtu: "1420".into(),
            wg_preshared_key: "".into(),
            wg_keepalive: "25".into(),
            awg_jc: "3".into(),
            awg_jmin: "50".into(),
            awg_jmax: "1000".into(),
            awg_s1: "86".into(),
            awg_s2: "574".into(),
            awg_h1: "1".into(),
            awg_h2: "2".into(),
            awg_h3: "3".into(),
            awg_h4: "4".into(),
        }
    }

    #[test]
    fn subscription_url_fragment_becomes_the_group_name() {
        assert_eq!(
            super::subscription_name("https://example.com/abcdef#test"),
            "test"
        );
        assert_eq!(
            super::subscription_name("https://example.com/abcdef#My%20Sub"),
            "My Sub"
        );
        assert_eq!(
            super::subscription_name("https://example.com/abcdef"),
            "example.com"
        );
    }

    #[test]
    fn subscription_json_response_becomes_a_custom_profile() {
        use std::io::{Read as _, Write as _};
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut buffer = [0u8; 4096];
            let _ = stream.read(&mut buffer);
            let body = serde_json::json!({
                "remarks": "JSON node",
                "outbounds": [{
                    "protocol": "shadowsocks",
                    "settings": {"address": "127.0.0.1", "port": 1, "method": "aes-256-gcm", "password": "x"},
                    "tag": "proxy"
                }]
            })
            .to_string();
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            stream.write_all(response.as_bytes()).unwrap();
        });

        let url = format!("http://127.0.0.1:{port}/sub#Group");
        let (title, _meta, nodes) = super::fetch_subscription(&url, None, "Bamdad/test").unwrap();
        assert_eq!(title.as_deref(), Some("Group"));
        assert_eq!(nodes.len(), 1);
        assert_eq!(nodes[0].name, "JSON node");
        assert_eq!(nodes[0].protocol, "custom");
        assert!(nodes[0].config.get("outbounds").is_some());
        assert!(nodes[0].source.as_deref().unwrap().starts_with(&url));
        server.join().unwrap();
    }

    /// Opt-in live check against a real panel. Run with `BAMBAD_LIVE_SUB` set;
    /// it fetches the base URL and both explicit formats to prove the client
    /// parses whichever shape the panel returns.
    #[test]
    fn live_subscription_formats() {
        let Ok(base) = std::env::var("BAMBAD_LIVE_SUB") else {
            return;
        };
        let base = base.trim();
        if base.is_empty() {
            return;
        }
        let mut saw_native = false;
        for suffix in ["", "?format=base64", "?format=hybrid"] {
            let url = format!("{base}{suffix}");
            let (_, _meta, nodes) = super::fetch_subscription(
                &url,
                None,
                &bamdad_core::config::default_subscription_user_agent(),
            )
            .unwrap_or_else(|error| panic!("{suffix}: {error}"));
            assert!(!nodes.is_empty(), "{suffix}: no nodes");
            if nodes.iter().any(|profile| {
                matches!(
                    profile.transport,
                    bamdad_core::Transport::AmneziaWg | bamdad_core::Transport::OpenVpn
                )
            }) {
                saw_native = true;
            }
            println!("{suffix:?}: {} nodes", nodes.len());
        }
        assert!(saw_native, "no AWG/OVPN node in any subscription format");
    }

    #[test]
    fn subscription_headers_decode_base64_utf8() {
        let encoded = base64::engine::general_purpose::STANDARD.encode("Мой VPN 🇩🇪");
        assert_eq!(
            super::header_text(&format!("base64:{encoded}")),
            "Мой VPN 🇩🇪"
        );
        assert_eq!(super::header_text("  Общий доступ  "), "Общий доступ");
        assert_eq!(
            super::provider_url("https://example.com/page").as_deref(),
            Some("https://example.com/page")
        );
        assert_eq!(super::provider_url("file:///etc/passwd"), None);
        assert_eq!(super::provider_url("javascript:alert(1)"), None);
    }

    #[test]
    fn subscription_userinfo_parses_bytes_and_expiry() {
        let mut meta = config::SubscriptionMeta::default();
        super::parse_subscription_userinfo(
            "upload=1024; download=2048; total=10737418240; expire=1893456000",
            &mut meta,
        );
        assert_eq!(meta.upload, Some(1024));
        assert_eq!(meta.download, Some(2048));
        assert_eq!(meta.total, Some(10 * 1024 * 1024 * 1024));
        assert_eq!(meta.expire, Some(1_893_456_000));
        assert!(meta.has_usage());

        let mut unlimited = config::SubscriptionMeta::default();
        super::parse_subscription_userinfo(
            "upload=0; download=0; total=0; expire=0",
            &mut unlimited,
        );
        assert!(!unlimited.has_usage());
        assert_eq!(unlimited.expire, None);
    }

    #[test]
    fn subscription_body_comments_supply_metadata() {
        let title = base64::engine::general_purpose::STANDARD.encode("Сервер VPN 🇩🇪");
        let body = format!(
            "#profile-title: base64:{title}\n\
             #subscription-userinfo: upload=1024; download=2048; total=10737418240; expire=1893456000; reset_day=15\n\
             #profile-web-page-url: https://example.com\n\
             #support-url: https://example.com/support\n\
             #profile-update-interval: 12\n\
             #announce: Maintenance tonight\n\
             #announce-url: https://example.com/news\n\
             vless://00000000-0000-0000-0000-000000000000@example.com:443#Node\n"
        );
        let meta = super::subscription_body_meta(&body);
        assert_eq!(meta.title.as_deref(), Some("Сервер VPN 🇩🇪"));
        assert_eq!(meta.upload, Some(1024));
        assert_eq!(meta.download, Some(2048));
        assert_eq!(meta.total, Some(10737418240));
        assert_eq!(meta.expire, Some(1_893_456_000));
        assert_eq!(meta.reset_day, Some(15));
        assert_eq!(meta.web_page.as_deref(), Some("https://example.com"));
        assert_eq!(meta.support.as_deref(), Some("https://example.com/support"));
        assert_eq!(meta.update_interval_hours, Some(12));
        assert_eq!(meta.announce.as_deref(), Some("Maintenance tonight"));
        assert_eq!(
            meta.announce_url.as_deref(),
            Some("https://example.com/news")
        );

        // The same comments survive the base64 body form.
        let encoded = base64::engine::general_purpose::STANDARD.encode(&body);
        let decoded = super::subscription_body_meta(&encoded);
        assert_eq!(decoded.title, meta.title);
        assert_eq!(decoded.reset_day, Some(15));
    }

    #[test]
    fn subscription_headers_override_body_comments() {
        let header = config::SubscriptionMeta {
            title: Some("Header title".into()),
            total: Some(100),
            ..Default::default()
        };
        let body = config::SubscriptionMeta {
            title: Some("Body title".into()),
            total: Some(200),
            support: Some("https://support.example".into()),
            ..Default::default()
        };
        let merged = super::merge_subscription_meta(header, body);
        assert_eq!(merged.title.as_deref(), Some("Header title"));
        assert_eq!(merged.total, Some(100));
        assert_eq!(merged.support.as_deref(), Some("https://support.example"));
    }

    #[test]
    fn userinfo_parses_reset_day_and_rejects_out_of_range() {
        let mut meta = config::SubscriptionMeta::default();
        super::parse_subscription_userinfo(
            "upload=0; download=0; total=0; expire=0; reset_day=31",
            &mut meta,
        );
        assert_eq!(meta.reset_day, Some(31));
        let mut invalid = config::SubscriptionMeta::default();
        super::parse_subscription_userinfo("reset_day=32", &mut invalid);
        assert_eq!(invalid.reset_day, None);
    }

    #[test]
    fn text_scale_options_normalize_and_map_to_factors() {
        assert_eq!(super::normalize_text_scale("default"), "default");
        assert_eq!(super::normalize_text_scale("large"), "large");
        assert_eq!(super::normalize_text_scale("xlarge"), "xlarge");
        assert_eq!(super::normalize_text_scale("huge"), "default");
        assert_eq!(super::text_scale_factor("default"), 1.0);
        assert_eq!(super::text_scale_factor("large"), 1.15);
        assert_eq!(super::text_scale_factor("xlarge"), 1.3);
    }

    #[test]
    fn expiry_labels_are_relative_days_and_hours() {
        let now = super::unix_now() as i64;
        assert_eq!(super::expiry_label(now - 60), "Expired");
        assert_eq!(super::expiry_label(now + 22 * 86_400 - 60), "22 Days Left");
        assert_eq!(super::expiry_label(now + 60 * 86_400 - 60), "60 Days Left");
        assert_eq!(
            super::expiry_label(now + 400 * 86_400 - 60),
            "400 Days Left"
        );
        assert_eq!(super::expiry_label(now + 4 * 3_600 + 1_800), "5 Hours Left");
        assert_eq!(super::expiry_label(now + 60), "1 Hour Left");
        assert_eq!(super::expiry_label(now + 86_399), "1 Day Left");
    }

    #[test]
    fn unlimited_quotas_use_an_infinity_glyph() {
        let mut meta = config::SubscriptionMeta::default();
        let display = super::subscription_display(&meta);
        assert_eq!(display.usage_text, "∞");
        assert!(!display.usage_known);
        assert_eq!(display.expire_text, "");

        meta.upload = Some(1024);
        let display = super::subscription_display(&meta);
        assert_eq!(display.usage_text, "1.0 KB / ∞");

        meta.total = Some(2048);
        meta.download = Some(1024);
        let display = super::subscription_display(&meta);
        assert_eq!(display.usage_text, "2.0 KB / 2.0 KB");
        assert!(display.usage_known);
    }

    #[test]
    fn subscription_parses_hybrid_base64_and_plain_links() {
        let awg = "awg://CLIENTKEY%3D@198.51.100.7:51820?publickey=PUBKEY%3D&address=10.66.0.3%2F32&jc=4#AWG%20Node";
        let ovpn_body = "client\ndev tun\nproto udp\nremote 203.0.113.9 1194\n";
        let ovpn = format!(
            "ovpn://{}#OVPN%20Node",
            base64::engine::general_purpose::STANDARD.encode(ovpn_body)
        );

        // Hybrid object: native links plus complete JSON configs.
        let hybrid = serde_json::json!({
            "links": [awg, ovpn],
            "xray": [serde_json::json!({
                "remarks": "JSON node",
                "outbounds": [{ "protocol": "freedom" }]
            })]
        })
        .to_string();
        let nodes = super::parse_subscription_body("https://example.test/sub", &hybrid);
        assert_eq!(nodes.len(), 3);
        assert!(nodes
            .iter()
            .any(|profile| profile.transport == bamdad_core::Transport::AmneziaWg));
        assert!(nodes
            .iter()
            .any(|profile| profile.transport == bamdad_core::Transport::OpenVpn));
        assert!(nodes.iter().any(|profile| profile.name == "JSON node"));

        // `?format=base64`: a base64-encoded link list.
        let list = format!("{awg}\n{ovpn}");
        let encoded = base64::engine::general_purpose::STANDARD.encode(&list);
        let nodes = super::parse_subscription_body("https://example.test/sub", &encoded);
        assert_eq!(nodes.len(), 2);
        assert!(nodes.iter().any(|profile| profile.name == "AWG Node"));
        assert!(nodes.iter().any(|profile| profile.name == "OVPN Node"));

        // Plain link list, as returned by some panels without a format.
        let nodes = super::parse_subscription_body("https://example.test/sub", &list);
        assert_eq!(nodes.len(), 2);
    }

    #[test]
    fn subscription_fragment_names_the_group_and_is_not_requested() {
        use std::io::{Read as _, Write as _};
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut buffer = [0u8; 4096];
            let read = stream.read(&mut buffer).unwrap();
            let request = String::from_utf8_lossy(&buffer[..read]).to_string();
            let body =
                "vless://00000000-0000-0000-0000-000000000000@example.com:443?security=tls#Node";
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nprofile-title: base64:UHJvdmlkZXI=\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            stream.write_all(response.as_bytes()).unwrap();
            request
        });

        let url = format!("http://127.0.0.1:{port}/sub#My%20Sub");
        let (title, _meta, nodes) = super::fetch_subscription(&url, None, "Bamdad/test").unwrap();
        assert_eq!(title.as_deref(), Some("My Sub"));
        assert_eq!(nodes.len(), 1);
        let request = server.join().unwrap();
        assert!(request.starts_with("GET /sub "), "{request}");
        assert!(!request.contains("My%20Sub"));
    }

    #[test]
    fn failed_subscription_keeps_a_retryable_placeholder() {
        let placeholder =
            super::subscription_placeholder("group-1", "Example", "https://example.com/sub");
        assert!(placeholder.subscription_loading());
        let mut store = config::Store {
            profiles: vec![placeholder],
            ..config::Store::default()
        };
        assert!(super::mark_subscription_failed(
            &mut store, "group-1", "timeout"
        ));
        assert!(store.profiles[0].subscription_failed());
        assert_eq!(store.profiles[0].name, "Subscription failed");
    }

    #[test]
    fn edited_config_keeps_its_subscription_identity() {
        let mut profile = config::default_profile();
        profile.id = "keep-id".into();
        profile.name = "My Config".into();
        profile.group_id = Some("sub".into());
        profile.group_name = Some("Subscription".into());
        profile.group_url = Some("https://example.com/sub".into());
        profile.source = Some("vless://old@example.com:443#Old".into());

        let json = serde_json::json!({
            "remarks": "Edited",
            "outbounds": [{"protocol": "freedom", "tag": "direct"}]
        });
        let updated = super::profile_from_edited_text(&profile, &json.to_string()).unwrap();
        assert_eq!(updated.id, "keep-id");
        assert_eq!(updated.name, "My Config");
        // The edit stays attached to the subscription, so a refresh can replace
        // it in place instead of leaving a detached duplicate.
        assert_eq!(updated.group_id.as_deref(), Some("sub"));
        assert_eq!(updated.group_name.as_deref(), Some("Subscription"));
        assert_eq!(
            updated.group_url.as_deref(),
            Some("https://example.com/sub")
        );
        assert_eq!(
            updated.source.as_deref(),
            Some("vless://old@example.com:443#Old")
        );
        assert!(updated.config_customized);
        assert_eq!(updated.protocol, "custom");
        assert!(updated.raw_config.is_none());

        let wg = "[Interface]\nPrivateKey = aGVsbG8=\nAddress = 10.0.0.2/32\n\n[Peer]\nPublicKey = d29ybGQ=\nEndpoint = vpn.example.com:51820\nAllowedIPs = 0.0.0.0/0\n";
        let updated = super::profile_from_edited_text(&profile, wg).unwrap();
        assert_eq!(updated.transport, bamdad_core::Transport::WireGuard);
        assert_eq!(updated.address, "vpn.example.com");
        assert_eq!(updated.raw_config.as_deref(), Some(wg.trim_end()));
        assert_eq!(updated.group_id.as_deref(), Some("sub"));

        let link = "vless://00000000-0000-0000-0000-000000000000@example.com:443?security=tls#New";
        let updated = super::profile_from_edited_text(&profile, link).unwrap();
        assert_eq!(updated.protocol, "vless");
        assert_eq!(updated.address, "example.com");
        assert_eq!(updated.group_id.as_deref(), Some("sub"));
        assert_eq!(
            updated.source.as_deref(),
            Some("vless://old@example.com:443#Old")
        );
    }

    #[test]
    fn share_uses_the_profile_name_and_config_body() {
        let mut profile = config::default_profile();
        profile.name = "My/Config".into();
        profile.config = serde_json::json!({"outbounds": []});
        let (name, body) = super::profile_share(&profile);
        assert_eq!(name, "My/Config");
        assert!(body.contains("outbounds"));

        profile.transport = bamdad_core::Transport::WireGuard;
        profile.raw_config = Some("[Interface]\n".into());
        let (name, body) = super::profile_share(&profile);
        assert_eq!(name, "My/Config");
        assert_eq!(body, "[Interface]\n");
    }

    #[test]
    fn custom_proxy_configs_are_probeable_without_an_endpoint() {
        let mut profile = config::default_profile();
        profile.protocol = "custom".into();
        profile.address.clear();
        profile.port = 0;
        profile.config = serde_json::json!({
            "outbounds": [{"protocol": "freedom", "tag": "direct"}]
        });
        assert!(super::has_probe_outbound(&profile));
        assert_eq!(super::initial_ping(&profile), "Ping");

        profile.config = serde_json::json!({});
        assert!(!super::has_probe_outbound(&profile));
        assert_eq!(super::initial_ping(&profile), "—");
    }

    #[test]
    fn redacts_subscription_urls_in_logs() {
        assert_eq!(
            super::redact_log_line(
                "subscription failed: https://provider.example/sub/token?x=1 failed"
            ),
            "subscription failed: https://provider.example/… failed"
        );
        assert_eq!(
            super::redact_log_line("fetch http://user:pass@host:8080/a/b?token=1"),
            "fetch http://host:8080/…"
        );
        assert_eq!(
            super::redact_log_line("plain diagnostic line"),
            "plain diagnostic line"
        );
    }

    #[test]
    fn subscription_refresh_preserves_first_and_duplicate_order() {
        let order = |ids: &[&str]| ids.iter().map(|id| id.to_string()).collect::<Vec<_>>();
        let pairs = |items: &[(&str, &str)]| {
            items
                .iter()
                .map(|(id, key)| (id.to_string(), key.to_string()))
                .collect::<Vec<_>>()
        };
        let keys = |items: &[(&str, &str)]| {
            items
                .iter()
                .map(|(id, key)| (id.to_string(), key.to_string()))
                .collect::<HashMap<_, _>>()
        };

        let old_order = order(&["a", "b", "c"]);
        let old_keys = keys(&[("a", "k1"), ("b", "k2"), ("c", "k3")]);
        assert_eq!(
            super::merge_subscription_order(
                &old_order,
                &old_keys,
                &pairs(&[("a2", "k1"), ("b2", "k2"), ("c2", "k3")]),
            ),
            order(&["a2", "b2", "c2"])
        );

        // Duplicate stable keys must map one-to-one, not collapse to the last.
        let duplicate_keys = keys(&[("a", "k"), ("b", "k"), ("c", "k2")]);
        assert_eq!(
            super::merge_subscription_order(
                &old_order,
                &duplicate_keys,
                &pairs(&[("a2", "k"), ("b2", "k"), ("c2", "k2")]),
            ),
            order(&["a2", "b2", "c2"])
        );

        // A genuinely new first node stays first.
        let old_order = order(&["a", "b"]);
        let old_keys = keys(&[("a", "k1"), ("b", "k2")]);
        assert_eq!(
            super::merge_subscription_order(
                &old_order,
                &old_keys,
                &pairs(&[("x", "kx"), ("a2", "k1"), ("b2", "k2")]),
            ),
            order(&["x", "a2", "b2"])
        );
        // A new node in the middle lands after its matched predecessor.
        assert_eq!(
            super::merge_subscription_order(
                &old_order,
                &old_keys,
                &pairs(&[("a2", "k1"), ("x", "kx"), ("b2", "k2")]),
            ),
            order(&["a2", "x", "b2"])
        );
    }

    #[test]
    fn custom_json_servers_are_probed_through_their_config() {
        let mut custom = config::default_profile();
        custom.transport = bamdad_core::Transport::Proxy;
        custom.core = CoreKind::Xray;
        custom.protocol = "custom".into();
        custom.address.clear();
        custom.port = 0;
        custom.config = serde_json::json!({
            "outbounds": [
                {"protocol": "freedom", "tag": "direct"},
                {
                    "protocol": "shadowsocks",
                    "tag": "proxy",
                    "settings": {"address": "185.143.233.64", "port": 443}
                }
            ]
        });
        assert_eq!(
            custom.probe_endpoint(),
            Some(("185.143.233.64".to_string(), 443))
        );
        assert_eq!(
            super::ping_mode(&custom, false, None, true, true),
            super::PingMode::Proxy
        );

        let mut singbox = config::default_profile();
        singbox.transport = bamdad_core::Transport::Proxy;
        singbox.core = CoreKind::SingBox;
        singbox.protocol = "custom".into();
        singbox.config = serde_json::json!({
            "outbounds": [{
                "type": "shadowsocks",
                "tag": "proxy",
                "server": "vpn.example.com",
                "server_port": 8388
            }]
        });
        assert_eq!(
            singbox.probe_endpoint(),
            Some(("vpn.example.com".to_string(), 8388))
        );
    }

    #[test]
    fn imported_profile_names_drop_native_suffixes() {
        assert_eq!(super::import_display_name("test.ovpn"), "test");
        assert_eq!(super::import_display_name("Test.CONF"), "Test");
        assert_eq!(super::import_display_name("phone.sswan"), "phone");
        assert_eq!(super::import_display_name("keep.json"), "keep.json");
        assert_eq!(super::import_display_name("plain"), "plain");
    }

    #[test]
    fn custom_configs_use_the_proxy_probe_path() {
        let mut custom = config::default_profile();
        custom.transport = bamdad_core::Transport::Proxy;
        custom.core = CoreKind::Xray;
        custom.protocol = "custom".into();
        custom.address.clear();
        custom.port = 0;
        custom.config = serde_json::json!({
            "outbounds": [{"protocol": "shadowsocks", "tag": "proxy"}]
        });
        assert_eq!(
            super::ping_mode(&custom, false, None, true, true),
            super::PingMode::Proxy
        );

        let spec = bamdad_core::link::parse(
            None,
            "vless://00000000-0000-0000-0000-000000000000@vpn.example.com:443#N",
        )
        .unwrap();
        let normal = config::Profile::from_spec(&spec, CoreKind::Xray);
        // A stored proxy runs its real config so DNS/transport failures show
        // up instead of a misleading endpoint TCP handshake.
        assert_eq!(
            super::ping_mode(&normal, false, None, true, true),
            super::PingMode::Proxy
        );
        assert_eq!(
            super::ping_mode(&normal, true, Some(normal.id.as_str()), true, true),
            super::PingMode::ActiveProxy
        );

        // WireGuard/AmneziaWG run in a userspace netstack, so they can be
        // measured end to end without taking the VPN slot.
        let wireguard = bamdad_core::native::profile_from_config(
            Some("wg"),
            "[Interface]\nPrivateKey = aGVsbG8=\nAddress = 10.0.0.2/32\n\n[Peer]\nPublicKey = d29ybGQ=\nEndpoint = 192.0.2.1:51820\nAllowedIPs = 0.0.0.0/0\n",
        )
        .unwrap();
        assert_eq!(
            super::ping_mode(&wireguard, false, None, true, true),
            super::PingMode::Native
        );
        // Desktop has no native runtime for these profiles.
        assert_eq!(
            super::ping_mode(&wireguard, false, None, false, false),
            super::PingMode::Skip
        );
        // The active selected native profile must not be probed with its own
        // peer identity while its live tunnel is up.
        assert_eq!(
            super::ping_mode(&wireguard, true, Some(wireguard.id.as_str()), true, true),
            super::PingMode::Skip
        );
        assert_eq!(
            super::ping_mode(&wireguard, true, Some("other-profile"), true, true),
            super::PingMode::Native
        );

        let mut amnezia = wireguard.clone();
        amnezia.transport = bamdad_core::Transport::AmneziaWg;
        assert_eq!(
            super::ping_mode(&amnezia, false, None, true, true),
            super::PingMode::Native
        );
        assert_eq!(
            super::ping_mode(&amnezia, true, Some(amnezia.id.as_str()), true, true),
            super::PingMode::Skip
        );

        // OpenVPN 3 can use a packet socketpair instead of the VpnService tun.
        let mut openvpn = wireguard.clone();
        openvpn.transport = bamdad_core::Transport::OpenVpn;
        assert_eq!(
            super::ping_mode(&openvpn, false, None, true, true),
            super::PingMode::OpenVpn
        );
        assert_eq!(
            super::ping_mode(&openvpn, false, None, false, false),
            super::PingMode::Skip
        );
        // The live native OpenVPN core is process-global; never launch a
        // probe against the selected profile while connected.
        assert_eq!(
            super::ping_mode(&openvpn, true, Some(openvpn.id.as_str()), true, true),
            super::PingMode::Skip
        );

        // IPSec still needs the single VpnService slot.
        let mut ipsec = wireguard.clone();
        ipsec.transport = bamdad_core::Transport::IpSec;
        assert_eq!(
            super::ping_mode(&ipsec, false, None, true, true),
            super::PingMode::Skip
        );
    }

    #[test]
    fn desktop_native_probe_uses_the_sidecar() {
        let Some(config) = std::env::var_os("BAMDAD_WG_PROBE_CONFIG") else {
            eprintln!("desktop WireGuard probe skipped: BAMDAD_WG_PROBE_CONFIG is not set");
            return;
        };
        let raw = std::fs::read_to_string(config).expect("read probe config");
        let mut last = None;
        for attempt in 1..=3 {
            match super::probe_native(&raw, "", std::time::Duration::from_secs(10)) {
                Ok(latency) => {
                    eprintln!("desktop WireGuard probe: {latency} ms (attempt {attempt})");
                    assert!(latency > 0);
                    return;
                }
                Err(error) => {
                    eprintln!("desktop WireGuard probe attempt {attempt}: {error}");
                    last = Some(error);
                    std::thread::sleep(std::time::Duration::from_secs(2));
                }
            }
        }
        panic!("desktop WireGuard probe failed: {}", last.unwrap());
    }

    #[test]
    fn long_highlight_lines_wrap_with_line_numbers() {
        let text = format!("{{\"key\": \"{}\"}}", "x".repeat(120));
        let lines = super::wrap_highlight_lines(super::highlight_lines(&text), 40);
        assert!(lines.len() > 1);
        assert_eq!(lines[0].number.as_str(), "1");
        assert!(lines[1].number.is_empty());
        for line in &lines {
            let width: usize = line.runs.iter().map(|run| run.text.chars().count()).sum();
            assert!(width <= 41, "wrapped row is {width} characters");
        }
    }

    #[test]
    fn syntax_highlighting_tokenizes_common_configs() {
        let json = super::highlight_lines("{\"key\": 42, \"ok\": true}");
        let runs: Vec<_> = json[0].runs.iter().collect();
        assert_eq!(runs[0].kind, super::HL_PUNCT);
        assert_eq!(runs[1].text, "\"key\"");
        assert_eq!(runs[1].kind, super::HL_KEY, "json key");
        assert!(runs.iter().any(|run| run.kind == super::HL_NUMBER));
        assert!(runs.iter().any(|run| run.kind == super::HL_KEYWORD));

        let ini = super::highlight_lines("[Interface]\nPrivateKey = abc");
        assert_eq!(
            ini[0].runs.iter().next().unwrap().kind,
            super::HL_KEYWORD,
            "ini section"
        );
        assert_eq!(
            ini[1].runs.iter().next().unwrap().kind,
            super::HL_KEY,
            "ini key"
        );
        assert_eq!(ini[1].runs.iter().next().unwrap().text, "PrivateKey");

        let url = super::highlight_lines("vless://id@host:443?security=tls#Name");
        let runs: Vec<_> = url[0].runs.iter().collect();
        assert_eq!(runs[0].kind, super::HL_KEYWORD, "url scheme");
        assert_eq!(runs.last().unwrap().kind, super::HL_STRING, "url fragment");
        assert_eq!(runs.last().unwrap().text, "Name");

        let empty = super::highlight_lines("");
        assert_eq!(empty.len(), 1);
    }

    #[test]
    fn native_json_remarks_name_is_used() {
        let config = serde_json::json!({
            "remarks": "Pro SS WS · Germany · Frankfurt",
            "outbounds": []
        });
        assert_eq!(
            super::json_profile_name(&config, "Custom · Xray"),
            "Pro SS WS · Germany · Frankfurt"
        );
        assert_eq!(
            super::json_profile_name(&serde_json::json!({"remarks": "  "}), "Custom · Xray"),
            "Custom · Xray"
        );
    }

    #[test]
    fn split_icon_strip_uses_a_plus_tile_without_plus_one() {
        let app = |label: &str| crate::SplitApp {
            package: "pkg".into(),
            label: label.into(),
            icon: Default::default(),
            more: 0,
        };
        let apps: Vec<_> = (0..10).map(|index| app(&format!("A{index}"))).collect();

        assert_eq!(super::split_icon_capacity(0.0), 1);
        assert_eq!(super::split_icon_capacity(100.0), 3);
        assert_eq!(super::split_icon_capacity(200.0), 7);

        let strip = super::split_icon_strip(&apps[..3], 3);
        assert_eq!(strip.len(), 3);
        assert!(strip.iter().all(|app| app.more == 0));

        // Exactly one app would overflow: show it instead of a "+1".
        let strip = super::split_icon_strip(&apps[..4], 3);
        assert_eq!(strip.len(), 4);
        assert!(strip.iter().all(|app| app.more == 0));

        let strip = super::split_icon_strip(&apps[..6], 3);
        assert_eq!(strip.len(), 3);
        assert_eq!(strip[1].more, 0);
        assert_eq!(strip[2].more, 4);
        assert_eq!(strip[2].label, "+4");
    }

    #[test]
    fn split_apps_summary_uses_labels() {
        let app = |label: &str| crate::SplitApp {
            package: "pkg".into(),
            label: label.into(),
            icon: Default::default(),
            more: 0,
        };
        assert_eq!(super::split_apps_summary(&[]), "");
        assert_eq!(super::split_apps_summary(&[app("Chrome")]), "Chrome");
        assert_eq!(
            super::split_apps_summary(&[app("Chrome"), app("Firefox")]),
            "Chrome, Firefox"
        );
        assert_eq!(
            super::split_apps_summary(&[app("A"), app("B"), app("C")]),
            "3 apps selected"
        );
    }

    #[test]
    fn manual_vless_profile_round_trips() {
        let mut draft = manual_draft("vless");
        draft.address = "vpn.example.com".into();
        draft.secret = "00000000-0000-0000-0000-000000000000".into();
        draft.sni = "cdn.example.com".into();
        draft.network = "ws".into();
        draft.path = "/ws".into();
        draft.flow = "xtls-rprx-vision".into();
        let (link, name, native) = super::manual_profile_text(&draft).unwrap();
        assert!(!native);
        assert_eq!(name, "VLESS · vpn.example.com:443");
        let spec = bamdad_core::link::parse(None, &link).unwrap();
        assert_eq!(spec.address, "vpn.example.com");
        assert_eq!(spec.port, 443);
        assert_eq!(spec.network, "ws");
        assert_eq!(spec.path, "/ws");
        assert_eq!(spec.sni, "cdn.example.com");
        assert_eq!(spec.flow, "xtls-rprx-vision");
        assert_eq!(spec.name, name);
    }

    #[test]
    fn manual_reality_profile_round_trips() {
        let mut draft = manual_draft("vless");
        draft.address = "vpn.example.com".into();
        draft.secret = "00000000-0000-0000-0000-000000000000".into();
        draft.security = "reality".into();
        draft.sni = "cdn.example.com".into();
        draft.reality_public_key = "public-key".into();
        draft.reality_short_id = "abcd".into();
        draft.spider_x = "/spider".into();
        draft.allow_insecure = true;
        let (link, _, _) = super::manual_profile_text(&draft).unwrap();
        let spec = bamdad_core::link::parse(None, &link).unwrap();
        assert_eq!(spec.security, bamdad_core::link::Security::Reality);
        assert_eq!(spec.public_key, "public-key");
        assert_eq!(spec.short_id, "abcd");
        assert_eq!(spec.spider_x, "/spider");
        assert!(spec.allow_insecure);
    }

    #[test]
    fn manual_tcp_header_and_ws_early_data_round_trip() {
        let mut draft = manual_draft("vless");
        draft.address = "vpn.example.com".into();
        draft.secret = "00000000-0000-0000-0000-000000000000".into();
        draft.header_type = "http".into();
        draft.host = "cdn.example.com".into();
        let (link, _, _) = super::manual_profile_text(&draft).unwrap();
        let spec = bamdad_core::link::parse(None, &link).unwrap();
        assert_eq!(spec.header_type, "http");
        assert_eq!(spec.host_header, "cdn.example.com");

        draft.network = "ws".into();
        draft.path = "/ws".into();
        draft.ws_early_data = "2048".into();
        draft.ws_early_data_header = "X-Early".into();
        let (link, _, _) = super::manual_profile_text(&draft).unwrap();
        let spec = bamdad_core::link::parse(None, &link).unwrap();
        assert_eq!(spec.ws_max_early_data, 2048);
        assert_eq!(spec.ws_early_data_header, "X-Early");
    }

    #[test]
    fn manual_vmess_and_shadowsocks_links_parse() {
        let mut vmess = manual_draft("vmess");
        vmess.name = "VM".into();
        vmess.address = "vpn.example.com".into();
        vmess.secret = "00000000-0000-0000-0000-000000000000".into();
        vmess.vmess_alter_id = "4".into();
        vmess.vmess_encryption = "aes-128-gcm".into();
        let (link, _, _) = super::manual_profile_text(&vmess).unwrap();
        let spec = bamdad_core::link::parse(None, &link).unwrap();
        assert_eq!(spec.name, "VM");
        assert_eq!(spec.port, 443);
        assert_eq!(spec.alter_id, 4);
        assert_eq!(spec.encryption, "aes-128-gcm");

        let mut ss = manual_draft("ss");
        ss.address = "vpn.example.com".into();
        ss.port = "8388".into();
        ss.secret = "hunter2".into();
        ss.method = "aes-256-gcm".into();
        let (link, _, _) = super::manual_profile_text(&ss).unwrap();
        let spec = bamdad_core::link::parse(None, &link).unwrap();
        assert_eq!(spec.protocol, bamdad_core::link::Protocol::Shadowsocks);
        assert_eq!(spec.secret, "hunter2");
        assert_eq!(spec.method, "aes-256-gcm");
    }

    #[test]
    fn manual_wireguard_config_is_native() {
        let mut draft = manual_draft("wg");
        draft.name = "Home".into();
        draft.wg_private_key = "private-key".into();
        draft.wg_peer_key = "peer-key".into();
        draft.wg_endpoint = "vpn.example.com:51820".into();
        draft.wg_dns = "1.1.1.1".into();
        draft.wg_mtu = "1380".into();
        draft.wg_preshared_key = "psk".into();
        draft.wg_keepalive = "15".into();
        let (config, name, native) = super::manual_profile_text(&draft).unwrap();
        assert!(native);
        assert_eq!(name, "Home");
        assert!(config.contains("MTU = 1380"));
        assert!(config.contains("PresharedKey = psk"));
        assert!(config.contains("PersistentKeepalive = 15"));
        let profile = bamdad_core::native::profile_from_config(Some(&name), &config).unwrap();
        assert_eq!(profile.transport, bamdad_core::Transport::WireGuard);
        assert_eq!(profile.address, "vpn.example.com");
        assert_eq!(profile.port, 51820);
    }

    #[test]
    fn manual_amneziawg_config_is_detected() {
        let mut draft = manual_draft("amneziawg");
        draft.name = "AWG".into();
        draft.wg_private_key = "private-key".into();
        draft.wg_peer_key = "peer-key".into();
        draft.wg_endpoint = "vpn.example.com:51820".into();
        let (config, name, native) = super::manual_profile_text(&draft).unwrap();
        assert!(native);
        assert!(config.contains("Jc = 3"));
        assert!(config.contains("H4 = 4"));
        let profile = bamdad_core::native::profile_from_config(Some(&name), &config).unwrap();
        assert_eq!(profile.transport, bamdad_core::Transport::AmneziaWg);
    }

    #[test]
    fn allow_lan_adds_private_network_bypasses() {
        let settings = config::AppSettings {
            bypass_cidrs: "203.0.113.0/24, 198.51.100.0/24\n192.0.2.0/24".to_string(),
            allow_lan: true,
            ..config::AppSettings::default()
        };
        let bypass = super::effective_bypass(&settings);
        assert!(bypass.contains(&"203.0.113.0/24".to_string()));
        assert!(bypass.contains(&"198.51.100.0/24".to_string()));
        assert!(bypass.contains(&"192.0.2.0/24".to_string()));
        for cidr in config::LAN_CIDRS {
            assert!(bypass.contains(&(*cidr).to_string()), "missing {cidr}");
        }

        let off = config::AppSettings::default();
        assert!(super::effective_bypass(&off).is_empty());
    }

    #[test]
    fn country_bypass_adds_cidrs_without_duplicates() {
        let settings = config::AppSettings {
            bypass_cidrs: config::country_cidrs("IR")
                .first()
                .copied()
                .unwrap_or_default()
                .to_string(),
            bypass_countries: vec!["IR".to_string(), "CN".to_string(), "ir".to_string()],
            ..config::AppSettings::default()
        };
        let bypass = super::effective_bypass(&settings);
        let unique: std::collections::HashSet<_> = bypass.iter().collect();
        assert_eq!(unique.len(), bypass.len());
        assert_eq!(
            bypass.len(),
            config::country_cidrs("IR").len() + config::country_cidrs("CN").len()
        );
        assert!(bypass.contains(&"2.144.0.0/14".to_string()));
        assert!(bypass.contains(&"1.0.1.0/24".to_string()));
    }

    #[test]
    fn user_ip_lookup_rejects_stale_or_tunneled_results() {
        assert!(super::user_ip_refresh_allowed(false, false, false));
        assert!(!super::user_ip_refresh_allowed(true, false, false));
        assert!(!super::user_ip_refresh_allowed(false, true, false));
        assert!(!super::user_ip_refresh_allowed(false, false, true));
        // A lookup launched in an earlier session must not apply now.
        let current = super::session();
        assert!(!super::user_ip_refresh_current(
            current.wrapping_add(1),
            false,
            false,
            false
        ));
        assert!(super::user_ip_refresh_current(current, false, false, false));
    }

    #[test]
    fn numeric_endpoint_bypasses_are_available_without_dns() {
        let mut numeric = config::default_profile();
        numeric.address = "91.107.162.214".into();
        numeric.port = 443;
        assert_eq!(
            super::profile_endpoint_bypasses_numeric(&[numeric.clone()]),
            vec!["91.107.162.214/32".to_string()]
        );
        assert!(!super::profiles_need_dns_endpoint_bypass(&[numeric]));
        let mut hostname = config::default_profile();
        hostname.address = "vpn.example.com".into();
        hostname.port = 443;
        assert!(super::profiles_need_dns_endpoint_bypass(&[hostname]));
    }

    #[test]
    fn multi_endpoint_native_profiles_bypass_all_servers() {
        let mut wireguard = config::default_profile();
        wireguard.transport = bamdad_core::Transport::WireGuard;
        wireguard.protocol = "WireGuard".into();
        wireguard.address = "203.0.113.10".into();
        wireguard.port = 51820;
        wireguard.raw_config = Some(
            "[Interface]\nPrivateKey = key\nAddress = 10.0.0.2/32\n\n\
             [Peer]\nPublicKey = first\nEndpoint = 203.0.113.10:51820\n\
             AllowedIPs = 0.0.0.0/0\n\n\
             [Peer]\nPublicKey = second\nEndpoint = [2001:db8::7]:51821\n\
             AllowedIPs = ::/0\n"
                .to_string(),
        );
        assert_eq!(
            super::profile_endpoint_bypasses_numeric(&[wireguard]),
            vec!["2001:db8::7/128".to_string(), "203.0.113.10/32".to_string()]
        );
        let mut openvpn = openvpn_profile(
            "client\ndev tun\nremote 203.0.113.30 1194\nremote 198.51.100.40 443 udp\n",
            None,
            None,
        );
        openvpn.address.clear();
        openvpn.port = 0;
        assert_eq!(
            super::profile_endpoint_bypasses_numeric(&[openvpn]),
            vec![
                "198.51.100.40/32".to_string(),
                "203.0.113.30/32".to_string()
            ]
        );
    }

    #[test]
    fn multi_outbound_proxy_configs_bypass_all_servers() {
        let mut xray = config::default_profile();
        xray.address.clear();
        xray.port = 0;
        xray.protocol = "custom".into();
        xray.config = serde_json::json!({
            "outbounds": [
                { "protocol": "freedom", "tag": "direct" },
                {
                    "protocol": "shadowsocks",
                    "tag": "primary",
                    "settings": {
                        "servers": [{ "address": "203.0.113.10", "port": 443 }]
                    }
                },
                {
                    "protocol": "vless",
                    "tag": "backup",
                    "settings": {
                        "vnext": [{ "address": "198.51.100.20", "port": 8443 }]
                    }
                }
            ]
        });
        assert_eq!(
            super::profile_endpoint_bypasses_numeric(&[xray]),
            vec![
                "198.51.100.20/32".to_string(),
                "203.0.113.10/32".to_string()
            ]
        );

        let mut singbox = config::default_profile();
        singbox.core = CoreKind::SingBox;
        singbox.address.clear();
        singbox.port = 0;
        singbox.protocol = "custom".into();
        singbox.config = serde_json::json!({
            "outbounds": [
                { "type": "direct", "tag": "direct" },
                {
                    "type": "shadowsocks",
                    "tag": "primary",
                    "server": "203.0.113.30",
                    "server_port": 8388
                },
                {
                    "type": "wireguard",
                    "tag": "backup",
                    "peers": [{ "address": "2001:db8::40", "port": 51820 }]
                }
            ]
        });
        assert_eq!(
            super::profile_endpoint_bypasses_numeric(&[singbox]),
            vec![
                "2001:db8::40/128".to_string(),
                "203.0.113.30/32".to_string()
            ]
        );
    }

    #[test]
    fn native_jni_log_flood_is_bounded() {
        let first: Vec<String> = (0..200)
            .flat_map(|index| super::throttle_native_log(format!("native log {index}")))
            .collect();
        assert_eq!(first.first().map(String::as_str), Some("native log 0"));
        assert!(
            first.len() <= 31,
            "native log flood was not bounded: {} lines",
            first.len()
        );
        // Lifecycle events stay visible even inside a saturated window.
        let event = super::throttle_native_log("BamdadOpenVpn: event CONNECTED".into());
        assert_eq!(event, vec!["BamdadOpenVpn: event CONNECTED".to_string()]);
        std::thread::sleep(std::time::Duration::from_millis(1100));
        let suppressed: Vec<String> = super::throttle_native_log("next window".into());
        assert!(
            suppressed
                .iter()
                .any(|line| line.contains("log lines suppressed")),
            "native log throttle did not report suppressed lines: {suppressed:?}"
        );
        assert!(
            suppressed.iter().any(|line| line == "next window"),
            "native log throttle did not resume: {suppressed:?}"
        );
    }

    #[test]
    fn extracts_user_ips_from_plain_and_json() {
        assert_eq!(
            super::extract_user_ip("1.1.1.1\n", false),
            Some("1.1.1.1".parse().unwrap())
        );
        assert_eq!(
            super::extract_user_ip("{\"ip\":\"2001:4860:4860::8888\"}", true),
            Some("2001:4860:4860::8888".parse().unwrap())
        );
        assert_eq!(
            super::extract_user_ip("address: 8.8.4.4", false),
            Some("8.8.4.4".parse().unwrap())
        );
        // Documentation, private, loopback, and stray IPv6 fragments must not
        // be shown as the user's public address.
        assert!(super::extract_user_ip("203.0.113.9", false).is_none());
        assert!(super::extract_user_ip("192.168.1.2", false).is_none());
        assert!(super::extract_user_ip("d::bef", true).is_none());
        assert!(super::extract_user_ip("1.1.1.1", true).is_none());
        assert!(super::extract_user_ip("", false).is_none());
    }

    #[test]
    fn live_user_ip_probe() {
        if std::env::var("BAMDAD_LIVE_IP").is_err() {
            return;
        }
        let v4 = super::fetch_user_ip(false);
        let v6 = super::fetch_user_ip(true);
        eprintln!("live user ip: v4={v4:?} v6={v6:?}");
        assert!(v4.is_some() || v6.is_some());
    }

    #[test]
    fn doh_answers_pick_the_requested_record_type() {
        let value = serde_json::json!({
            "Answer": [
                {"type": 5, "data": "alias.example."},
                {"type": 28, "data": "2001:db8::1"},
                {"type": 1, "data": "203.0.113.7"}
            ]
        });
        assert_eq!(
            super::parse_doh_answer(&value, 1).unwrap().to_string(),
            "203.0.113.7"
        );
        assert_eq!(
            super::parse_doh_answer(&value, 28).unwrap().to_string(),
            "2001:db8::1"
        );
        assert!(super::parse_doh_answer(&value, 16).is_none());
    }

    #[test]
    fn update_checksums_and_sha256_are_correct() {
        let mut hasher = super::Sha256::new();
        hasher.update(b"abc");
        assert_eq!(
            hasher.finish_hex(),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(
            super::checksum_for(
                "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad  bamdad.tar.gz\n",
                "bamdad.tar.gz"
            ),
            Some("ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad".to_string())
        );
    }

    #[test]
    fn update_network_prefers_the_active_proxies_with_direct_fallback() {
        assert_eq!(
            super::update_proxy_routes_for(true, 10809, 10808),
            vec![
                super::UpdateProxy::Http(10809),
                super::UpdateProxy::Socks(10808),
                super::UpdateProxy::Direct,
            ]
        );
        assert_eq!(
            super::update_proxy_routes_for(true, 10809, 10809),
            vec![super::UpdateProxy::Http(10809), super::UpdateProxy::Direct]
        );
        assert_eq!(
            super::update_proxy_routes_for(false, 10809, 10808),
            vec![super::UpdateProxy::Direct]
        );
        let release: serde_json::Value = serde_json::json!({
            "tag_name": "v2.3.0",
            "html_url": "https://github.com/mehrnet/bamdad/releases/tag/v2.3.0",
            "assets": [
                {"name": "SHA256SUMS", "browser_download_url": "https://example.test/SHA256SUMS"}
            ]
        });
        let parsed = super::parse_release(&release).unwrap();
        assert_eq!(parsed.version, "2.3.0");
        assert_eq!(parsed.assets.len(), 1);
    }

    #[test]
    fn update_versions_compare_numerically() {
        assert!(super::version_is_newer("2.1.0", "2.0.8"));
        assert!(super::version_is_newer("v2.0.10", "2.0.9"));
        assert!(!super::version_is_newer("2.0.8", "2.0.8"));
        assert!(!super::version_is_newer("2.0.7", "2.0.8"));
    }

    #[test]
    fn telegram_support_urls_are_recognized() {
        assert!(super::is_telegram_url("https://t.me/bamdad"));
        assert!(super::is_telegram_url("https://telegram.me/bamdad"));
        assert!(!super::is_telegram_url("https://example.com/support"));
        assert!(!super::is_telegram_url("not a url"));
    }

    #[test]
    fn endpoints_are_masked_in_identity_views() {
        assert_eq!(
            super::masked_endpoint("example.ir", 1234),
            "example.***:1234"
        );
        assert_eq!(
            super::masked_endpoint("91.107.162.214", 51820),
            "91.107.162.***:51820"
        );
        assert_eq!(
            super::masked_endpoint("2001:db8::1", 443),
            "[2001:db8::***]:443"
        );
        assert_eq!(super::masked_endpoint("localhost", 8080), "***:8080");
    }

    #[test]
    fn endpoint_host_resolution_accepts_literals() {
        let ip = super::resolve_endpoint_host("203.0.113.9", 443, None).unwrap();
        assert_eq!(ip.to_string(), "203.0.113.9");
    }

    #[test]
    fn live_doh_resolution() {
        if std::env::var("BAMDAD_LIVE_DNS").is_err() {
            return;
        }
        let ip = super::doh_lookup("example.com", super::DOH_ENDPOINTS[0], 1, None);
        eprintln!("live DoH example.com: {ip:?}");
        assert!(ip.is_some());
    }

    #[test]
    fn bypass_toggle_state_matches_country_list() {
        let mut settings = config::AppSettings::default();
        assert!(!super::bypasses_country(&settings, "IR"));
        settings.bypass_countries = vec!["ir".to_string()];
        assert!(super::bypasses_country(&settings, "IR"));
        assert!(!super::bypasses_country(&settings, "CN"));
    }

    #[cfg(not(target_os = "android"))]
    #[test]
    fn reads_desktop_file_and_zip_imports() {
        use std::io::Write as _;

        let dir = std::env::temp_dir().join(format!(
            "bamdad-import-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();

        let plain = dir.join("wg.conf");
        std::fs::write(
            &plain,
            "[Interface]\nPrivateKey = aGVsbG8=\nAddress = 10.0.0.2/32\n\n[Peer]\nPublicKey = d29ybGQ=\nEndpoint = vpn.example.com:51820\nAllowedIPs = 0.0.0.0/0\n",
        )
        .unwrap();
        let (group, files) = super::read_import_entries(&plain).unwrap();
        assert!(group.is_empty());
        assert_eq!(files.len(), 1);

        let archive = dir.join("bundle.zip");
        let file = std::fs::File::create(&archive).unwrap();
        let mut writer = zip::ZipWriter::new(file);
        writer
            .start_file("node.ovpn", zip::write::SimpleFileOptions::default())
            .unwrap();
        writer
            .write_all(b"client\ndev tun\nremote vpn.example.com 1194\n")
            .unwrap();
        writer.finish().unwrap();

        let (group, files) = super::read_import_entries(&archive).unwrap();
        assert_eq!(group, "bundle");
        assert_eq!(files.len(), 1);
        assert_eq!(files[0]["name"], "node.ovpn");
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn openvpn_profile(raw: &str, user: Option<&str>, pass: Option<&str>) -> config::Profile {
        config::Profile {
            id: "ovpn".into(),
            name: "OpenVPN test".into(),
            core: CoreKind::Xray,
            transport: bamdad_core::Transport::OpenVpn,
            protocol: "openvpn".into(),
            address: "198.51.100.7".into(),
            port: 1194,
            config: serde_json::json!({}),
            raw_config: Some(raw.to_string()),
            source: None,
            group_id: None,
            group_name: None,
            group_url: None,
            auth_user: user.map(str::to_string),
            auth_pass: pass.map(str::to_string),
            name_customized: false,
            subscription_state: None,
            config_customized: false,
        }
    }

    #[test]
    fn ignores_a_double_click_while_connecting() {
        use std::time::Duration;

        // Right after a start: the second tap is accidental.
        assert!(should_ignore_toggle(
            true,
            false,
            Some(Duration::from_millis(120))
        ));
        // A deliberate cancel later on still works.
        assert!(!should_ignore_toggle(
            true,
            false,
            Some(Duration::from_millis(1500))
        ));
        // While connected the button must always disconnect.
        assert!(!should_ignore_toggle(
            true,
            true,
            Some(Duration::from_millis(10))
        ));
        // Idle: normal connect path.
        assert!(!should_ignore_toggle(false, false, None));
    }

    #[test]
    fn rejects_tap_profiles_before_spawning_the_core() {
        assert!(openvpn_uses_tap(&openvpn_profile(
            "client\ndev tap\nremote 198.51.100.7 1194\n",
            None,
            None
        )));
        assert!(openvpn_uses_tap(&openvpn_profile(
            "client\ndev-type tap\nremote 198.51.100.7 1194\n",
            None,
            None
        )));
        assert!(!openvpn_uses_tap(&openvpn_profile(
            "client\ndev tun\nremote 198.51.100.7 1194\n",
            None,
            None
        )));
        // Comments must not trip the detector.
        assert!(!openvpn_uses_tap(&openvpn_profile(
            "client\n# dev tap\ndev tun\nremote 198.51.100.7 1194\n",
            None,
            None
        )));
    }

    #[test]
    fn inlines_auth_user_pass_file_references() {
        let entries = vec![
            (
                "node".to_string(),
                "client\nauth-user-pass creds.txt\nremote 198.51.100.7 1194\n".to_string(),
            ),
            ("creds.txt".to_string(), "bamdad\nsecret\n".to_string()),
        ];
        let inlined = inline_openvpn_auth_refs(&entries[0].1, &entries);
        assert!(inlined.contains("<auth-user-pass>\nbamdad\nsecret\n</auth-user-pass>"));
        assert!(!inlined.contains("auth-user-pass creds.txt"));
        assert!(inlined.contains("remote 198.51.100.7 1194"));
        // A missing reference is kept so the core can report it.
        let missing = inline_openvpn_auth_refs("client\nauth-user-pass absent.txt\n", &entries);
        assert!(missing.contains("auth-user-pass absent.txt"));
    }

    #[test]
    fn asks_for_credentials_only_when_nothing_is_available() {
        let directive = "client\nauth-user-pass\nremote 198.51.100.7 1194\n";

        // Saved credentials mean the dialog is not needed.
        assert!(!openvpn_needs_auth(&openvpn_profile(
            directive,
            Some("bamdad"),
            Some("secret")
        )));

        // A missing half still needs the prompt.
        assert!(openvpn_needs_auth(&openvpn_profile(
            directive,
            Some("bamdad"),
            None
        )));
        assert!(openvpn_needs_auth(&openvpn_profile(
            directive,
            None,
            Some("secret")
        )));
        assert!(openvpn_needs_auth(&openvpn_profile(directive, None, None)));

        // An inline block already carries them.
        assert!(!openvpn_needs_auth(&openvpn_profile(
            "<auth-user-pass>\nbamdad\nsecret\n</auth-user-pass>",
            None,
            None
        )));

        // No directive at all: nothing to prompt for.
        assert!(!openvpn_needs_auth(&openvpn_profile(
            "client\nremote 198.51.100.7 1194\n",
            None,
            None
        )));

        // The prompt only applies to OpenVPN profiles.
        let mut proxy = openvpn_profile(directive, None, None);
        proxy.transport = bamdad_core::Transport::Proxy;
        assert!(!openvpn_needs_auth(&proxy));
    }

    #[test]
    fn subscription_titles_decode_and_skip_generic_names() {
        assert_eq!(
            super::subscription_title("base64:TXkgUHJvdmlkZXI="),
            Some("My Provider".to_string())
        );
        assert_eq!(
            super::subscription_title("Plain title"),
            Some("Plain title".to_string())
        );
        // The common provider header decodes to the generic word "Subscription".
        assert_eq!(super::subscription_title("base64:U3Vic2NyaXB0aW9u"), None);
        assert_eq!(super::subscription_title("base64:!!!"), None);
    }

    #[test]
    fn parses_plain_and_approximate_latency() {
        assert_eq!(super::latency_ms("120 ms"), Some(120));
        assert_eq!(super::latency_ms("≈ 120 ms"), Some(120));
        assert_eq!(super::latency_ms("—"), None);
        assert_eq!(super::latency_ms("…"), None);
        assert_eq!(super::latency_ms("timeout"), None);
    }

    #[test]
    fn busy_hold_only_enforces_a_visible_click_floor() {
        let hold = super::busy_hold_remaining(Duration::from_millis(100));
        assert_eq!(hold, Duration::from_millis(350));
        assert!(super::busy_hold_remaining(Duration::from_millis(450)).is_zero());
        assert!(super::busy_hold_remaining(Duration::from_millis(900)).is_zero());
    }

    #[test]
    fn endpoint_dns_cache_entries_respect_ttl_and_family_order() {
        let entry = super::EndpointDnsEntry {
            host: "Vpn.Example.COM".into(),
            port: 443,
            addresses: vec![
                "2001:db8::1".to_string(),
                "203.0.113.7".to_string(),
                "not-an-ip".to_string(),
            ],
            resolved_at: 1_000,
        };
        assert_eq!(
            super::endpoint_dns_cache_key("  VPN.Example.com. "),
            "vpn.example.com"
        );
        assert!(super::endpoint_dns_entry_fresh(&entry, 1_599, 600));
        assert!(!super::endpoint_dns_entry_fresh(&entry, 1_601, 600));
        assert!(!super::endpoint_dns_entry_fresh(&entry, 999, 600));
        assert!(!super::endpoint_dns_entry_fresh(&entry, 1_001, 0));
        let addresses = super::parse_cached_addresses(&entry);
        assert_eq!(addresses.len(), 2);
        assert_eq!(
            super::preferred_endpoint_ip(&addresses),
            Some("203.0.113.7".parse().unwrap())
        );
    }

    #[test]
    fn cached_endpoint_bypasses_skip_dns_wait_and_expire() {
        let host = "cache-test.invalid";
        let key = super::endpoint_dns_cache_key(host);
        let mut profile = config::default_profile();
        profile.address = host.to_string();
        profile.port = 443;
        let insert = |resolved_at: u64| {
            let mut guard = super::ENDPOINT_DNS_STATE.lock().unwrap();
            let state = guard.get_or_insert_with(Default::default);
            state.entries.insert(
                key.clone(),
                super::EndpointDnsEntry {
                    host: key.clone(),
                    port: 443,
                    addresses: vec!["203.0.113.7".to_string()],
                    resolved_at,
                },
            );
        };
        insert(super::now_unix_secs());
        let bypass =
            super::profile_endpoint_bypasses(&[profile.clone()], Duration::from_millis(50));
        assert_eq!(bypass, vec!["203.0.113.7/32".to_string()]);

        insert(0);
        let bypass = super::profile_endpoint_bypasses(&[profile], Duration::from_millis(50));
        assert!(bypass.is_empty());
        if let Ok(mut guard) = super::ENDPOINT_DNS_STATE.lock() {
            if let Some(state) = guard.as_mut() {
                state.entries.remove(&key);
            }
        }
    }

    #[test]
    fn reconnect_policy_backs_off_and_respects_user_actions() {
        assert_eq!(reconnect_delay(1, 30, 0).as_secs(), 1);
        assert_eq!(reconnect_delay(2, 30, 0).as_secs(), 2);
        assert_eq!(reconnect_delay(3, 30, 0).as_secs(), 4);
        assert_eq!(reconnect_delay(4, 30, 0).as_secs(), 8);
        assert_eq!(reconnect_delay(5, 30, 0).as_secs(), 16);
        assert_eq!(reconnect_delay(6, 30, 0).as_secs(), 30);
        assert_eq!(reconnect_delay(10, 30, 0).as_secs(), 30);
        let jittered = reconnect_delay(1, 30, 200);
        assert!(jittered >= Duration::from_millis(1000));
        assert!(jittered < Duration::from_millis(1250));
        let limit = config::DEFAULT_RECONNECT_ATTEMPTS;
        assert!(limit >= 30);
        assert!(should_schedule_reconnect(true, true, false, 0, limit));
        assert!(should_schedule_reconnect(
            true,
            true,
            false,
            limit - 1,
            limit
        ));
        assert!(!should_schedule_reconnect(true, true, false, limit, limit));
        assert!(should_schedule_reconnect(true, true, false, 1_000, 0));
        assert!(!should_schedule_reconnect(false, true, false, 0, limit));
        assert!(!should_schedule_reconnect(true, false, false, 0, limit));
        assert!(!should_schedule_reconnect(true, true, true, 0, limit));
    }

    #[test]
    fn permanent_errors_are_not_retried() {
        assert!(error_is_permanent("authentication failed"));
        assert!(error_is_permanent("client certificate unavailable"));
        assert!(error_is_permanent("invalid profile"));
        assert!(!error_is_permanent(
            "core exited unexpectedly (exit status: 1)"
        ));
        assert!(!error_is_permanent("OpenVPN connection lost"));
        assert!(!error_is_permanent("WireGuard handshake timed out"));
    }

    #[test]
    fn waiting_for_network_does_not_consume_attempts() {
        let state = super::ReconnectState::new();
        state.begin_user_attempt();
        let (attempt, epoch) = state.start_next(true, false, 30).unwrap();
        assert_eq!(attempt, 1);
        assert!(state.defer_attempt(epoch));
        assert_eq!(state.attempts(), 0);
        assert!(state.is_waiting());
        assert!(!state.is_active());
        let (attempt, _) = state.start_next(true, false, 30).unwrap();
        assert_eq!(attempt, 1);
        assert!(!state.is_waiting());
        state.on_connected();
        assert!(state.is_stable_epoch(state.epoch()));
        state.mark_stable();
        assert_eq!(state.attempts(), 0);
    }

    #[test]
    fn reconnect_state_tracks_attempts_and_invalidates_cancelled_timers() {
        let state = super::ReconnectState::new();
        state.begin_user_attempt();
        assert!(state.wants_connection());
        assert!(!state.is_active());
        assert!(state.start_next(false, false, 30).is_none());

        let (attempt, epoch) = state.start_next(true, false, 30).unwrap();
        assert_eq!(attempt, 1);
        assert!(state.is_active());
        assert!(state.is_current_attempt(epoch));

        let (attempt, next_epoch) = state.start_next(true, false, 30).unwrap();
        assert_eq!(attempt, 2);
        assert!(!state.is_current_attempt(epoch));
        assert!(state.is_current_attempt(next_epoch));

        state.on_connected();
        // Connected alone does not clear the attempt budget; only a stable
        // 30-second connection does.
        assert_eq!(state.attempts(), 2);
        state.mark_stable();
        assert_eq!(state.attempts(), 0);
        assert!(!state.is_active());

        let (_, stale_epoch) = state.start_next(true, false, 30).unwrap();
        state.cancel();
        assert!(!state.wants_connection());
        assert!(!state.is_current_attempt(stale_epoch));
        assert!(state.start_next(true, false, 30).is_none());
    }

    #[test]
    fn native_exit_rejects_physical_and_private_addresses() {
        use std::net::IpAddr;
        let public: IpAddr = "8.8.8.8".parse().unwrap();
        let private: IpAddr = "192.168.1.10".parse().unwrap();
        assert_eq!(super::native_exit_candidate(Some(public), ""), Some(public));
        assert_eq!(super::native_exit_candidate(Some(public), "8.8.8.8"), None);
        assert_eq!(super::native_exit_candidate(Some(private), ""), None);
        assert_eq!(super::native_exit_candidate(None, ""), None);
    }

    #[cfg(not(target_os = "android"))]
    #[test]
    fn native_openvpn_remote_hostnames_resolve_before_tunnel_dns() {
        let raw = "client\ndev tun\nremote vpn.example.com 1194 udp\n\
                   remote 203.0.113.9 443 tcp\nremote backup.example\n";
        let (rewritten, bypasses) =
            super::rewrite_openvpn_remote_hosts(raw, &|host, _port| match host {
                "vpn.example.com" => vec![
                    "2001:db8::7".parse().unwrap(),
                    "203.0.113.7".parse().unwrap(),
                ],
                "backup.example" => vec!["203.0.113.8".parse().unwrap()],
                _ => Vec::new(),
            });
        assert!(rewritten.contains("remote 203.0.113.7 1194 udp\n"));
        assert!(rewritten.contains("remote 2001:db8::7 1194 udp\n"));
        assert!(rewritten.contains("remote 203.0.113.9 443 tcp\n"));
        assert!(rewritten.contains("remote 203.0.113.8 1194\n"));
        assert!(bypasses.contains(&"203.0.113.7/32".to_string()));
        assert!(bypasses.contains(&"2001:db8::7/128".to_string()));
        assert!(bypasses.contains(&"203.0.113.8/32".to_string()));
    }

    #[cfg(not(target_os = "android"))]
    #[test]
    fn desktop_wireguard_sidecar_args_pass_custom_dns() {
        let mut settings = bamdad_core::config::AppSettings::default();
        let args = super::desktop_wireguard_sidecar_args(&settings, 9900);
        assert!(!args.iter().any(|arg| arg == "--dns"));
        settings.custom_dns = " 9.9.9.9, 1.1.1.1 ".to_string();
        let args = super::desktop_wireguard_sidecar_args(&settings, 9900);
        let index = args.iter().position(|arg| arg == "--dns").unwrap();
        assert_eq!(args[index + 1], "9.9.9.9,1.1.1.1");
    }

    #[cfg(not(target_os = "android"))]
    #[test]
    fn desktop_verification_parses_actual_tun_addresses_and_split_routes() {
        let (v4, v6) = super::parse_native_openvpn_addresses(
            "replace-addr 10.8.0.2/24 10.8.0.1\nreplace-addr fd00::2/64 fd00::1\n",
        );
        assert_eq!(v4, "10.8.0.2".parse::<std::net::IpAddr>().unwrap());
        assert_eq!(v6, "fd00::2".parse::<std::net::IpAddr>().unwrap());
        let (default_v4, default_v6) = super::parse_native_openvpn_addresses("mtu 1400\n");
        assert_eq!(
            default_v4,
            std::net::IpAddr::V4(crate::desktop_tun::TUN_ADDRESS_V4)
        );
        assert_eq!(
            default_v6,
            std::net::IpAddr::V6(crate::desktop_tun::TUN_ADDRESS_V6)
        );
        assert_eq!(
            super::parse_ipv4_route_target("203.0.113.0/24").unwrap(),
            "203.0.113.1".parse::<std::net::Ipv4Addr>().unwrap()
        );
        assert_eq!(
            super::parse_ipv4_route_target("10.0.0.7/32").unwrap(),
            "10.0.0.7".parse::<std::net::Ipv4Addr>().unwrap()
        );
        assert_eq!(
            super::parse_ipv6_route_target("2001:db8::/32").unwrap(),
            "2001:db8::1".parse::<std::net::Ipv6Addr>().unwrap()
        );
        assert!(super::parse_ipv4_route_target("203.0.113.0").is_err());
        let installed = super::parse_installed_split_routes(
            "default=default via 192.0.2.1 dev eth0\n\
             bypass=203.0.113.9/32\n\
             route=198.51.100.0/25\n\
             route=198.51.100.128/25\n\
             route=bypass:203.0.113.0/24|eth0|192.0.2.1\n",
        );
        assert_eq!(
            installed,
            vec![
                "198.51.100.0/25".to_string(),
                "198.51.100.128/25".to_string()
            ]
        );
        assert!(super::ensure_split_routes_effective(&installed).is_ok());
        let all_bypassed = super::parse_installed_split_routes(
            "default=default via 192.0.2.1 dev eth0\nbypass=198.51.100.0/24\n",
        );
        assert!(all_bypassed.is_empty());
        assert!(super::ensure_split_routes_effective(&all_bypassed).is_err());
        assert!(super::should_keep_desktop_tunnel_on_stop(true, true, false));
        assert!(!super::should_keep_desktop_tunnel_on_stop(
            false, true, false
        ));
        assert!(!super::should_keep_desktop_tunnel_on_stop(
            true, false, false
        ));
        assert!(!super::should_keep_desktop_tunnel_on_stop(true, true, true));
    }

    #[test]
    fn masks_exit_addresses() {
        assert_eq!(mask_ipv4("1.2.3.4"), "1.2.3.***");
        assert_eq!(mask_ipv4(""), "");
        assert_eq!(
            mask_ipv6("2a01:5ec0:1003:8a2e:3c1d:7f2a:9b4e:1f07"),
            "2a01:5ec0:1003:***"
        );
        assert_eq!(mask_ipv6("2001:db8::1"), "2001:db8::***");
        assert_eq!(mask_ipv6(""), "");
    }
}

/// Debug-only Android e2e hook: select a seeded profile and start it through
/// the same Slint callbacks a tap uses.
pub fn e2e_connect(id: String) {
    let weak = CURRENT_UI.lock().unwrap().clone();
    if let Some(weak) = weak {
        let _ = slint::invoke_from_event_loop(move || {
            if let Some(ui) = weak.upgrade() {
                ui.invoke_select_profile(id.into());
                ui.invoke_toggle_connect();
            }
        });
    }
}

/// Debug-only Android e2e hook: disconnect if anything is running.
pub fn e2e_disconnect() {
    let weak = CURRENT_UI.lock().unwrap().clone();
    if let Some(weak) = weak {
        let _ = slint::invoke_from_event_loop(move || {
            if let Some(ui) = weak.upgrade() {
                if ui.get_connected() || ui.get_busy() {
                    ui.invoke_toggle_connect();
                }
            }
        });
    }
}

/// Debug-only Android smoke hook: confirm whichever warning dialog is open
/// through the same Slint callback the primary button invokes.
pub fn debug_confirm_warning() {
    let weak = CURRENT_UI.lock().unwrap().clone();
    if let Some(weak) = weak {
        let _ = slint::invoke_from_event_loop(move || {
            if let Some(ui) = weak.upgrade() {
                log_backup_event(&format!(
                    "backup import: debug confirm warn_open={}",
                    ui.get_warn_open()
                ));
                ui.invoke_warn_confirm();
            }
        });
    }
}
