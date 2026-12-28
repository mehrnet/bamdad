//! Bamdad Slint application.
//!
//! This crate is both a desktop binary (`bamdad`) and an Android `cdylib`
//! (`bamdad_app`). The Slint UI and controller are shared; only the entry point
//! and the platform data/core paths differ.

use slint::ComponentHandle;

#[cfg(target_os = "android")]
mod android_session;
mod backup;
mod connection;
pub mod controller;
pub(crate) mod country;
pub(crate) mod country_coords;
pub(crate) mod country_names;
#[cfg(not(target_os = "android"))]
mod desktop_tun;
mod flags;
pub(crate) mod globe;
mod i18n;
mod licenses;
mod persist;
#[cfg(target_os = "android")]
mod tunnel;
#[cfg(not(target_os = "android"))]
mod updater;

slint::include_modules!();

#[cfg(target_os = "android")]
static KILL_SWITCH_GENERATION: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

#[cfg(target_os = "android")]
pub(crate) fn kill_switch_generation() -> u64 {
    KILL_SWITCH_GENERATION.load(std::sync::atomic::Ordering::SeqCst)
}

pub(crate) fn register_bundled_fonts() {
    use slint::fontique_011::fontique;

    /// Register a bundled family only when our in-memory copy is not already
    /// present. Checking the family name alone is not enough: Android and
    /// some desktop systems expose a system family with the same name, but the
    /// text renderer may not be able to load it (or may not render its color
    /// bitmap glyphs). Memory sources are the copies registered here.
    fn bundled_family(
        collection: &mut fontique::Collection,
        family_name: &str,
        files: &[&[u8]],
    ) -> Vec<fontique::FamilyId> {
        let already_registered = collection
            .family_by_name(family_name)
            .is_some_and(|family| {
                family
                    .fonts()
                    .iter()
                    .filter(|font| matches!(font.source().kind(), fontique::SourceKind::Memory(_)))
                    .count()
                    >= files.len()
            });
        if already_registered {
            return collection.family_id(family_name).into_iter().collect();
        }

        let mut families = Vec::new();
        for bytes in files {
            let blob = fontique::Blob::new(std::sync::Arc::new((*bytes).to_vec()));
            families.extend(
                collection
                    .register_fonts(
                        blob,
                        Some(fontique::FontInfoOverride {
                            family_name: Some(family_name),
                            ..Default::default()
                        }),
                    )
                    .into_iter()
                    .map(|family| family.0),
            );
        }
        families.sort_unstable();
        families.dedup();
        if families.is_empty() {
            families.extend(collection.family_id(family_name));
        }
        families
    }

    let mut collection = slint::fontique_011::shared_collection();

    // Desktop Slint renders with FemtoVG or the software renderer, which draw
    // vector outlines and cannot rasterize Noto Color Emoji's CBDT bitmaps.
    // Noto Emoji has the same emoji and regional-indicator flag ligatures as
    // outline glyphs, so flags render consistently everywhere. Android's Skia
    // renderer supports color emoji, so keep the bundled color font there.
    #[cfg(target_os = "android")]
    let (emoji_family, emoji_bytes): (&str, &[u8]) = (
        "Noto Color Emoji",
        include_bytes!("../assets/NotoColorEmoji.ttf"),
    );
    #[cfg(not(target_os = "android"))]
    let (emoji_family, emoji_bytes): (&str, &[u8]) =
        ("Noto Emoji", include_bytes!("../assets/NotoEmoji.ttf"));
    let emoji = bundled_family(&mut collection, emoji_family, &[emoji_bytes]);

    // Farsi/Arabic names use Vazirmatn as their primary family and fallback;
    // the bundle keeps them independent of the system font lookup.
    let arabic_regular: &[u8] = include_bytes!("../assets/Vazirmatn-Regular.ttf");
    let arabic_semibold: &[u8] = include_bytes!("../assets/Vazirmatn-SemiBold.ttf");
    let arabic = bundled_family(
        &mut collection,
        "Vazirmatn",
        &[arabic_regular, arabic_semibold],
    );

    // Stylised provider names use mathematical alphanumerics (for example
    // "𝔾𝔼ℝ𝕄𝔸ℕ𝕐"), which the UI font does not cover.
    let math = bundled_family(
        &mut collection,
        "Noto Sans Math",
        &[include_bytes!("../assets/NotoSansMath-Regular.ttf")],
    );

    if !emoji.is_empty() {
        collection.set_generic_families(fontique::GenericFamily::Emoji, emoji.iter().copied());
        collection.set_fallbacks(
            fontique::FallbackKey::new(fontique::Script::from_bytes(*b"Zsye"), None),
            emoji.iter().copied(),
        );
    }

    // Common-script symbols include both emoji flags and mathematical
    // alphanumerics. Keep emoji first so regional-indicator pairs shape as
    // flags before the math font is considered.
    let mut common: Vec<_> = emoji.iter().chain(math.iter()).copied().collect();
    common.sort_unstable();
    common.dedup();
    if !common.is_empty() {
        collection.set_fallbacks(
            fontique::FallbackKey::new(fontique::Script::from_bytes(*b"Zyyy"), None),
            common.iter().copied(),
        );
    }
    if !math.is_empty() {
        collection.set_fallbacks(
            fontique::FallbackKey::new(fontique::Script::from_bytes(*b"Zmth"), None),
            math.iter().copied(),
        );
    }
    if !arabic.is_empty() {
        collection.set_fallbacks(
            fontique::FallbackKey::new(fontique::Script::from_bytes(*b"Arab"), None),
            arabic.iter().copied(),
        );
        collection.set_fallbacks(
            fontique::FallbackKey::new(fontique::Script::from_bytes(*b"Zinh"), None),
            arabic.iter().copied(),
        );
    }
}

pub(crate) fn build_runtime() -> anyhow::Result<tokio::runtime::Runtime> {
    Ok(tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()?)
}

#[cfg(not(target_os = "android"))]
fn run_ui(ui: AppWindow, runtime: tokio::runtime::Runtime) -> anyhow::Result<()> {
    let (event_tx, event_rx) = std::sync::mpsc::channel();
    start_desktop_network_watch(event_tx.clone());
    let _guard = runtime.enter();
    let engine = bamdad_core::engine::spawn(event_tx);
    drop(_guard);

    controller::init(&ui, engine.clone(), runtime.handle().clone(), event_rx);
    configure_window(&ui);

    ui.run()?;

    // Clean shutdown: stop the child, restore the OS proxy/VPN, drain the runtime.
    controller::cancel_reconnect();
    persist::flush();
    engine.stop();
    stop_android_vpn();
    let _ = bamdad_core::system_proxy::disable();
    std::thread::sleep(std::time::Duration::from_millis(250));
    runtime.shutdown_timeout(std::time::Duration::from_secs(2));
    Ok(())
}

#[cfg(not(target_os = "android"))]
fn udp_source_for(target: &str) -> Option<std::net::IpAddr> {
    let bind = if target.starts_with('[') {
        "[::]:0"
    } else {
        "0.0.0.0:0"
    };
    let socket = std::net::UdpSocket::bind(bind).ok()?;
    socket.connect(target).ok()?;
    let source = socket.local_addr().ok()?.ip();
    if source.is_unspecified() || source.is_loopback() {
        None
    } else {
        Some(source)
    }
}

#[cfg(not(target_os = "android"))]
fn bypass_probe_target(cidr: &str) -> Option<String> {
    use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
    let (address, prefix) = cidr.trim().split_once('/')?;
    let prefix: u32 = prefix.trim().parse().ok()?;
    match address.trim().parse::<IpAddr>().ok()? {
        IpAddr::V4(ip) => {
            if prefix > 32 {
                return None;
            }
            let mask = if prefix == 0 {
                0
            } else {
                u32::MAX << (32 - prefix)
            };
            let network = u32::from(ip) & mask;
            let target = if prefix < 31 { network | 1 } else { network };
            Some(format!("{}:80", Ipv4Addr::from(target)))
        }
        IpAddr::V6(ip) => {
            if prefix > 128 {
                return None;
            }
            let mask = if prefix == 0 {
                0
            } else {
                u128::MAX << (128 - prefix)
            };
            let network = u128::from(ip) & mask;
            let target = if prefix < 127 { network | 1 } else { network };
            Some(format!("[{}]:80", Ipv6Addr::from(target)))
        }
    }
}

#[cfg(not(target_os = "android"))]
fn desktop_network_available() -> bool {
    let tunnel_active = crate::desktop_tun::active();
    let tunnel_v4 = std::net::IpAddr::V4(crate::desktop_tun::TUN_ADDRESS_V4);
    let tunnel_v6 = std::net::IpAddr::V6(crate::desktop_tun::TUN_ADDRESS_V6);
    let usable = |source: std::net::IpAddr| {
        !source.is_unspecified()
            && !source.is_loopback()
            && !(tunnel_active && (source == tunnel_v4 || source == tunnel_v6))
    };
    if let Some(source) = udp_source_for("1.1.1.1:80") {
        if usable(source) {
            return true;
        }
    }
    if let Some(source) = udp_source_for("[2606:4700:4700::1111]:80") {
        if usable(source) {
            return true;
        }
    }
    if tunnel_active {
        // A full tunnel owns the default route; route lookups to public
        // addresses select the TUN source even when the physical link is gone.
        // The helper's bypass routes stay on the physical interface, so their
        // source is the truthful online signal while the tunnel is up.
        let state = bamdad_core::paths::run_dir().join("tun.state");
        if let Ok(text) = std::fs::read_to_string(state) {
            for line in text.lines() {
                let Some(cidr) = line.strip_prefix("bypass=") else {
                    continue;
                };
                let Some(target) = bypass_probe_target(cidr) else {
                    continue;
                };
                if let Some(source) = udp_source_for(&target) {
                    if usable(source) {
                        return true;
                    }
                }
            }
        }
    }
    false
}

#[cfg(not(target_os = "android"))]
fn start_desktop_network_watch(tx: std::sync::mpsc::Sender<bamdad_core::EngineEvent>) {
    let mut last = desktop_network_available();
    let _ = tx.send(bamdad_core::EngineEvent::NetworkAvailable(last));
    std::thread::spawn(move || loop {
        std::thread::sleep(std::time::Duration::from_secs(1));
        let online = desktop_network_available();
        if online == last {
            continue;
        }
        last = online;
        if tx
            .send(bamdad_core::EngineEvent::NetworkAvailable(online))
            .is_err()
        {
            break;
        }
    });
}

#[cfg(target_os = "android")]
fn start_desktop_network_watch(_tx: std::sync::mpsc::Sender<bamdad_core::EngineEvent>) {}

pub(crate) fn network_available() -> bool {
    #[cfg(target_os = "android")]
    {
        android::network_available()
    }
    #[cfg(not(target_os = "android"))]
    {
        desktop_network_available()
    }
}

/// Window shape and repaint guards for desktop.
///
/// Slint's frameless window keeps a GL surface whose size can lag a live
/// resize on some Windows drivers, which paints stale content in the newly
/// exposed area. Two cheap guards: start at a size that fits the screen (an
/// oversized initial window is the common trigger) and ask for a redraw when
/// the window size changes.
#[cfg(not(target_os = "android"))]
fn configure_window(ui: &AppWindow) {
    #[cfg(windows)]
    {
        if let Some((width, height)) = windows_window_size() {
            ui.window()
                .set_size(slint::PhysicalSize::new(width, height));
        }
    }

    let weak = ui.as_weak();
    let last = std::cell::Cell::new(ui.window().size());
    let timer = slint::Timer::default();
    timer.start(
        slint::TimerMode::Repeated,
        std::time::Duration::from_millis(200),
        move || {
            let Some(ui) = weak.upgrade() else { return };
            let size = ui.window().size();
            if size != last.get() {
                last.set(size);
                ui.window().request_redraw();
            }
        },
    );
    // The timer must outlive `run()`; the app owns it for its whole lifetime.
    std::mem::forget(timer);

    // Slint's `no-frame` is applied when the window is shown, but on Windows
    // a persisted frame switch can leave the native caption behind. Check the
    // real Win32 style after the first frame is presented and remove/add the
    // decorations only when they actually disagree. A conditional change
    // avoids the redundant DWM resize that caused the stale custom-frame
    // paint, and guarantees the title bar (and its second close button) is
    // gone before the user sees the workspace.
    #[cfg(windows)]
    {
        let weak = ui.as_weak();
        let frame_timer = slint::Timer::default();
        frame_timer.start(
            slint::TimerMode::SingleShot,
            std::time::Duration::from_millis(150),
            move || {
                if let Some(ui) = weak.upgrade() {
                    apply_window_decorations(&ui, ui.get_custom_csd());
                }
            },
        );
        std::mem::forget(frame_timer);
    }
}

/// Applies the native window frame on Windows. Live switching uses the winit
/// window directly so the frame and the in-app controls can never disagree.
/// Returns false before the native window exists.
#[cfg(windows)]
fn app_hwnd() -> Option<windows_sys::Win32::Foundation::HWND> {
    use windows_sys::Win32::UI::WindowsAndMessaging::{FindWindowW, GetWindowThreadProcessId};

    // Slint owns exactly one top-level window, titled "Bamdad". Looking it up
    // by title avoids depending on winit's optional raw-window-handle feature.
    let title: Vec<u16> = "Bamdad\0".encode_utf16().collect();
    let hwnd = unsafe { FindWindowW(std::ptr::null(), title.as_ptr()) };
    if hwnd.is_null() {
        return None;
    }
    let mut pid = 0u32;
    unsafe { GetWindowThreadProcessId(hwnd, &mut pid) };
    (pid == std::process::id()).then_some(hwnd)
}

/// Applies the native window frame on Windows. Live switching uses the winit
/// window directly so the frame and the in-app controls can never disagree.
/// Returns false before the native window exists.
#[cfg(windows)]
pub(crate) fn apply_window_decorations(ui: &AppWindow, custom: bool) -> bool {
    use slint::winit_030::WinitWindowAccessor;
    use windows_sys::Win32::UI::WindowsAndMessaging::{GetWindowLongW, GWL_STYLE, WS_CAPTION};

    let Some(hwnd) = app_hwnd() else {
        return false;
    };
    let style = unsafe { GetWindowLongW(hwnd, GWL_STYLE) };
    let frameless = style & WS_CAPTION as i32 == 0;
    // Slint may already have honored `no-frame`; touching the style again is
    // what leaves a stale client surface on some Windows GL drivers.
    if frameless == custom {
        return true;
    }
    let applied = ui
        .window()
        .with_winit_window(|winit_window| winit_window.set_decorations(!custom))
        .is_some();
    if applied {
        nudge_window_surface(ui);
    }
    applied
}

/// A decoration change resizes the client area behind Slint's back. Some
/// Windows GL drivers keep the old surface size and paint stale content, so
/// resize by one pixel and back after winit/DWM has processed the style.
#[cfg(windows)]
fn nudge_window_surface(ui: &AppWindow) {
    let weak = ui.as_weak();
    let size = ui.window().size();
    let timer = slint::Timer::default();
    timer.start(
        slint::TimerMode::SingleShot,
        std::time::Duration::from_millis(60),
        move || {
            let Some(ui) = weak.upgrade() else { return };
            ui.window()
                .set_size(slint::PhysicalSize::new(size.width + 1, size.height));
            let weak = ui.as_weak();
            let timer = slint::Timer::default();
            timer.start(
                slint::TimerMode::SingleShot,
                std::time::Duration::from_millis(40),
                move || {
                    if let Some(ui) = weak.upgrade() {
                        ui.window().set_size(size);
                        ui.window().request_redraw();
                    }
                },
            );
            std::mem::forget(timer);
        },
    );
    std::mem::forget(timer);
}

#[cfg(not(windows))]
pub(crate) fn apply_window_decorations(_ui: &AppWindow, _custom: bool) -> bool {
    true
}

#[cfg(windows)]
fn windows_window_size() -> Option<(u32, u32)> {
    use windows_sys::Win32::UI::WindowsAndMessaging::{GetSystemMetrics, SM_CXSCREEN, SM_CYSCREEN};
    let (screen_width, screen_height) =
        unsafe { (GetSystemMetrics(SM_CXSCREEN), GetSystemMetrics(SM_CYSCREEN)) };
    if screen_width <= 0 || screen_height <= 0 {
        return None;
    }
    // Leave room for the taskbar and window borders, and keep the design's
    // comfortable minimum on large displays.
    let width = ((screen_width as f32) * 0.92) as u32;
    let height = ((screen_height as f32) * 0.90) as u32;
    Some((width.clamp(900, 1440), height.clamp(600, 950)))
}

/// Writes panics to `<data>/crash.log` so a user can attach them to the
/// opt-in diagnostics export after a crash. The default hook still prints to
/// the console/logcat.
fn install_crash_log() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        let default = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            let path = bamdad_core::paths::data_dir().join("crash.log");
            if let Some(dir) = path.parent() {
                let _ = std::fs::create_dir_all(dir);
            }
            let stamp = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|duration| duration.as_secs())
                .unwrap_or(0);
            let thread = std::thread::current();
            let thread = thread.name().unwrap_or("unnamed");
            let mut text = format!("[{stamp}] panic on {thread}: {info}\n");
            text.push_str(&format!(
                "{}\n\n",
                std::backtrace::Backtrace::force_capture()
            ));
            // Keep the newest half so a repeated panic cannot grow the file
            // without bound. The diagnostics view shows both ends.
            if let Ok(meta) = std::fs::metadata(&path) {
                if meta.len() > 512 * 1024 {
                    if let Ok(old) = std::fs::read_to_string(&path) {
                        let half = old.len() / 2;
                        let keep_from = old
                            .char_indices()
                            .map(|(index, _)| index)
                            .find(|index| *index >= half)
                            .unwrap_or(old.len());
                        let _ = std::fs::write(&path, &old[keep_from..]);
                    }
                }
            }
            if let Ok(mut file) = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(&path)
            {
                use std::io::Write;
                let _ = file.write_all(text.as_bytes());
            }
            default(info);
        }));
    });
}

pub fn run() -> anyhow::Result<()> {
    if std::env::args().any(|arg| arg == "--version" || arg == "-V") {
        println!("bamdad {}", env!("CARGO_PKG_VERSION"));
        return Ok(());
    }

    #[cfg(not(target_os = "android"))]
    if let (Ok(asset), Ok(version)) = (
        std::env::var("BAMDAD_E2E_UPDATE_ASSET"),
        std::env::var("BAMDAD_E2E_UPDATE_VERSION"),
    ) {
        // Test-only handoff entry point used by the self-update e2e workflow.
        // The variables are removed so the detached helper's relaunched app
        // starts normally instead of applying the update a second time.
        std::env::remove_var("BAMDAD_E2E_UPDATE_ASSET");
        std::env::remove_var("BAMDAD_E2E_UPDATE_VERSION");
        match updater::apply(std::path::Path::new(&asset), version.trim()) {
            Ok(message) => println!("{message}"),
            Err(error) => {
                eprintln!("{error}");
                std::process::exit(1);
            }
        }
        return Ok(());
    }
    // The helper inherits this variable and spools the relaunched test binary
    // without opening a window or requiring a display.
    if std::env::var("BAMDAD_E2E_EXIT_IMMEDIATELY").is_ok() {
        return Ok(());
    }

    install_crash_log();
    bamdad_core::paths::ensure_layout()?;
    // A previous run may have crashed after enabling the OS proxy. Clear any
    // stale setting before the new session starts; a clean connection will
    // enable it again if the user asked for it.
    #[cfg(not(target_os = "android"))]
    let _ = bamdad_core::system_proxy::disable();
    register_bundled_fonts();
    let ui = AppWindow::new()?;
    #[cfg(target_os = "android")]
    {
        android_session::run(ui)
    }
    #[cfg(not(target_os = "android"))]
    {
        let runtime = build_runtime()?;
        run_ui(ui, runtime)
    }
}

// ---------------------------------------------------------------------------
// Android entry point
// ---------------------------------------------------------------------------

#[cfg(target_os = "android")]
mod android {
    use super::*;
    use std::ffi::c_void;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicPtr, Ordering};
    use std::sync::Mutex;

    use jni::objects::{JClass, JObject, JString, JValue};
    use jni::signature::{Primitive, ReturnType};
    use jni::sys::jclass;

    use std::sync::atomic::AtomicU8;

    use bamdad_core::engine::EngineEvent;

    static JAVA_VM: AtomicPtr<c_void> = AtomicPtr::new(std::ptr::null_mut());
    static ACTIVITY_CLASS: Mutex<Option<jni::objects::GlobalRef>> = Mutex::new(None);
    static LAST_NATIVE_STATE: AtomicU8 = AtomicU8::new(255);
    static LAST_NATIVE_LOCAL: Mutex<String> = Mutex::new(String::new());

    fn cache_activity_class(app: &slint::android::AndroidApp) {
        let vm = JAVA_VM.load(Ordering::Acquire);
        if vm.is_null() {
            return;
        }
        // SAFETY: the VM pointer comes from AndroidApp and stays valid for the
        // lifetime of the process.
        let Ok(vm) = (unsafe { jni::JavaVM::from_raw(vm.cast::<jni::sys::JavaVM>()) }) else {
            return;
        };
        let Ok(mut env) = vm.attach_current_thread() else {
            return;
        };
        // SAFETY: activity_as_ptr is a valid JNI local reference for this call.
        let activity = unsafe { JObject::from_raw(app.activity_as_ptr() as jni::sys::jobject) };
        let Ok(class) = env.get_object_class(&activity) else {
            return;
        };
        register_tunnel_natives(&mut env, &class);
        bamdad_core::probe::set_socket_protector(bind_socket_to_physical_network);
        let Ok(global) = env.new_global_ref(&class) else {
            return;
        };
        if let Ok(mut slot) = ACTIVITY_CLASS.lock() {
            *slot = Some(global);
        }
    }

    /// Register the reverse (Kotlin -> Rust) tunnel entry points on the
    /// activity class. Registering against the already-loaded class object
    /// avoids the classloader mismatch that plain JNI exports run into with
    /// NativeActivity.
    /// Bind a probe socket to the device's physical network so latency checks
    /// stay off the active VPN. Returns false when no binding is possible.
    fn bind_socket_to_physical_network(fd: i32) -> bool {
        with_activity(|env, class| {
            let method_id = env
                .get_static_method_id(class, "bindSocketToPhysicalNetwork", "(I)Z")
                .ok()?;
            let args = [JValue::Int(fd).as_jni()];
            // SAFETY: method_id was resolved from this exact jclass.
            let value = unsafe {
                env.call_static_method_unchecked(
                    class,
                    method_id,
                    ReturnType::Primitive(Primitive::Boolean),
                    &args,
                )
                .ok()?
            };
            value.z().ok()
        })
        .unwrap_or(false)
    }

    fn register_tunnel_natives(env: &mut jni::JNIEnv, class: &JClass) {
        use jni::sys::{jboolean, jint, jlong};
        use jni::NativeMethod;
        use std::os::raw::c_void;

        extern "system" fn start(
            _env: jni::JNIEnv,
            _class: JClass,
            fd: jint,
            socks_port: jint,
            generation: jlong,
        ) -> jboolean {
            tunnel::start(fd, socks_port as u16, generation as u64) as jboolean
        }

        extern "system" fn stop(_env: jni::JNIEnv, _class: JClass) {
            tunnel::stop();
        }

        extern "system" fn native_log(mut env: jni::JNIEnv, _class: JClass, line: JString) {
            let Ok(line) = env.get_string(&line) else {
                return;
            };
            let line: String = line.into();
            for line in controller::throttle_native_log(line) {
                tunnel::emit_event(EngineEvent::Log {
                    stream: bamdad_core::engine::LogStream::App,
                    line,
                });
            }
        }

        extern "system" fn e2e_connect(mut env: jni::JNIEnv, _class: JClass, id: JString) {
            let Ok(id) = env.get_string(&id) else {
                return;
            };
            controller::e2e_connect(id.into());
        }

        extern "system" fn e2e_disconnect(_env: jni::JNIEnv, _class: JClass) {
            controller::e2e_disconnect();
        }

        extern "system" fn debug_confirm_warning(_env: jni::JNIEnv, _class: JClass) {
            controller::debug_confirm_warning();
        }

        extern "system" fn native_locale_changed(_env: jni::JNIEnv, _class: JClass) {
            controller::system_locale_changed();
        }

        extern "system" fn native_ui_resumed(_env: jni::JNIEnv, _class: JClass) {
            controller::android_ui_resumed();
        }

        extern "system" fn native_network_changed(
            _env: jni::JNIEnv,
            _class: JClass,
            online: jboolean,
        ) {
            tunnel::emit_event(EngineEvent::NetworkAvailable(online != 0));
        }

        extern "system" fn probe_native_smoke(
            mut env: jni::JNIEnv,
            _class: JClass,
            config: JString,
        ) -> jni::sys::jstring {
            let raw: String = env
                .get_string(&config)
                .map(|value| value.into())
                .unwrap_or_default();
            let result = controller::probe_native_for_smoke(&raw);
            let text = match result {
                Ok(ms) => format!("ok:{ms}"),
                Err(error) => format!("error:{error}"),
            };
            env.new_string(text)
                .map(|value| value.into_raw())
                .unwrap_or(std::ptr::null_mut())
        }

        extern "system" fn split_apps_selected(
            mut env: jni::JNIEnv,
            _class: JClass,
            csv: JString,
            details: JString,
        ) {
            let selected: String = env
                .get_string(&csv)
                .map(|value| value.into())
                .unwrap_or_default();
            let details: String = env
                .get_string(&details)
                .map(|value| value.into())
                .unwrap_or_default();
            controller::split_apps_selected(selected, details);
        }

        extern "system" fn native_vpn_revoked(
            mut env: jni::JNIEnv,
            _class: JClass,
            reason: JString,
        ) {
            let reason: String = env
                .get_string(&reason)
                .map(|value| value.into())
                .unwrap_or_default();
            controller::vpn_revoked(&reason);
        }

        extern "system" fn native_config_edited(
            mut env: jni::JNIEnv,
            _class: JClass,
            id: JString,
            text: JString,
        ) -> jboolean {
            let id: String = env
                .get_string(&id)
                .map(|value| value.into())
                .unwrap_or_default();
            let text: String = env
                .get_string(&text)
                .map(|value| value.into())
                .unwrap_or_default();
            controller::native_config_edited(id, text) as jboolean
        }

        extern "system" fn native_import_backup(
            mut env: jni::JNIEnv,
            _class: JClass,
            text: JString,
        ) {
            let text: String = match env.get_string(&text) {
                Ok(value) => value.into(),
                Err(error) => {
                    controller::backup_import_read_failed(format!(
                        "could not read backup text from Android: {error}"
                    ));
                    return;
                }
            };
            controller::import_backup_text(text);
        }

        extern "system" fn native_qr_result(mut env: jni::JNIEnv, _class: JClass, text: JString) {
            let text: String = env
                .get_string(&text)
                .map(|value| value.into())
                .unwrap_or_default();
            controller::qr_result(text);
        }

        extern "system" fn native_import(
            mut env: jni::JNIEnv,
            _class: JClass,
            group: JString,
            files: JString,
        ) {
            let group: String = env
                .get_string(&group)
                .map(|value| value.into())
                .unwrap_or_default();
            let files: String = env
                .get_string(&files)
                .map(|value| value.into())
                .unwrap_or_default();
            controller::import_native_files(&group, &files);
        }

        extern "system" fn native_event(mut env: jni::JNIEnv, _class: JClass, json: JString) {
            let Ok(text) = env.get_string(&json) else {
                return;
            };
            let text: String = text.into();
            let Ok(status) = serde_json::from_str::<bamdad_core::TunnelStatus>(&text) else {
                eprintln!("bamdad: invalid native tunnel event: {text}");
                return;
            };
            // A backend from a previous session can still deliver a final
            // DOWN/ERROR after a switch or a disconnect, and a native→native
            // switch overlaps two backends. Only accept events from the
            // backend that is supposed to own the VPN slot right now.
            if !controller::native_events_expected() {
                return;
            }
            if status.session == 0 || status.session != controller::session_id() {
                return;
            }
            if !status.profile_id.is_empty() && status.profile_id != controller::active_profile_id()
            {
                return;
            }
            use bamdad_core::TunnelState;
            // The Kotlin backend polls every second and reports the same UP
            // state each time. Emit the state event only on transitions so a
            // periodic UP does not reset the totals to zero between traffic
            // samples.
            let state_code = match status.state {
                TunnelState::Down => 0u8,
                TunnelState::Connecting => 1,
                TunnelState::Reconnecting => 5,
                TunnelState::Up => 2,
                TunnelState::Disconnecting => 3,
                TunnelState::Error => 4,
            };
            if LAST_NATIVE_STATE.swap(state_code, Ordering::SeqCst) != state_code {
                let state = match status.state {
                    TunnelState::Down => EngineEvent::State(bamdad_core::EngineState::Stopped),
                    TunnelState::Connecting => {
                        EngineEvent::State(bamdad_core::EngineState::Starting)
                    }
                    TunnelState::Reconnecting => {
                        EngineEvent::State(bamdad_core::EngineState::Reconnecting)
                    }
                    TunnelState::Up => EngineEvent::State(bamdad_core::EngineState::Running),
                    TunnelState::Disconnecting => {
                        EngineEvent::State(bamdad_core::EngineState::Stopping)
                    }
                    TunnelState::Error => EngineEvent::State(bamdad_core::EngineState::Error(
                        status
                            .error
                            .clone()
                            .unwrap_or_else(|| "native tunnel failed".into()),
                    )),
                };
                tunnel::emit_event(state);
            }
            if status.rx_bytes > 0 || status.tx_bytes > 0 {
                tunnel::emit_event(EngineEvent::Traffic {
                    up_bps: 0,
                    down_bps: 0,
                    total_up: status.tx_bytes,
                    total_down: status.rx_bytes,
                });
            }
            // Publish the address assigned to the tunnel device (e.g.
            // 10.8.0.2/24 for OpenVPN or the WireGuard interface address) so
            // the UI can show it while connected.
            let local = status.local_address.clone();
            let changed = {
                let mut last = LAST_NATIVE_LOCAL.lock().unwrap();
                if *last == local {
                    false
                } else {
                    *last = local.clone();
                    true
                }
            };
            if changed {
                tunnel::emit_event(EngineEvent::TunnelInfo {
                    local_address: local,
                });
            }
        }

        /// A proxy VpnService could not take the VPN slot (permission denied,
        /// service start rejected, establish/tun2socks failure). Not gated by
        /// NATIVE_TUNNEL_ACTIVE: the proxy path never sets that flag, and the
        /// user has to be told that the bar is not actually connected.
        extern "system" fn proxy_error(
            mut env: jni::JNIEnv,
            _class: JClass,
            message: JString,
            generation: jlong,
        ) {
            let message: String = env
                .get_string(&message)
                .map(|value| value.into())
                .unwrap_or_default();
            let message = if message.trim().is_empty() {
                "VPN could not start".to_string()
            } else {
                message
            };
            tunnel::emit_event(EngineEvent::ProxyError {
                message,
                generation: generation as u64,
            });
        }

        /// The proxy VpnService established its TUN and spawned the userspace
        /// forwarder. Rust only marks the connection Connected after this,
        /// not when the core's local SOCKS listener first answered.
        extern "system" fn proxy_ready(
            _env: jni::JNIEnv,
            _class: JClass,
            socks_port: jint,
            generation: jlong,
        ) {
            let socks_port = u16::try_from(socks_port).unwrap_or(0);
            tunnel::emit_event(EngineEvent::ProxyReady {
                socks_port,
                generation: generation as u64,
            });
        }

        extern "system" fn proxy_generation_current(
            _env: jni::JNIEnv,
            _class: JClass,
            generation: jlong,
        ) -> jboolean {
            controller::proxy_generation_current(generation as u64) as jboolean
        }

        extern "system" fn native_session_current(
            _env: jni::JNIEnv,
            _class: JClass,
            generation: jlong,
        ) -> jboolean {
            controller::native_session_current(generation as u64) as jboolean
        }

        extern "system" fn update_tunnel_generation(
            _env: jni::JNIEnv,
            _class: JClass,
            generation: jlong,
        ) -> jboolean {
            tunnel::update_generation(generation as u64) as jboolean
        }

        extern "system" fn kill_switch_generation_current(
            _env: jni::JNIEnv,
            _class: JClass,
            generation: jlong,
        ) -> jboolean {
            let current = super::kill_switch_generation();
            let generation = generation as u64;
            (generation != 0 && generation == current && controller::kill_switch_requested())
                as jboolean
        }

        extern "system" fn kill_switch_started(
            _env: jni::JNIEnv,
            _class: JClass,
            generation: jlong,
        ) {
            controller::kill_switch_event(generation as u64, true, String::new(), false);
        }

        extern "system" fn kill_switch_failed(
            mut env: jni::JNIEnv,
            _class: JClass,
            generation: jlong,
            message: JString,
            retryable: jboolean,
        ) {
            let message: String = env
                .get_string(&message)
                .map(|value| value.into())
                .unwrap_or_else(|_| "Kill switch failed".to_string());
            controller::kill_switch_event(generation as u64, false, message, retryable != 0);
        }

        let methods = [
            NativeMethod {
                name: "nativeProxyError".into(),
                sig: "(Ljava/lang/String;J)V".into(),
                fn_ptr: proxy_error as *mut c_void,
            },
            NativeMethod {
                name: "nativeProxyReady".into(),
                sig: "(IJ)V".into(),
                fn_ptr: proxy_ready as *mut c_void,
            },
            NativeMethod {
                name: "nativeIsCurrentProxyGeneration".into(),
                sig: "(J)Z".into(),
                fn_ptr: proxy_generation_current as *mut c_void,
            },
            NativeMethod {
                name: "nativeIsCurrentNativeSession".into(),
                sig: "(J)Z".into(),
                fn_ptr: native_session_current as *mut c_void,
            },
            NativeMethod {
                name: "updateTunnelGenerationNative".into(),
                sig: "(J)Z".into(),
                fn_ptr: update_tunnel_generation as *mut c_void,
            },
            NativeMethod {
                name: "nativeIsCurrentKillSwitchGeneration".into(),
                sig: "(J)Z".into(),
                fn_ptr: kill_switch_generation_current as *mut c_void,
            },
            NativeMethod {
                name: "nativeKillSwitchStarted".into(),
                sig: "(J)V".into(),
                fn_ptr: kill_switch_started as *mut c_void,
            },
            NativeMethod {
                name: "nativeKillSwitchFailed".into(),
                sig: "(JLjava/lang/String;Z)V".into(),
                fn_ptr: kill_switch_failed as *mut c_void,
            },
            NativeMethod {
                name: "nativeSplitAppsSelected".into(),
                sig: "(Ljava/lang/String;Ljava/lang/String;)V".into(),
                fn_ptr: split_apps_selected as *mut c_void,
            },
            NativeMethod {
                name: "startTunnelNative".into(),
                sig: "(IIJ)Z".into(),
                fn_ptr: start as *mut c_void,
            },
            NativeMethod {
                name: "stopTunnelNative".into(),
                sig: "()V".into(),
                fn_ptr: stop as *mut c_void,
            },
            NativeMethod {
                name: "nativeTunnelEvent".into(),
                sig: "(Ljava/lang/String;)V".into(),
                fn_ptr: native_event as *mut c_void,
            },
            NativeMethod {
                name: "nativeImportConfigs".into(),
                sig: "(Ljava/lang/String;Ljava/lang/String;)V".into(),
                fn_ptr: native_import as *mut c_void,
            },
            NativeMethod {
                name: "nativeLog".into(),
                sig: "(Ljava/lang/String;)V".into(),
                fn_ptr: native_log as *mut c_void,
            },
            NativeMethod {
                name: "nativeQrResult".into(),
                sig: "(Ljava/lang/String;)V".into(),
                fn_ptr: native_qr_result as *mut c_void,
            },
            NativeMethod {
                name: "nativeVpnRevoked".into(),
                sig: "(Ljava/lang/String;)V".into(),
                fn_ptr: native_vpn_revoked as *mut c_void,
            },
            NativeMethod {
                name: "nativeImportBackup".into(),
                sig: "(Ljava/lang/String;)V".into(),
                fn_ptr: native_import_backup as *mut c_void,
            },
            NativeMethod {
                name: "nativeConfigEdited".into(),
                sig: "(Ljava/lang/String;Ljava/lang/String;)Z".into(),
                fn_ptr: native_config_edited as *mut c_void,
            },
            NativeMethod {
                name: "nativeDebugConfirmWarning".into(),
                sig: "()V".into(),
                fn_ptr: debug_confirm_warning as *mut c_void,
            },
            NativeMethod {
                name: "nativeE2EConnect".into(),
                sig: "(Ljava/lang/String;)V".into(),
                fn_ptr: e2e_connect as *mut c_void,
            },
            NativeMethod {
                name: "nativeE2EDisconnect".into(),
                sig: "()V".into(),
                fn_ptr: e2e_disconnect as *mut c_void,
            },
            NativeMethod {
                name: "nativeProbeSmoke".into(),
                sig: "(Ljava/lang/String;)Ljava/lang/String;".into(),
                fn_ptr: probe_native_smoke as *mut c_void,
            },
            NativeMethod {
                name: "nativeLocaleChanged".into(),
                sig: "()V".into(),
                fn_ptr: native_locale_changed as *mut c_void,
            },
            NativeMethod {
                name: "nativeUiResumed".into(),
                sig: "()V".into(),
                fn_ptr: native_ui_resumed as *mut c_void,
            },
            NativeMethod {
                name: "nativeNetworkChanged".into(),
                sig: "(Z)V".into(),
                fn_ptr: native_network_changed as *mut c_void,
            },
        ];
        if let Err(error) = env.register_native_methods(class, &methods) {
            eprintln!("bamdad: could not register tunnel natives: {error}");
        }
    }

    fn with_activity<R>(f: impl FnOnce(&mut jni::JNIEnv, &JClass) -> Option<R>) -> Option<R> {
        let vm = JAVA_VM.load(Ordering::Acquire);
        if vm.is_null() {
            return None;
        }
        // SAFETY: the VM pointer comes from AndroidApp and stays valid.
        let Ok(vm) = (unsafe { jni::JavaVM::from_raw(vm.cast::<jni::sys::JavaVM>()) }) else {
            return None;
        };
        let Ok(mut env) = vm.attach_current_thread() else {
            return None;
        };
        let guard = ACTIVITY_CLASS.lock().ok()?;
        let global = guard.as_ref()?;
        // SAFETY: the global reference keeps the class alive for this call.
        let class = unsafe { JClass::from_raw(global.as_obj().as_raw() as jclass) };
        let result = f(&mut env, &class);
        if env.exception_check().unwrap_or(false) {
            let _ = env.exception_describe();
            let _ = env.exception_clear();
        }
        result
    }

    fn android_string_call(method: &str) -> Option<String> {
        with_activity(|env, class| {
            let method_id = env
                .get_static_method_id(class, method, "()Ljava/lang/String;")
                .ok()?;
            // SAFETY: method_id was resolved from this exact jclass.
            let value = unsafe {
                env.call_static_method_unchecked(class, method_id, ReturnType::Object, &[])
                    .ok()?
            };
            let object = value.l().ok()?;
            let text = JString::from(object);
            env.get_string(&text)
                .ok()
                .map(|string| String::from(string))
        })
    }

    fn android_float_call(method: &str) -> Option<f32> {
        with_activity(|env, class| {
            let method_id = env.get_static_method_id(class, method, "()F").ok()?;
            // SAFETY: method_id was resolved from this exact jclass.
            let value = unsafe {
                env.call_static_method_unchecked(
                    class,
                    method_id,
                    ReturnType::Primitive(Primitive::Float),
                    &[],
                )
                .ok()?
            };
            value.f().ok()
        })
    }

    fn android_bool_call(method: &str) -> Option<bool> {
        with_activity(|env, class| {
            let method_id = env.get_static_method_id(class, method, "()Z").ok()?;
            // SAFETY: method_id was resolved from this exact jclass.
            let value = unsafe {
                env.call_static_method_unchecked(
                    class,
                    method_id,
                    ReturnType::Primitive(Primitive::Boolean),
                    &[],
                )
                .ok()?
            };
            value.z().ok()
        })
    }

    pub(super) fn vpn_slot_busy() -> bool {
        android_bool_call("vpnSlotBusy").unwrap_or(false)
    }

    pub(super) fn vpn_captures_app_traffic() -> bool {
        android_bool_call("vpnCapturesAppTraffic").unwrap_or(false)
    }

    pub(super) fn network_available() -> bool {
        android_bool_call("networkAvailable").unwrap_or(true)
    }

    fn android_string_arg_call(method: &str, value: &str) -> Option<String> {
        with_activity(|env, class| {
            let method_id = env
                .get_static_method_id(class, method, "(Ljava/lang/String;)Ljava/lang/String;")
                .ok()?;
            let text = env.new_string(value).ok()?;
            let args = [JValue::Object(&text).as_jni()];
            // SAFETY: method_id was resolved from this exact jclass.
            let value = unsafe {
                env.call_static_method_unchecked(class, method_id, ReturnType::Object, &args)
                    .ok()?
            };
            let object = value.l().ok()?;
            let text = JString::from(object);
            env.get_string(&text)
                .ok()
                .map(|string| String::from(string))
        })
    }

    pub(super) fn app_details(csv: &str) -> Option<String> {
        android_string_arg_call("appDetails", csv)
    }

    pub(super) fn system_theme() -> Option<String> {
        android_string_call("systemTheme")
    }

    pub(super) fn set_native_locale(language: &str) {
        let _ = android_string_arg_call("setNativeLocale", language);
    }

    pub(super) fn preferred_locales() -> Vec<String> {
        android_string_call("preferredLocales")
            .map(|text| {
                text.split(',')
                    .map(str::trim)
                    .filter(|tag| !tag.is_empty())
                    .map(ToOwned::to_owned)
                    .collect()
            })
            .unwrap_or_default()
    }

    pub(super) fn font_scale() -> f32 {
        android_float_call("fontScale")
            .unwrap_or(1.0)
            .clamp(0.85, 1.5)
    }

    pub(super) fn install_update(path: &std::path::Path) -> Result<(), String> {
        let path = path.display().to_string();
        match android_string_arg_call("installUpdate", &path) {
            Some(message) if message.is_empty() => Ok(()),
            Some(message) => Err(message),
            None => Err("could not open the Android package installer".to_string()),
        }
    }

    pub(super) fn logcat(line: &str) {
        with_activity(|env, class| {
            let method_id = env
                .get_static_method_id(class, "logLine", "(Ljava/lang/String;)V")
                .ok()?;
            let text = env.new_string(line).ok()?;
            let args = [JValue::Object(&text).as_jni()];
            // SAFETY: method_id was resolved from this exact jclass.
            let _ = unsafe {
                env.call_static_method_unchecked(
                    class,
                    method_id,
                    ReturnType::Primitive(Primitive::Void),
                    &args,
                )
            };
            Some(())
        });
    }

    fn string_activity_call(method: &str, value: &str) {
        with_activity(|env, class| {
            let method_id = env
                .get_static_method_id(class, method, "(Ljava/lang/String;)V")
                .ok()?;
            let text = env.new_string(value).ok()?;
            let args = [JValue::Object(&text).as_jni()];
            // SAFETY: method_id was resolved from this exact jclass.
            let _ = unsafe {
                env.call_static_method_unchecked(
                    class,
                    method_id,
                    ReturnType::Primitive(Primitive::Void),
                    &args,
                )
            };
            Some(())
        });
    }

    pub(super) fn update_vpn_notification(profile: &str, down: &str, up: &str, accent: &str) {
        with_activity(|env, class| {
            let method_id = env
                .get_static_method_id(
                    class,
                    "updateVpnNotification",
                    "(Ljava/lang/String;Ljava/lang/String;Ljava/lang/String;Ljava/lang/String;)V",
                )
                .ok()?;
            let profile = env.new_string(profile).ok()?;
            let down = env.new_string(down).ok()?;
            let up = env.new_string(up).ok()?;
            let accent = env.new_string(accent).ok()?;
            let args = [
                JValue::Object(&profile).as_jni(),
                JValue::Object(&down).as_jni(),
                JValue::Object(&up).as_jni(),
                JValue::Object(&accent).as_jni(),
            ];
            // SAFETY: method_id was resolved from this exact jclass.
            let _ = unsafe {
                env.call_static_method_unchecked(
                    class,
                    method_id,
                    ReturnType::Primitive(Primitive::Void),
                    &args,
                )
            };
            Some(())
        });
    }

    pub(super) fn apply_launcher_accent(accent: &str) {
        string_activity_call("applyLauncherAccent", accent);
    }

    pub(super) fn start_native_tunnel(json: &str) {
        string_activity_call("startNativeTunnel", json);
    }

    /// Start a userspace WireGuard/AmneziaWG config for an HTTP TTFB probe.
    /// Returns the loopback SOCKS port, or `None` when the config cannot be
    /// exercised without taking the VpnService slot.
    pub(super) fn probe_native_config(request: &str) -> Option<String> {
        android_string_arg_call("probeNativeConfig", request)
    }

    pub(super) fn stop_native_probe(port: &str) {
        string_activity_call("stopNativeProbe", port);
    }

    pub(super) fn probe_openvpn_config(request: &str) -> Option<String> {
        android_string_arg_call("probeOpenVpnConfig", request)
    }

    pub(super) fn stop_openvpn_probe() {
        android_ping_call("stopOpenVpnProbe");
    }

    pub(super) fn wireguard_version() -> String {
        android_string_call("wireGuardVersion").unwrap_or_else(|| "bundled".into())
    }

    pub(super) fn openvpn_version() -> String {
        android_string_call("openVpnVersion").unwrap_or_else(|| "bundled".into())
    }

    pub(super) fn stop_native_tunnel() {
        android_ping_call("stopNativeTunnel");
    }

    pub(super) fn refresh_tunnel_status() {
        android_ping_call("refreshTunnelStatus");
    }

    pub(super) fn start_kill_switch(generation: u64) {
        logcat(&format!(
            "kill switch: start requested generation={generation}"
        ));
        android_long_call("startKillSwitch", generation as i64);
    }

    pub(super) fn stop_kill_switch() {
        logcat("kill switch: stop requested");
        android_ping_call("stopKillSwitch");
    }

    fn android_long_call(method: &str, value: i64) {
        with_activity(|env, class| {
            let method_id = env.get_static_method_id(class, method, "(J)V").ok()?;
            let args = [JValue::Long(value).as_jni()];
            // SAFETY: method_id was resolved from this exact jclass.
            let _ = unsafe {
                env.call_static_method_unchecked(
                    class,
                    method_id,
                    ReturnType::Primitive(Primitive::Void),
                    &args,
                )
            };
            Some(())
        });
    }

    pub(super) fn configure_tunnel(json: &str) {
        string_activity_call("configureTunnel", json);
    }

    pub(super) fn open_external_url(url: &str) {
        string_activity_call("openUrl", url);
    }

    pub(super) fn edit_config_native(id: &str, name: &str, text: &str, accent: &str, theme: &str) {
        let payload = serde_json::json!({
            "id": id,
            "name": name,
            "text": text,
            "accent": accent,
            "theme": theme,
        })
        .to_string();
        string_activity_call("editConfig", &payload);
    }

    pub(super) fn pick_split_apps(current: &str, accent: &str, theme: &str) {
        let payload = serde_json::json!({
            "current": current,
            "accent": accent,
            "theme": theme,
        })
        .to_string();
        string_activity_call("pickSplitApps", &payload);
    }

    pub(super) fn open_import_file() {
        android_ping_call("openImportFile");
    }

    pub(super) fn export_backup(json: &str) {
        string_activity_call("exportBackup", json);
    }

    pub(super) fn open_backup_file() {
        android_ping_call("openBackupFile");
    }

    pub(super) fn scan_qr() {
        android_ping_call("scanQr");
    }

    pub(super) fn read_clipboard() -> String {
        android_string_call("readClipboard").unwrap_or_default()
    }

    pub(super) fn copy_logs(text: &str) {
        string_activity_call("copyLogs", text);
    }

    pub(super) fn share_logs(text: &str) {
        string_activity_call("shareLogs", text);
    }

    pub(super) fn share_config(name: &str, text: &str) {
        let payload = serde_json::json!({ "name": name, "text": text }).to_string();
        string_activity_call("shareConfig", &payload);
    }

    pub(super) fn start_vpn(port: u16, generation: u64) {
        android_int_long_call("startVpn", port as i32, generation as i64);
    }

    pub(super) fn stop_vpn() {
        android_ping_call("stopVpn");
    }

    fn android_int_call(method: &str, value: i32) {
        with_activity(|env, class| {
            let method_id = env.get_static_method_id(class, method, "(I)V").ok()?;
            let args = [JValue::Int(value).as_jni()];
            // SAFETY: method_id was resolved from this exact jclass.
            let _ = unsafe {
                env.call_static_method_unchecked(
                    class,
                    method_id,
                    ReturnType::Primitive(Primitive::Void),
                    &args,
                )
            };
            Some(())
        });
    }

    fn android_int_long_call(method: &str, value: i32, generation: i64) {
        with_activity(|env, class| {
            let method_id = env.get_static_method_id(class, method, "(IJ)V").ok()?;
            let args = [
                JValue::Int(value).as_jni(),
                JValue::Long(generation).as_jni(),
            ];
            // SAFETY: method_id was resolved from this exact jclass.
            let _ = unsafe {
                env.call_static_method_unchecked(
                    class,
                    method_id,
                    ReturnType::Primitive(Primitive::Void),
                    &args,
                )
            };
            Some(())
        });
    }

    fn android_ping_call(method: &str) {
        with_activity(|env, class| {
            let method_id = env.get_static_method_id(class, method, "()V").ok()?;
            // SAFETY: method_id was resolved from this exact jclass.
            let _ = unsafe {
                env.call_static_method_unchecked(
                    class,
                    method_id,
                    ReturnType::Primitive(Primitive::Void),
                    &[],
                )
            };
            Some(())
        });
    }

    /// Forgets the last native status so a new backend's first event is
    /// always delivered, even if it matches the previous session's last state.
    pub(super) fn reset_native_state() {
        LAST_NATIVE_STATE.store(255, Ordering::SeqCst);
        if let Ok(mut last) = LAST_NATIVE_LOCAL.lock() {
            last.clear();
        }
    }

    #[unsafe(no_mangle)]
    pub fn android_main(app: slint::android::AndroidApp) {
        JAVA_VM.store(app.vm_as_ptr(), Ordering::Release);
        cache_activity_class(&app);

        let data_dir = app
            .internal_data_path()
            .unwrap_or_else(|| PathBuf::from("."));
        bamdad_core::paths::set_data_dir(data_dir);
        install_crash_log();

        if let Some(dir) = android_string_call("nativeLibraryDir") {
            if !dir.is_empty() {
                bamdad_core::paths::set_native_lib_dir(PathBuf::from(dir));
            }
        }

        if let Err(error) = slint::android::init(app) {
            eprintln!("bamdad: Slint Android init failed: {error}");
            return;
        }

        let result = (|| -> anyhow::Result<()> {
            bamdad_core::paths::ensure_layout()?;
            register_bundled_fonts();
            let ui = AppWindow::new()?;
            android_session::run(ui)
        })();
        android_ping_call("contentReady");
        if let Err(error) = result {
            eprintln!("bamdad: Android app failed: {error:#}");
        }
    }
}

#[cfg(target_os = "android")]
pub(crate) fn reset_native_event_state() {
    android::reset_native_state();
}

#[cfg(not(target_os = "android"))]
pub(crate) fn reset_native_event_state() {}

#[cfg(target_os = "android")]
pub(crate) fn logcat(line: &str) {
    android::logcat(line);
}

#[cfg(target_os = "android")]
pub fn read_clipboard() -> String {
    android::read_clipboard()
}

#[cfg(not(target_os = "android"))]
pub fn read_clipboard() -> String {
    // Copy already used arboard; reading was stubbed out, so "Add from
    // clipboard" silently did nothing on desktop.
    arboard::Clipboard::new()
        .and_then(|mut clipboard| clipboard.get_text())
        .unwrap_or_default()
}

#[cfg(target_os = "android")]
pub fn copy_logs(text: &str) {
    android::copy_logs(text);
}

#[cfg(not(target_os = "android"))]
pub fn copy_logs(_text: &str) {}

#[cfg(target_os = "android")]
pub fn share_logs(text: &str) {
    android::share_logs(text);
}

#[cfg(not(target_os = "android"))]
pub fn share_logs(text: &str) {
    let path = bamdad_core::paths::data_dir().join("bamdad-logs.txt");
    let _ = std::fs::write(path, text);
}

#[cfg(target_os = "android")]
pub fn start_native_tunnel(json: &str) {
    android::start_native_tunnel(json);
}

#[cfg(not(target_os = "android"))]
pub fn start_native_tunnel(_json: &str) {}

#[cfg(target_os = "android")]
pub fn stop_native_tunnel() {
    android::stop_native_tunnel();
}

#[cfg(target_os = "android")]
pub(crate) fn refresh_android_tunnel_status() {
    android::refresh_tunnel_status();
}

#[cfg(not(target_os = "android"))]
pub(crate) fn refresh_android_tunnel_status() {}

#[cfg(not(target_os = "android"))]
pub fn stop_native_tunnel() {}

#[cfg(target_os = "android")]
pub(crate) fn probe_native_config(request: &str) -> Option<String> {
    android::probe_native_config(request)
}

#[cfg(not(target_os = "android"))]
pub(crate) fn probe_native_config(_request: &str) -> Option<String> {
    None
}

#[cfg(target_os = "android")]
pub(crate) fn stop_native_probe(port: &str) {
    android::stop_native_probe(port);
}

#[cfg(not(target_os = "android"))]
pub(crate) fn stop_native_probe(_port: &str) {}

#[cfg(target_os = "android")]
pub(crate) fn probe_openvpn_config(request: &str) -> Option<String> {
    android::probe_openvpn_config(request)
}

#[cfg(not(target_os = "android"))]
pub(crate) fn probe_openvpn_config(_request: &str) -> Option<String> {
    None
}

#[cfg(target_os = "android")]
pub(crate) fn stop_openvpn_probe() {
    android::stop_openvpn_probe();
}

#[cfg(not(target_os = "android"))]
pub(crate) fn stop_openvpn_probe() {}

#[cfg(target_os = "android")]
pub fn open_import_file() {
    android::open_import_file();
}

#[cfg(not(target_os = "android"))]
pub fn open_import_file() {}

#[cfg(target_os = "android")]
pub fn export_backup(json: &str) {
    android::export_backup(json);
}

#[cfg(not(target_os = "android"))]
pub fn export_backup(_json: &str) {}

#[cfg(target_os = "android")]
pub fn open_backup_file() {
    android::open_backup_file();
}

#[cfg(not(target_os = "android"))]
pub fn open_backup_file() {}

#[cfg(target_os = "android")]
pub fn share_config(name: &str, text: &str) {
    android::share_config(name, text);
}

#[cfg(not(target_os = "android"))]
pub fn share_config(_name: &str, _text: &str) {}

#[cfg(target_os = "android")]
pub fn edit_config_native(id: &str, name: &str, text: &str, accent: &str, theme: &str) {
    android::edit_config_native(id, name, text, accent, theme);
}

#[cfg(not(target_os = "android"))]
pub fn edit_config_native(_id: &str, _name: &str, _text: &str, _accent: &str, _theme: &str) {}

#[cfg(target_os = "android")]
pub fn app_details(csv: &str) -> Option<String> {
    android::app_details(csv)
}

#[cfg(not(target_os = "android"))]
pub fn app_details(_csv: &str) -> Option<String> {
    None
}

#[cfg(target_os = "android")]
pub fn scan_qr() {
    android::scan_qr();
}

#[cfg(not(target_os = "android"))]
pub fn scan_qr() {}

#[cfg(target_os = "android")]
pub fn start_android_vpn(port: u16, generation: u64) {
    android::start_vpn(port, generation);
}

#[cfg(target_os = "android")]
pub fn android_wireguard_version() -> String {
    android::wireguard_version()
}

#[cfg(target_os = "android")]
pub fn android_openvpn_version() -> String {
    android::openvpn_version()
}

#[cfg(target_os = "android")]
pub fn start_kill_switch() {
    let generation = KILL_SWITCH_GENERATION.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
    android::start_kill_switch(generation);
}

#[cfg(target_os = "android")]
pub fn stop_kill_switch() {
    KILL_SWITCH_GENERATION.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    android::stop_kill_switch();
}

#[cfg(target_os = "android")]
pub fn configure_tunnel(json: &str) {
    android::configure_tunnel(json);
}

#[cfg(not(target_os = "android"))]
pub fn configure_tunnel(_json: &str) {}

#[cfg(target_os = "android")]
pub fn open_external_url(url: &str) {
    android::open_external_url(url);
}

#[cfg(not(target_os = "android"))]
pub fn open_external_url(_url: &str) {}

#[cfg(target_os = "android")]
pub fn pick_split_apps(current: &str, accent: &str, theme: &str) {
    android::pick_split_apps(current, accent, theme);
}

#[cfg(not(target_os = "android"))]
pub fn pick_split_apps(_current: &str, _accent: &str, _theme: &str) {}

#[cfg(not(target_os = "android"))]
pub fn start_kill_switch() {}

#[cfg(not(target_os = "android"))]
pub fn stop_kill_switch() {}

#[cfg(target_os = "android")]
pub fn stop_android_vpn() {
    android::stop_vpn();
}

#[cfg(target_os = "android")]
pub(crate) fn vpn_slot_busy() -> bool {
    android::vpn_slot_busy()
}

#[cfg(not(target_os = "android"))]
pub(crate) fn vpn_slot_busy() -> bool {
    false
}

#[cfg(target_os = "android")]
pub(crate) fn android_vpn_captures_app_traffic() -> bool {
    android::vpn_captures_app_traffic()
}

#[cfg(not(target_os = "android"))]
pub(crate) fn android_vpn_captures_app_traffic() -> bool {
    false
}

#[cfg(not(target_os = "android"))]
pub fn start_android_vpn(_port: u16, _generation: u64) {}

#[cfg(not(target_os = "android"))]
pub fn stop_android_vpn() {}

#[cfg(all(test, not(target_os = "android")))]
mod network_tests {
    use super::*;

    #[test]
    fn bypass_cidr_probe_targets_are_valid() {
        assert_eq!(
            bypass_probe_target("198.51.100.0/24").as_deref(),
            Some("198.51.100.1:80")
        );
        assert_eq!(
            bypass_probe_target("203.0.113.7/32").as_deref(),
            Some("203.0.113.7:80")
        );
        assert_eq!(
            bypass_probe_target("2001:db8::/32").as_deref(),
            Some("[2001:db8::1]:80")
        );
        assert!(bypass_probe_target("not-a-cidr").is_none());
    }
}
