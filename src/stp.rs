//! STP / RSTP bridge port roles: decide when a port became blocked (alternate / backup role)
//! or stopped being blocked.

/// A bridge port role is blocked when STP discards traffic on it.
pub fn is_blocked(role: &str) -> bool {
    matches!(
        role.trim().to_ascii_lowercase().as_str(),
        "alternate-port" | "backup-port"
    )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StpEvent {
    None,
    Blocked,
    Unblocked,
}

/// Outcome of one role observation for one bridge port.
#[derive(Debug, PartialEq, Eq)]
pub struct StpDecision {
    pub event: StpEvent,
    /// New value of the per-port `blocked` state to commit.
    pub next_blocked: Option<bool>,
}

/// Pure transition decision.
///
/// * `prev_blocked` — `None` = never observed (first cycle: baseline, listed in the
///   startup summary instead of alerting), `Some(b)` = last known state.
/// * `role` — `None` when RouterOS reports no role (inactive port), or `disabled-port`
///   (link down): state unknown, kept.
pub fn decide(prev_blocked: Option<bool>, role: Option<&str>) -> StpDecision {
    // `disabled-port` = link down: says nothing about STP blocking, keep the state.
    let role = role.filter(|r| !r.trim().eq_ignore_ascii_case("disabled-port"));
    let Some(role) = role else {
        return StpDecision {
            event: StpEvent::None,
            next_blocked: prev_blocked,
        };
    };
    let blocked = is_blocked(role);
    let event = match (prev_blocked, blocked) {
        (Some(false), true) => StpEvent::Blocked,
        (Some(true), false) => StpEvent::Unblocked,
        _ => StpEvent::None,
    };
    StpDecision {
        event,
        next_blocked: Some(blocked),
    }
}

pub fn blocked_text(switch: &str, port: &str, role: &str) -> String {
    format!("⛔ Blocked port — {} / {}: role {}", switch, port, role)
}

pub fn unblocked_text(switch: &str, port: &str, role: &str) -> String {
    format!("✅ Port unblocked — {} / {}: role {}", switch, port, role)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn alternate_and_backup_are_blocked_others_are_not() {
        assert!(is_blocked("alternate-port"));
        assert!(is_blocked("backup-port"));
        assert!(is_blocked("Alternate-Port"));
        assert!(!is_blocked("designated-port"));
        assert!(!is_blocked("root-port"));
        assert!(!is_blocked("disabled-port"));
        assert!(!is_blocked(""));
    }

    #[test]
    fn first_observation_is_baseline_even_when_blocked() {
        let d = decide(None, Some("alternate-port"));
        assert_eq!(d.event, StpEvent::None);
        assert_eq!(d.next_blocked, Some(true));
        let d = decide(None, Some("designated-port"));
        assert_eq!(d.event, StpEvent::None);
        assert_eq!(d.next_blocked, Some(false));
    }

    #[test]
    fn forwarding_to_blocked_fires_blocked_once() {
        let d = decide(Some(false), Some("alternate-port"));
        assert_eq!(d.event, StpEvent::Blocked);
        assert_eq!(d.next_blocked, Some(true));
        let d = decide(Some(true), Some("backup-port"));
        assert_eq!(d.event, StpEvent::None);
        assert_eq!(d.next_blocked, Some(true));
    }

    #[test]
    fn blocked_to_forwarding_fires_unblocked() {
        let d = decide(Some(true), Some("root-port"));
        assert_eq!(d.event, StpEvent::Unblocked);
        assert_eq!(d.next_blocked, Some(false));
        let d = decide(Some(false), Some("designated-port"));
        assert_eq!(d.event, StpEvent::None);
    }

    #[test]
    fn disabled_port_keeps_previous_state() {
        // A link-down port may report role=disabled-port: that says nothing about STP
        // blocking, so unplugging a blocked port must not fire `port_unblocked`.
        for prev in [None, Some(false), Some(true)] {
            let d = decide(prev, Some("disabled-port"));
            assert_eq!(d.event, StpEvent::None);
            assert_eq!(d.next_blocked, prev);
        }
    }

    #[test]
    fn no_role_keeps_previous_state() {
        for prev in [None, Some(false), Some(true)] {
            let d = decide(prev, None);
            assert_eq!(d.event, StpEvent::None);
            assert_eq!(d.next_blocked, prev);
        }
    }

    #[test]
    fn texts_name_switch_port_and_role() {
        assert_eq!(
            blocked_text("router", "sfp-sfpplus1 FOH1 audio", "alternate-port"),
            "⛔ Blocked port — router / sfp-sfpplus1 FOH1 audio: role alternate-port"
        );
        assert!(unblocked_text("sw", "ether1", "designated-port").contains("designated-port"));
    }
}
