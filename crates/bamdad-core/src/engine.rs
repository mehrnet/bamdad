use std::path::PathBuf;
use std::process::Stdio;
use std::sync::mpsc::Sender;
use std::time::Instant;

use serde_json::Value;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, Command};
use tokio::sync::{mpsc, oneshot};
use tokio::time::{interval, Duration};

use crate::kind::CoreKind;
use crate::stats::{self, TrafficTotals};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EngineState {
    Stopped,
    Starting,
    Reconnecting,
    Running,
    Stopping,
    Error(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LogStream {
    Stdout,
    Stderr,
    App,
}

#[derive(Debug, Clone)]
pub enum EngineEvent {
    State(EngineState),
    Log {
        stream: LogStream,
        line: String,
    },
    Traffic {
        up_bps: u64,
        down_bps: u64,
        total_up: u64,
        total_down: u64,
    },
    /// Address assigned to the local end of a native tunnel, when known.
    TunnelInfo {
        local_address: String,
    },
    /// Whether the host currently has a usable default internet network.
    NetworkAvailable(bool),
    /// Android proxy mode: the VpnService TUN and its userspace forwarder are
    /// both live and user traffic can enter the core.
    ProxyReady {
        socks_port: u16,
        generation: u64,
    },
    /// Android proxy mode: the VpnService or forwarder reported a failure.
    ProxyError {
        message: String,
        generation: u64,
    },
    /// Android proxy mode: the userspace forwarder exited unexpectedly while
    /// the VpnService TUN may still be present.
    ProxyForwarderFailed {
        generation: u64,
    },
}

#[derive(Debug, Clone)]
pub enum LaunchMode {
    /// Xray/sing-box config through the normal core supervisor.
    Core,
    /// A userspace sidecar that takes a config file and exposes a local SOCKS
    /// listener. Used by the desktop WireGuard/AmneziaWG data plane.
    Sidecar(SidecarSpec),
}

#[derive(Debug, Clone)]
pub struct SidecarSpec {
    pub label: String,
    pub config_flag: String,
    pub config: String,
    pub extra_args: Vec<String>,
    /// How long to wait for the local SOCKS listener. Sidecars whose connect
    /// happens after the listener (OpenVPN) need more than the default 5 s.
    pub ready_timeout: Option<Duration>,
    /// Treat a missing inbound as a startup error instead of reporting
    /// `Running` after the timeout.
    pub require_ready: bool,
}

#[derive(Debug, Clone)]
pub struct LaunchSpec {
    pub core: CoreKind,
    pub binary: PathBuf,
    pub config: Value,
    pub assets_dir: PathBuf,
    pub work_dir: PathBuf,
    pub api_addr: String,
    pub api_port: u16,
    /// Local inbound the core must accept on before `Running` is reported.
    /// `None` for cores without a synchronous inbound (tests, future types).
    pub ready_port: Option<u16>,
    pub mode: LaunchMode,
}

impl LaunchSpec {
    pub fn display_name(&self) -> &str {
        match &self.mode {
            LaunchMode::Core => self.core.label(),
            LaunchMode::Sidecar(sidecar) => &sidecar.label,
        }
    }
}

#[derive(Debug)]
enum EngineCommand {
    Start(LaunchSpec),
    Stop(Option<std::sync::mpsc::Sender<()>>),
}

/// Cheap, cloneable handle for the UI. Commands are queued and handled by the
/// engine task; nothing here blocks the Slint event loop.
#[derive(Clone)]
pub struct EngineHandle {
    tx: mpsc::UnboundedSender<EngineCommand>,
}

impl EngineHandle {
    pub fn start(&self, spec: LaunchSpec) {
        let _ = self.tx.send(EngineCommand::Start(spec));
    }

    pub fn stop(&self) {
        let _ = self.tx.send(EngineCommand::Stop(None));
    }

    /// Requests a stop and waits for the running core/sidecar to be reaped.
    /// Used by the updater so a helper-owned tunnel or binary is no longer
    /// live when the replacement starts.
    pub fn stop_and_wait(&self, timeout: Duration) -> bool {
        let (sender, receiver) = std::sync::mpsc::channel();
        if self.tx.send(EngineCommand::Stop(Some(sender))).is_err() {
            return false;
        }
        receiver.recv_timeout(timeout).is_ok()
    }
}

struct Session {
    shutdown: oneshot::Sender<()>,
    join: tokio::task::JoinHandle<()>,
}

/// Spawn the engine task. Must be called from inside a Tokio runtime.
pub fn spawn(events: Sender<EngineEvent>) -> EngineHandle {
    let (tx, mut rx) = mpsc::unbounded_channel::<EngineCommand>();

    tokio::spawn(async move {
        let mut session: Option<Session> = None;

        loop {
            let mut ended = false;
            let command = if let Some(session) = session.as_mut() {
                tokio::select! {
                    command = rx.recv() => command,
                    _ = &mut session.join => {
                        ended = true;
                        None
                    }
                }
            } else {
                rx.recv().await
            };

            if ended {
                session = None;
                continue;
            }

            match command {
                None => break,
                Some(EngineCommand::Start(spec)) => {
                    if let Some(mut previous) = session.take() {
                        let _ = previous.shutdown.send(());
                        let _ = (&mut previous.join).await;
                    }

                    let (shutdown_tx, shutdown_rx) = oneshot::channel();
                    let event_tx = events.clone();
                    let join = tokio::spawn(run_session(spec, shutdown_rx, event_tx));
                    session = Some(Session {
                        shutdown: shutdown_tx,
                        join,
                    });
                }
                Some(EngineCommand::Stop(done)) => {
                    if let Some(mut current) = session.take() {
                        let _ = current.shutdown.send(());
                        let _ = (&mut current.join).await;
                    } else {
                        send_state(&events, EngineState::Stopped);
                    }
                    if let Some(done) = done {
                        let _ = done.send(());
                    }
                }
            }
        }
    });

    EngineHandle { tx }
}

enum Exit {
    Shutdown,
    Exited(std::io::Result<std::process::ExitStatus>),
}

async fn run_session(
    spec: LaunchSpec,
    mut shutdown: oneshot::Receiver<()>,
    events: Sender<EngineEvent>,
) {
    send_state(&events, EngineState::Starting);
    let display = spec.display_name().to_string();
    log(
        &events,
        LogStream::App,
        format!("starting {display}: {}", spec.binary.display()),
    );

    // A missing working directory makes `spawn` fail with a confusing ENOENT.
    let _ = std::fs::create_dir_all(&spec.work_dir);
    let _ = std::fs::create_dir_all(&spec.assets_dir);

    if let Ok(dir) = std::env::var("BAMDAD_E2E_DUMP_CONFIG") {
        let text = match &spec.mode {
            LaunchMode::Core => spec.config.to_string(),
            LaunchMode::Sidecar(sidecar) => sidecar.config.clone(),
        };
        let _ = std::fs::create_dir_all(&dir);
        let path = PathBuf::from(dir).join(format!(
            "{}-{}-{}.txt",
            spec.display_name(),
            std::process::id(),
            crate::config::new_id()
        ));
        let _ = std::fs::write(path, text);
    }

    let mut command = Command::new(&spec.binary);
    crate::process::hide_console_tokio(&mut command);
    command
        .env("XRAY_LOCATION_ASSET", &spec.assets_dir)
        .current_dir(&spec.work_dir)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    // Android can kill the app process while a core or sidecar is running;
    // kill_on_drop only covers graceful teardown. A parent-death signal closes
    // the child (including its inherited TUN fd) immediately on Linux/Android.
    #[cfg(any(target_os = "linux", target_os = "android"))]
    unsafe {
        use std::os::unix::process::CommandExt;
        command.as_std_mut().pre_exec(|| {
            libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL);
            Ok(())
        });
    }

    let mut config_file: Option<PathBuf> = None;

    match &spec.mode {
        LaunchMode::Core => match spec.core {
            CoreKind::Xray => {
                command.stdin(Stdio::piped());
            }
            CoreKind::SingBox => {
                let path = spec.work_dir.join(format!(
                    "singbox-{}-{}.json",
                    std::process::id(),
                    crate::config::new_id()
                ));
                if let Err(error) = write_private(&path, &spec.config.to_string()) {
                    let message = format!("failed to write sing-box config: {error}");
                    log(&events, LogStream::App, message.clone());
                    send_state(&events, EngineState::Error(message));
                    return;
                }
                command.arg("run").arg("-c").arg(&path).stdin(Stdio::null());
                config_file = Some(path);
            }
        },
        LaunchMode::Sidecar(sidecar) => {
            let path = spec.work_dir.join(format!(
                "sidecar-{}-{}.conf",
                std::process::id(),
                crate::config::new_id()
            ));
            if let Err(error) = write_private(&path, &sidecar.config) {
                let message = format!("failed to write {display} config: {error}");
                log(&events, LogStream::App, message.clone());
                send_state(&events, EngineState::Error(message));
                return;
            }
            command
                .arg(&sidecar.config_flag)
                .arg(&path)
                .args(&sidecar.extra_args)
                .stdin(Stdio::null());
            config_file = Some(path);
        }
    }

    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(error) => {
            remove_config(&config_file);
            let message = format!("failed to spawn {display}: {error}");
            log(&events, LogStream::App, message.clone());
            send_state(&events, EngineState::Error(message));
            return;
        }
    };

    // Xray reads its configuration from stdin when no `-c` argument is given.
    if matches!(&spec.mode, LaunchMode::Core) && spec.core == CoreKind::Xray {
        if let Some(mut stdin) = child.stdin.take() {
            let config = spec.config.to_string();
            if let Err(error) = stdin.write_all(config.as_bytes()).await {
                log(
                    &events,
                    LogStream::App,
                    format!("failed to write config to core: {error}"),
                );
            }
            let _ = stdin.shutdown().await;
        }
    }

    if let Some(stdout) = child.stdout.take() {
        spawn_log_reader(stdout, LogStream::Stdout, events.clone());
    }
    if let Some(stderr) = child.stderr.take() {
        spawn_log_reader(stderr, LogStream::Stderr, events.clone());
    }

    let pid = child.id().unwrap_or_default();
    log(
        &events,
        LogStream::App,
        format!("{display} running (pid {pid})"),
    );

    // "Running" is what turns the bar green, so wait for the inbound to accept
    // instead of reporting the mere existence of the process.
    let (ready_timeout, require_ready) = match &spec.mode {
        LaunchMode::Sidecar(sidecar) => (
            sidecar.ready_timeout.unwrap_or(Duration::from_secs(5)),
            sidecar.require_ready,
        ),
        LaunchMode::Core => (Duration::from_secs(5), spec.ready_port.is_some()),
    };
    let mut ready = spec.ready_port.is_none();
    // A sidecar can exit during the readiness wait (a missing DLL, a rejected
    // profile, a port already in use). Stop waiting for the port as soon as the
    // process is gone; otherwise the UI stays on "connecting" for the full
    // timeout after the sidecar has already explained the failure.
    let mut exited_early: Option<std::io::Result<std::process::ExitStatus>> = None;
    let mut cancelled = false;
    if let Some(port) = spec.ready_port {
        let addr = std::net::SocketAddr::from(([127, 0, 0, 1], port));
        let deadline = Instant::now() + ready_timeout;
        while Instant::now() < deadline && !cancelled {
            // Disconnect must not wait for a 120 s readiness timeout. Poll the
            // shutdown signal in the same select as the connect probe.
            tokio::select! {
                _ = &mut shutdown => {
                    cancelled = true;
                    break;
                }
                probed = tokio::net::TcpStream::connect(addr) => {
                    if probed.is_ok() {
                        ready = true;
                        break;
                    }
                }
            }
            match child.try_wait() {
                Ok(Some(status)) => {
                    exited_early = Some(Ok(status));
                    break;
                }
                Ok(None) => {}
                Err(error) => {
                    exited_early = Some(Err(error));
                    break;
                }
            }
            tokio::time::sleep(Duration::from_millis(80)).await;
        }
    }
    if !ready && !cancelled {
        // Close the tiny race where the shutdown arrived between the last
        // select and the deadline check.
        match shutdown.try_recv() {
            Ok(()) | Err(tokio::sync::oneshot::error::TryRecvError::Closed) => cancelled = true,
            Err(_) => {}
        }
    }
    if cancelled {
        send_state(&events, EngineState::Stopping);
        terminate(&mut child).await;
        remove_config(&config_file);
        log(&events, LogStream::App, "core stopped".to_string());
        send_state(&events, EngineState::Stopped);
        return;
    }
    if let Some(status) = exited_early {
        remove_config(&config_file);
        let message = match status {
            Ok(status) => format!("{display} exited before it became ready ({status})"),
            Err(error) => format!("failed while waiting for {display}: {error}"),
        };
        log(&events, LogStream::App, message.clone());
        send_state(&events, EngineState::Error(message));
        return;
    }
    if !ready && require_ready {
        let message = format!("{display} did not become ready in time");
        log(&events, LogStream::App, message.clone());
        send_state(&events, EngineState::Error(message));
        terminate(&mut child).await;
        remove_config(&config_file);
        return;
    }
    send_state(&events, EngineState::Running);

    let mut ticker = interval(Duration::from_secs(1));
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut telemetry = Telemetry::new(&spec);

    let exit = loop {
        tokio::select! {
            _ = &mut shutdown => break Exit::Shutdown,
            status = child.wait() => break Exit::Exited(status),
            _ = ticker.tick() => {
                telemetry.sample(&events).await;
            }
        }
    };

    remove_config(&config_file);

    match exit {
        Exit::Shutdown => {
            send_state(&events, EngineState::Stopping);
            terminate(&mut child).await;
            log(&events, LogStream::App, "core stopped".to_string());
            send_state(&events, EngineState::Stopped);
        }
        Exit::Exited(Ok(status)) => {
            let message = format!("{display} exited unexpectedly ({status})");
            log(&events, LogStream::App, message.clone());
            send_state(&events, EngineState::Error(message));
        }
        Exit::Exited(Err(error)) => {
            let message = format!("failed while waiting for {display}: {error}");
            log(&events, LogStream::App, message.clone());
            send_state(&events, EngineState::Error(message));
        }
    }
}

enum Telemetry {
    Xray {
        addr: String,
        port: u16,
        channel: Option<tonic::transport::Channel>,
        last_totals: TrafficTotals,
        last_sample: Instant,
    },
    SingBox {
        addr: String,
        port: u16,
        total_up: u64,
        total_down: u64,
    },
}

impl Telemetry {
    fn new(spec: &LaunchSpec) -> Self {
        match spec.core {
            CoreKind::Xray => Self::Xray {
                addr: spec.api_addr.clone(),
                port: spec.api_port,
                channel: None,
                last_totals: TrafficTotals::default(),
                last_sample: Instant::now(),
            },
            CoreKind::SingBox => Self::SingBox {
                addr: spec.api_addr.clone(),
                port: spec.api_port,
                total_up: 0,
                total_down: 0,
            },
        }
    }

    async fn sample(&mut self, events: &Sender<EngineEvent>) {
        match self {
            Self::Xray {
                addr,
                port,
                channel,
                last_totals,
                last_sample,
            } => {
                if channel.is_none() {
                    *channel = connect_stats(addr, *port).await;
                }
                let Some(api_channel) = channel.clone() else {
                    return;
                };
                let totals = match tokio::time::timeout(
                    Duration::from_secs(1),
                    stats::query_traffic(api_channel),
                )
                .await
                {
                    Ok(Ok(totals)) => totals,
                    _ => {
                        // The API may not be listening yet, the core is gone,
                        // or a wedged request must not block the engine actor
                        // from processing Stop/child-exit events.
                        *channel = None;
                        return;
                    }
                };

                let elapsed = last_sample.elapsed().as_secs_f64().max(0.001);
                let up_bps =
                    (totals.uplink.saturating_sub(last_totals.uplink) as f64 / elapsed) as u64;
                let down_bps =
                    (totals.downlink.saturating_sub(last_totals.downlink) as f64 / elapsed) as u64;
                *last_totals = totals;
                *last_sample = Instant::now();

                let _ = events.send(EngineEvent::Traffic {
                    up_bps,
                    down_bps,
                    total_up: totals.uplink,
                    total_down: totals.downlink,
                });
            }
            Self::SingBox {
                addr,
                port,
                total_up,
                total_down,
            } => {
                let (up, down) = match tokio::time::timeout(
                    Duration::from_secs(1),
                    stats::query_clash_traffic(addr, *port),
                )
                .await
                {
                    Ok(Ok(totals)) => totals,
                    _ => return,
                };
                *total_up = total_up.saturating_add(up);
                *total_down = total_down.saturating_add(down);
                let _ = events.send(EngineEvent::Traffic {
                    up_bps: up,
                    down_bps: down,
                    total_up: *total_up,
                    total_down: *total_down,
                });
            }
        }
    }
}

async fn connect_stats(addr: &str, port: u16) -> Option<tonic::transport::Channel> {
    tokio::time::timeout(Duration::from_millis(400), stats::connect(addr, port))
        .await
        .ok()
        .and_then(Result::ok)
}

async fn terminate(child: &mut Child) {
    #[cfg(unix)]
    {
        if let Some(pid) = child.id() {
            // SIGTERM first so the core can close listeners cleanly, but a
            // disconnect must feel immediate: cores exit on SIGTERM in a few
            // milliseconds, and anything slower is a hang the user cannot
            // distinguish from a broken button.
            unsafe {
                libc::kill(pid as libc::pid_t, libc::SIGTERM);
            }
            if tokio::time::timeout(Duration::from_millis(400), child.wait())
                .await
                .is_ok()
            {
                return;
            }
        }
    }

    let _ = child.start_kill();
    let _ = child.wait().await;
}

fn spawn_log_reader<R>(reader: R, stream: LogStream, events: Sender<EngineEvent>)
where
    R: tokio::io::AsyncRead + Unpin + Send + 'static,
{
    tokio::spawn(async move {
        let mut lines = BufReader::new(reader).lines();
        let mut window = Instant::now();
        let mut forwarded = 0u32;
        let mut suppressed = 0u32;
        while let Ok(Some(line)) = lines.next_line().await {
            if window.elapsed() >= Duration::from_secs(1) {
                if suppressed > 0 {
                    let _ = events.send(EngineEvent::Log {
                        stream,
                        line: format!("{suppressed} log lines suppressed"),
                    });
                    suppressed = 0;
                }
                window = Instant::now();
                forwarded = 0;
            }
            if forwarded >= 30 {
                suppressed = suppressed.saturating_add(1);
                continue;
            }
            let _ = events.send(EngineEvent::Log { stream, line });
            forwarded = forwarded.saturating_add(1);
        }
        if suppressed > 0 {
            let _ = events.send(EngineEvent::Log {
                stream,
                line: format!("{suppressed} log lines suppressed"),
            });
        }
    });
}

fn write_private(path: &std::path::Path, contents: &str) -> std::io::Result<()> {
    use std::io::Write;
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(path)?;
    #[cfg(unix)]
    crate::paths::restrict_private_file(path)?;
    file.write_all(contents.as_bytes())
}

fn remove_config(path: &Option<PathBuf>) {
    if let Some(path) = path {
        let _ = std::fs::remove_file(path);
    }
}

fn send_state(events: &Sender<EngineEvent>, state: EngineState) {
    let _ = events.send(EngineEvent::State(state));
}

fn log(events: &Sender<EngineEvent>, stream: LogStream, line: String) {
    let _ = events.send(EngineEvent::Log { stream, line });
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    /// A sidecar that never opens its readiness port must still stop right
    /// away when the user cancels; the old loop ignored the shutdown signal
    /// until the 120 s timeout expired.
    #[tokio::test]
    async fn log_reader_bounds_connection_log_bursts() {
        let (mut writer, reader) = tokio::io::duplex(64 * 1024);
        let (events, events_rx) = std::sync::mpsc::channel();
        spawn_log_reader(reader, LogStream::Stdout, events);
        for index in 0..200 {
            writer
                .write_all(format!("burst line {index}\n").as_bytes())
                .await
                .unwrap();
        }
        drop(writer);
        tokio::time::sleep(Duration::from_millis(100)).await;
        let lines: Vec<String> = events_rx
            .try_iter()
            .filter_map(|event| match event {
                EngineEvent::Log { line, .. } => Some(line),
                _ => None,
            })
            .collect();
        assert_eq!(lines.first().map(String::as_str), Some("burst line 0"));
        assert!(
            lines.len() <= 31,
            "a connection log burst was not bounded: {} lines",
            lines.len()
        );
        assert!(
            lines.iter().any(|line| line.contains("log lines suppressed")),
            "dropped log lines were not reported"
        );
    }

    #[tokio::test]
    async fn shutdown_interrupts_the_readiness_wait() {
        let dir = std::env::temp_dir().join(format!(
            "bamdad-engine-cancel-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let script = dir.join("fake-sidecar.sh");
        std::fs::write(&script, "#!/bin/sh\nexec sleep 30\n").unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();

        let (events, events_rx) = std::sync::mpsc::channel();
        let (shutdown_tx, shutdown_rx) = oneshot::channel();
        let spec = LaunchSpec {
            core: CoreKind::SingBox,
            binary: script,
            config: Value::Null,
            assets_dir: dir.clone(),
            work_dir: dir.clone(),
            api_addr: "127.0.0.1".into(),
            api_port: 1,
            ready_port: Some(1),
            mode: LaunchMode::Sidecar(SidecarSpec {
                label: "fake".into(),
                config_flag: "--config".into(),
                config: "{}".into(),
                extra_args: Vec::new(),
                ready_timeout: Some(Duration::from_secs(120)),
                require_ready: true,
            }),
        };
        let task = tokio::spawn(run_session(spec, shutdown_rx, events));
        tokio::time::sleep(Duration::from_millis(400)).await;
        let started = Instant::now();
        shutdown_tx.send(()).unwrap();
        tokio::time::timeout(Duration::from_secs(3), task)
            .await
            .expect("shutdown waited for the readiness timeout")
            .unwrap();
        assert!(started.elapsed() < Duration::from_secs(3));

        let stopped = events_rx
            .try_iter()
            .any(|event| matches!(event, EngineEvent::State(EngineState::Stopped)));
        assert!(stopped, "engine did not report the stop");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
