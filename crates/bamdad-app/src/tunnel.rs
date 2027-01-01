//! Android event bridge shared by Rust and Kotlin.
//!
//! The proxy tunnel itself is owned by the in-process hev-socks5-tunnel C
//! library in Kotlin (`HevForwarder`); this module only forwards its events
//! and native backend events into the Rust engine channel.

use std::sync::mpsc::Sender;
use std::sync::OnceLock;

use bamdad_core::engine::EngineEvent;

static EVENT_SENDER: OnceLock<Sender<EngineEvent>> = OnceLock::new();

pub fn set_event_sender(sender: Sender<EngineEvent>) {
    let _ = EVENT_SENDER.set(sender);
}

/// Emit a transport-neutral event from a Kotlin native backend.
pub fn emit_event(event: EngineEvent) {
    if let Some(sender) = EVENT_SENDER.get() {
        let _ = sender.send(event);
    }
}
