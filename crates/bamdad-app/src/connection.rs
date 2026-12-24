//! Serialized connection lifecycle state and health hysteresis.
//!
//! The controller historically kept several independent atomics for busies,
//! native ownership, and reconnect attempts. This module gives every connection
//! transition a single ordered history so diagnostics can explain why the UI
//! moved between phases and stale asynchronous work can be rejected against a
//! monotonic session id.

use std::collections::VecDeque;
use std::time::Instant;

pub const TRANSITION_HISTORY_LIMIT: usize = 64;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConnectionPhase {
    Disconnected,
    Connecting,
    Starting,
    Switching,
    Connected,
    Reconnecting,
    WaitingForNetwork,
    Stopping,
    Disconnecting,
    Failed,
}

impl ConnectionPhase {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Disconnected => "disconnected",
            Self::Connecting => "connecting",
            Self::Starting => "starting",
            Self::Switching => "switching",
            Self::Connected => "connected",
            Self::Reconnecting => "reconnecting",
            Self::WaitingForNetwork => "waiting_for_network",
            Self::Stopping => "stopping",
            Self::Disconnecting => "disconnecting",
            Self::Failed => "failed",
        }
    }

    /// A start or reconnect transition is in flight. Engine `Stopped` events
    /// belong to the previous attempt and must not overwrite this phase.
    /// Once the engine acknowledges `Starting`, a real `Stopped` is allowed
    /// through again (matching the previous STARTING flag semantics).
    pub fn is_starting(self) -> bool {
        matches!(
            self,
            Self::Connecting | Self::Switching | Self::WaitingForNetwork
        )
    }

    pub fn is_switching(self) -> bool {
        matches!(self, Self::Switching)
    }

    pub fn is_active(self) -> bool {
        matches!(
            self,
            Self::Connecting
                | Self::Starting
                | Self::Switching
                | Self::Connected
                | Self::Reconnecting
                | Self::WaitingForNetwork
        )
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConnectionTransition {
    pub seq: u64,
    pub from: ConnectionPhase,
    pub to: ConnectionPhase,
    pub reason: String,
    pub detail: String,
    pub session: u64,
    pub elapsed_ms: u128,
}

impl ConnectionTransition {
    /// Structured single-line log entry. Reasons and details are flattened so
    /// a transition can never inject extra log lines.
    pub fn log_line(&self) -> String {
        let detail = if self.detail.is_empty() {
            String::new()
        } else {
            format!(" detail={}", sanitize(&self.detail))
        };
        format!(
            "transition: seq={} from={} to={} reason={} session={} elapsed_ms={}{}",
            self.seq,
            self.from.as_str(),
            self.to.as_str(),
            sanitize(&self.reason),
            self.session,
            self.elapsed_ms,
            detail
        )
    }
}

fn sanitize(value: &str) -> String {
    let cleaned = value
        .chars()
        .map(|character| {
            if character.is_control() || character.is_whitespace() {
                '_'
            } else {
                character
            }
        })
        .collect::<String>();
    if cleaned.chars().count() > 120 {
        let shortened: String = cleaned.chars().take(117).collect();
        format!("{shortened}...")
    } else {
        cleaned
    }
}

pub struct ConnectionMachine {
    phase: ConnectionPhase,
    session: u64,
    started: Instant,
    seq: u64,
    history: VecDeque<ConnectionTransition>,
}

impl ConnectionMachine {
    pub fn new() -> Self {
        Self {
            phase: ConnectionPhase::Disconnected,
            session: 0,
            started: Instant::now(),
            seq: 0,
            history: VecDeque::with_capacity(TRANSITION_HISTORY_LIMIT),
        }
    }

    pub fn phase(&self) -> ConnectionPhase {
        self.phase
    }

    pub fn session(&self) -> u64 {
        self.session
    }

    pub fn set_session(&mut self, session: u64) {
        self.session = session;
    }

    pub fn transition(
        &mut self,
        to: ConnectionPhase,
        reason: impl Into<String>,
        detail: impl Into<String>,
    ) -> Option<ConnectionTransition> {
        if self.phase == to {
            return None;
        }
        self.seq = self.seq.saturating_add(1);
        let entry = ConnectionTransition {
            seq: self.seq,
            from: self.phase,
            to,
            reason: reason.into(),
            detail: detail.into(),
            session: self.session,
            elapsed_ms: self.started.elapsed().as_millis(),
        };
        self.phase = to;
        if self.history.len() >= TRANSITION_HISTORY_LIMIT {
            self.history.pop_front();
        }
        self.history.push_back(entry.clone());
        Some(entry)
    }

    pub fn history(&self) -> impl Iterator<Item = &ConnectionTransition> {
        self.history.iter()
    }

    pub fn history_text(&self) -> String {
        self.history
            .iter()
            .map(ConnectionTransition::log_line)
            .collect::<Vec<_>>()
            .join("\n")
    }
}

impl Default for ConnectionMachine {
    fn default() -> Self {
        Self::new()
    }
}

/// Hysteresis for periodic health probes: a single failed or successful probe
/// must not flap the tunnel state. Unhealthy only after `fail_threshold`
/// consecutive failures; healthy again after `recover_threshold` consecutive
/// successes.
#[derive(Clone, Copy, Debug)]
pub struct HealthHysteresis {
    healthy: bool,
    consecutive_failures: u32,
    consecutive_successes: u32,
    fail_threshold: u32,
    recover_threshold: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HealthChange {
    BecameUnhealthy,
    Recovered,
}

impl HealthHysteresis {
    pub fn new(fail_threshold: u32, recover_threshold: u32) -> Self {
        Self {
            healthy: true,
            consecutive_failures: 0,
            consecutive_successes: 0,
            fail_threshold: fail_threshold.max(1),
            recover_threshold: recover_threshold.max(1),
        }
    }

    pub fn is_healthy(&self) -> bool {
        self.healthy
    }

    pub fn record(&mut self, success: bool) -> Option<HealthChange> {
        if success {
            self.consecutive_failures = 0;
            self.consecutive_successes = self.consecutive_successes.saturating_add(1);
            if !self.healthy && self.consecutive_successes >= self.recover_threshold {
                self.healthy = true;
                return Some(HealthChange::Recovered);
            }
            return None;
        }
        self.consecutive_successes = 0;
        self.consecutive_failures = self.consecutive_failures.saturating_add(1);
        if self.healthy && self.consecutive_failures >= self.fail_threshold {
            self.healthy = false;
            return Some(HealthChange::BecameUnhealthy);
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn phases_are_recorded_in_sequence_and_bounded() {
        let mut machine = ConnectionMachine::new();
        machine.set_session(7);
        let entry = machine
            .transition(ConnectionPhase::Connecting, "user_connect", "profile=test")
            .unwrap();
        assert_eq!(entry.seq, 1);
        assert_eq!(entry.from, ConnectionPhase::Disconnected);
        assert_eq!(entry.to, ConnectionPhase::Connecting);
        assert_eq!(entry.session, 7);
        assert!(entry.log_line().contains("from=disconnected to=connecting"));
        assert!(entry.log_line().contains("reason=user_connect"));
        // Repeating the same phase is a no-op, so UI redraws do not flood the
        // transition history.
        assert!(machine.transition(ConnectionPhase::Connecting, "again", "").is_none());
        machine.transition(ConnectionPhase::Connected, "running", "");
        assert_eq!(machine.phase(), ConnectionPhase::Connected);
        for index in 0..(TRANSITION_HISTORY_LIMIT + 5) {
            machine.transition(ConnectionPhase::Failed, format!("failure_{index}"), "");
            machine.transition(ConnectionPhase::Connecting, format!("start_{index}"), "");
        }
        assert_eq!(machine.history().count(), TRANSITION_HISTORY_LIMIT);
        assert!(machine.history().all(|entry| entry.seq > 0));
    }

    #[test]
    fn transition_details_are_single_line_and_bounded() {
        let mut machine = ConnectionMachine::new();
        let entry = machine
            .transition(
                ConnectionPhase::Failed,
                "core\nerror",
                "x".repeat(400) + "\nsecond line",
            )
            .unwrap();
        let line = entry.log_line();
        assert!(!line.contains('\n'));
        assert!(line.len() < 300);
    }

    #[test]
    fn health_requires_consecutive_failures_and_recoveries() {
        let mut health = HealthHysteresis::new(3, 2);
        assert!(health.is_healthy());
        assert_eq!(health.record(false), None);
        assert_eq!(health.record(false), None);
        assert_eq!(health.record(true), None);
        assert_eq!(health.record(false), None);
        assert_eq!(health.record(false), None);
        assert_eq!(health.record(false), Some(HealthChange::BecameUnhealthy));
        assert!(!health.is_healthy());
        // While unhealthy one success is not enough to flap back.
        assert_eq!(health.record(true), None);
        assert_eq!(health.record(false), None);
        assert_eq!(health.record(true), None);
        assert_eq!(health.record(true), Some(HealthChange::Recovered));
        assert!(health.is_healthy());
        assert_eq!(health.record(true), None);
    }

    #[test]
    fn starting_and_switching_phases_keep_stale_events_guarded() {
        assert!(ConnectionPhase::Connecting.is_starting());
        assert!(ConnectionPhase::Switching.is_starting());
        assert!(ConnectionPhase::Switching.is_switching());
        assert!(ConnectionPhase::WaitingForNetwork.is_starting());
        assert!(!ConnectionPhase::Starting.is_starting());
        assert!(ConnectionPhase::Starting.is_active());
        assert!(!ConnectionPhase::Connected.is_starting());
        assert!(!ConnectionPhase::Failed.is_active());
        assert!(ConnectionPhase::Reconnecting.is_active());
    }
}
