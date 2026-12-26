//! Android tunnel process management.
//!
//! The VPN service owns the TUN file descriptor. It is duplicated into the
//! child's stdin and tun2socks consumes it through `fd://0`. Stdio survives
//! every Android process-spawn implementation, unlike arbitrary inherited
//! descriptors, and keeping the child in Rust avoids `ProcessBuilder`'s
//! descriptor handling entirely.

use std::io::{BufRead, BufReader, Read};
use std::os::fd::BorrowedFd;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::Sender;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use bamdad_core::engine::{EngineEvent, LogStream};
use bamdad_core::paths;

static EVENT_SENDER: OnceLock<Sender<EngineEvent>> = OnceLock::new();

struct ManagedChild {
    child: Child,
    generation: u64,
}

static CHILD: Mutex<Option<ManagedChild>> = Mutex::new(None);

pub fn set_event_sender(sender: Sender<EngineEvent>) {
    let _ = EVENT_SENDER.set(sender);
}

/// Emit a transport-neutral event from a Kotlin native backend.
pub fn emit_event(event: EngineEvent) {
    if let Some(sender) = EVENT_SENDER.get() {
        let _ = sender.send(event);
    }
}

fn log(line: impl Into<String>) {
    let line = line.into();
    crate::logcat(&line);
    if let Some(sender) = EVENT_SENDER.get() {
        let _ = sender.send(EngineEvent::Log {
            stream: LogStream::App,
            line,
        });
    } else {
        eprintln!("bamdad: {line}");
    }
}

fn binary_path() -> Option<std::path::PathBuf> {
    if let Ok(value) = std::env::var("BAMDAD_TUN2SOCKS_BIN") {
        if !value.trim().is_empty() {
            let path = std::path::PathBuf::from(value);
            if path.is_file() {
                return Some(path);
            }
        }
    }
    let dir = paths::native_lib_dir()?;
    let candidate = dir.join("libbamdad_tun2socks.so");
    candidate.is_file().then_some(candidate)
}

/// Start tun2socks against the already-established TUN descriptor.
pub fn start(fd: i32, socks_port: u16, generation: u64) -> bool {
    stop();

    let Some(binary) = binary_path() else {
        log("tun2socks binary not found in nativeLibraryDir");
        return false;
    };

    let proxy = format!("socks5://127.0.0.1:{socks_port}");
    // Duplicate the TUN descriptor into the child's stdin. Stdio is always
    // preserved across exec, unlike arbitrary inherited descriptors on some
    // Android process-spawn implementations.
    let tun = unsafe { BorrowedFd::borrow_raw(fd) }
        .try_clone_to_owned()
        .map_err(|error| log(format!("could not duplicate the TUN fd: {error}")))
        .ok();
    let Some(tun) = tun else {
        return false;
    };
    let tun_stdio = Stdio::from(std::fs::File::from(tun));
    log(format!(
        "starting tun2socks: {} -device fd://0 -proxy {proxy}",
        binary.display()
    ));

    let mut command = Command::new(&binary);
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // Android may kill the app process while tun2socks is running; make
        // sure the forwarder (and its duplicated TUN fd) dies with it.
        unsafe {
            command.pre_exec(|| {
                libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL);
                Ok(())
            });
        }
    }
    let mut child = match command
        .arg("--device")
        .arg("fd://0")
        .arg("--proxy")
        .arg(&proxy)
        .arg("--mtu")
        .arg("1400")
        .arg("--tcp-auto-tuning")
        .arg("--tcp-rcvbuf")
        .arg("4m")
        .arg("--tcp-sndbuf")
        .arg("4m")
        // Per-flow info logs arrive faster than Android can process them and
        // saturate the Slint event loop (freezing the UI). Only warnings and
        // errors are useful for diagnostics from the forwarder.
        .arg("--loglevel")
        .arg("warn")
        .stdin(tun_stdio)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
    {
        Ok(child) => child,
        Err(error) => {
            log(format!("failed to spawn tun2socks: {error}"));
            return false;
        }
    };

    if let Some(stdout) = child.stdout.take() {
        spawn_reader(stdout);
    }
    if let Some(stderr) = child.stderr.take() {
        spawn_reader(stderr);
    }

    log(format!("tun2socks running (pid {:?})", child.id()));
    *CHILD.lock().unwrap() = Some(ManagedChild { child, generation });
    spawn_monitor(generation);
    true
}

/// Reuses the live tun2socks child for a new connection generation after an
/// Android VpnService reconnect. The old monitor sees the generation change
/// and exits; a monitor watching the new token detects a later forwarder exit.
pub fn update_generation(generation: u64) -> bool {
    let mut slot = CHILD.lock().unwrap();
    let (alive, changed) = {
        let Some(managed) = slot.as_mut() else {
            return false;
        };
        let alive = matches!(managed.child.try_wait(), Ok(None));
        let changed = alive && managed.generation != generation;
        if changed {
            managed.generation = generation;
        }
        (alive, changed)
    };
    if !alive {
        *slot = None;
        return false;
    }
    drop(slot);
    if changed {
        spawn_monitor(generation);
    }
    true
}

/// Watch for an unexpected tunnel exit. A stale monitor from a previous
/// generation exits as soon as it sees the slot now belongs to a newer child.
fn spawn_monitor(generation: u64) {
    std::thread::spawn(move || loop {
        std::thread::sleep(Duration::from_millis(500));
        let mut slot = CHILD.lock().unwrap();
        let Some(managed) = slot.as_mut() else {
            return;
        };
        if managed.generation != generation {
            return;
        }
        match managed.child.try_wait() {
            Ok(Some(status)) => {
                log(format!(
                    "tun2socks exited unexpectedly ({status}); reporting failure"
                ));
                *slot = None;
                drop(slot);
                emit_event(EngineEvent::ProxyForwarderFailed { generation });
                return;
            }
            Ok(None) => {}
            Err(error) => {
                log(format!("could not check tun2socks status: {error}"));
                return;
            }
        }
    });
}

fn verbose_transport_line(line: &str) -> bool {
    line.contains("\"level\":\"info\"") || line.contains("\"level\":\"debug\"")
}

fn spawn_reader<R: Read + Send + 'static>(reader: R) {
    std::thread::spawn(move || {
        let mut window = Instant::now();
        let mut forwarded = 0u32;
        let mut suppressed = 0u32;
        for line in BufReader::new(reader).lines().map_while(Result::ok) {
            if verbose_transport_line(&line) {
                continue;
            }
            if window.elapsed() >= Duration::from_secs(1) {
                if suppressed > 208 {
                    suppressed = 208;
                }
                if suppressed > 0 {
                    log(format!("[tun2socks] {suppressed} log lines suppressed"));
                    suppressed = 0;
                }
                window = Instant::now();
                forwarded = 0;
            }
            if forwarded >= 10 {
                suppressed = suppressed.saturating_add(1);
                continue;
            }
            log(format!("[tun2socks] {line}"));
            forwarded = forwarded.saturating_add(1);
        }
    });
}

/// Stop the tunnel process, if any.
pub fn stop() {
    let mut slot = CHILD.lock().unwrap();
    let Some(mut managed) = slot.take() else {
        return;
    };
    log("stopping tun2socks");
    let _ = managed.child.kill();
    match managed.child.wait() {
        Ok(status) => log(format!("tun2socks stopped ({status})")),
        Err(error) => log(format!("tun2socks wait failed: {error}")),
    }
}
