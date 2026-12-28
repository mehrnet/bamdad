//! Android session lifetime.
//!
//! The Slint window is destroyed when the activity finishes, but a VPN must
//! keep running. The engine, runtime and core process therefore live in this
//! process-wide session; a recreated activity reattaches to the same session
//! and repaints its connected state instead of starting a second core.

use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::{Arc, Mutex};

use slint::ComponentHandle;

use bamdad_core::engine::{self, EngineEvent, EngineHandle};

use crate::controller::{self, LogBuffer, LogState, SessionSnapshot};
use crate::AppWindow;

struct Session {
    runtime: tokio::runtime::Runtime,
    engine: EngineHandle,
    logs: LogBuffer,
    snapshot: Arc<Mutex<SessionSnapshot>>,
    ui_tx: Arc<Mutex<Option<Sender<EngineEvent>>>>,
}

static SESSION: Mutex<Option<Session>> = Mutex::new(None);

type SessionHandles = (
    EngineHandle,
    tokio::runtime::Handle,
    LogBuffer,
    Arc<Mutex<SessionSnapshot>>,
    Arc<Mutex<Option<Sender<EngineEvent>>>>,
);

pub fn run(ui: AppWindow) -> anyhow::Result<()> {
    let (engine, runtime, logs, snapshot, ui_tx) = ensure_session()?;

    let (tx, rx) = channel();
    *ui_tx.lock().unwrap() = Some(tx);

    controller::init_attached(&ui, engine, runtime, logs, snapshot, rx);
    let result = ui.run();

    // The activity is gone, but the foreground VPN service and the core must
    // stay alive. Detach the UI channel and keep the session for the next
    // activity instance.
    *ui_tx.lock().unwrap() = None;
    // The debounced saver may still hold the last change; the process keeps
    // running for the VPN, so flush now instead of risking a kill before the
    // next write.
    crate::persist::flush();
    result?;
    Ok(())
}

fn ensure_session() -> anyhow::Result<SessionHandles> {
    let mut slot = SESSION.lock().unwrap();
    if let Some(session) = slot.as_ref() {
        return Ok((
            session.engine.clone(),
            session.runtime.handle().clone(),
            session.logs.clone(),
            session.snapshot.clone(),
            session.ui_tx.clone(),
        ));
    }

    let runtime = crate::build_runtime()?;
    let (event_tx, event_rx) = channel();
    crate::tunnel::set_event_sender(event_tx.clone());

    let _guard = runtime.enter();
    let engine = engine::spawn(event_tx);
    drop(_guard);

    let logs: LogBuffer = Arc::new(Mutex::new(LogState::default()));
    let snapshot = Arc::new(Mutex::new(SessionSnapshot::default()));
    let ui_tx: Arc<Mutex<Option<Sender<EngineEvent>>>> = Arc::new(Mutex::new(None));

    spawn_relay(event_rx, snapshot.clone(), ui_tx.clone());

    let runtime_handle = runtime.handle().clone();
    let engine_clone = engine.clone();
    let logs_clone = logs.clone();
    let snapshot_clone = snapshot.clone();
    let ui_tx_clone = ui_tx.clone();

    *slot = Some(Session {
        runtime,
        engine,
        logs,
        snapshot,
        ui_tx,
    });

    Ok((
        engine_clone,
        runtime_handle,
        logs_clone,
        snapshot_clone,
        ui_tx_clone,
    ))
}

/// Drain engine events even while no activity is attached. This keeps the
/// snapshot current and stops the VPN if the core dies in the background.
fn spawn_relay(
    events: Receiver<EngineEvent>,
    snapshot: Arc<Mutex<SessionSnapshot>>,
    ui_tx: Arc<Mutex<Option<Sender<EngineEvent>>>>,
) {
    std::thread::spawn(move || {
        while let Ok(event) = events.recv() {
            let current = controller::session_id();
            let ignored_stop = matches!(&event, EngineEvent::State(engine::EngineState::Stopped))
                && controller::ignore_engine_stop_pending(current);
            if !ignored_stop {
                let mut snap = snapshot.lock().unwrap();
                snap.session = current;
                match &event {
                    EngineEvent::State(next) => {
                        snap.state = next.clone();
                        snap.data_path_ready = false;
                    }
                    EngineEvent::ProxyReady { generation, .. }
                        if *generation == current && current != 0 =>
                    {
                        snap.data_path_ready = true;
                    }
                    EngineEvent::ProxyError {
                        message,
                        generation,
                    } if *generation == current && current != 0 => {
                        snap.state = engine::EngineState::Error(message.clone());
                        snap.data_path_ready = false;
                    }
                    EngineEvent::ProxyForwarderFailed { generation }
                        if *generation == current && current != 0 =>
                    {
                        snap.state = engine::EngineState::Error(
                            "Android traffic forwarder exited unexpectedly".to_string(),
                        );
                        snap.data_path_ready = false;
                    }
                    EngineEvent::Traffic {
                        total_up,
                        total_down,
                        ..
                    } => {
                        snap.total_up = *total_up;
                        snap.total_down = *total_down;
                    }
                    _ => {}
                }
            }

            if let EngineEvent::Log { line, .. } = &event {
                crate::logcat(line);
            }

            #[cfg(target_os = "android")]
            match &event {
                EngineEvent::State(engine::EngineState::Running) => {
                    crate::android::update_vpn_notification(
                        &controller::active_profile_name(),
                        "0 B",
                        "0 B",
                        &controller::active_accent_name(),
                    );
                }
                EngineEvent::Traffic {
                    total_up,
                    total_down,
                    ..
                } => {
                    crate::android::update_vpn_notification(
                        &controller::active_profile_name(),
                        &controller::format_bytes(*total_down),
                        &controller::format_bytes(*total_up),
                        &controller::active_accent_name(),
                    );
                }
                _ => {}
            }

            let cleanup_generation = match &event {
                EngineEvent::ProxyError { generation, .. }
                | EngineEvent::ProxyForwarderFailed { generation }
                    if *generation == current && current != 0 =>
                {
                    Some(*generation)
                }
                _ => None,
            };
            let session_error = matches!(
                &event,
                EngineEvent::State(engine::EngineState::Error(_))
            );
            let sent = ui_tx
                .lock()
                .unwrap()
                .clone()
                .map(|tx| tx.send(event).is_ok())
                .unwrap_or(false);
            if !sent {
                if ignored_stop {
                    controller::clear_ignore_engine_stop(current);
                }
                if let Some(generation) = cleanup_generation {
                    controller::background_proxy_failure(generation);
                } else if session_error {
                    controller::background_session_failure();
                }
            }
        }
    });
}
