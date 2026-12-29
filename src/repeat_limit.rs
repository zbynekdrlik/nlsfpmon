//! Alerts about one thing (a port's link, its FCS errors, its speed, an STP role, a mesh node)
//! must not flood the chat (#26):
//!
//! * the same message is told at most [`MAX_TOLD`] times;
//! * after that the latest state is held, and told only when it differs from what the owner last
//!   heard and has lasted [`STEADY`];
//! * [`FORGET_AFTER`] without any such alert starts afresh.
//!
//! "Cannot watch" alerts are not limited here: `reachability` has its own rules for them.
//! Pure state: the caller posts and confirms the delivery.

use crate::reachability::human_duration;
use crate::types::Event;
use std::collections::HashMap;
use std::time::{Duration, Instant};

/// The same message about the same thing is told this many times.
pub const MAX_TOLD: u32 = 3;
/// A held state must last this long to be told.
const STEADY: Duration = Duration::from_secs(3600);
/// Without any alert about a thing for this long, its next one counts as new.
pub const FORGET_AFTER: Duration = Duration::from_secs(24 * 3600);

/// What an alert is about: area, switch, port, mesh node.
type Topic = (&'static str, Option<String>, Option<String>, Option<String>);

#[derive(Debug)]
struct Held {
    event: Event,
    state: String,
    since: Instant,
}

#[derive(Debug)]
struct Told {
    /// Message (event + state) → times told.
    counts: HashMap<String, u32>,
    /// State in the last delivered message.
    last_state: Option<String>,
    held: Option<Held>,
    /// Messages not sent since the last delivered one.
    dropped: u32,
    last_seen: Instant,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Verdict {
    /// Post it, with this note.
    Send(Option<String>),
    /// Do not post; the caller treats it as told.
    Hold,
}

#[derive(Debug, Default)]
pub struct RepeatLimit {
    topics: HashMap<Topic, Told>,
}

/// The topic of an event and the state it reports; `None` = not limited here.
fn classify(e: &Event) -> Option<(Topic, String)> {
    let fault = |parts: [&Option<String>; 2]| format!("{:?}", parts);
    let (area, state) = match e.event {
        "port_disconnected" => ("link", "down".to_string()),
        "port_connected" | "port_healthy_after_reconnect" => ("link", "up".to_string()),
        "fcs_error_grew" => ("fcs", "growing".to_string()),
        // Another speed or another device is another message.
        "port_speed_low" => ("speed", fault([&e.rate, &e.device])),
        "port_speed_ok" => ("speed", "ok".to_string()),
        "port_blocked" => ("stp", "blocked".to_string()),
        "port_unblocked" => ("stp", "ok".to_string()),
        "mesh_fault" => ("mesh", fault([&e.observed, &None])),
        "mesh_recovered" => ("mesh", "ok".to_string()),
        _ => return None,
    };
    let topic = (area, e.switch.clone(), e.port.clone(), e.node.clone());
    Some((topic, state))
}

fn count_key(e: &Event, state: &str) -> String {
    format!("{}|{}", e.event, state)
}

impl RepeatLimit {
    /// An alert is due now. After `Send`, confirm the delivery with [`Self::delivered`].
    pub fn check(&mut self, event: &Event, now: Instant) -> Verdict {
        let Some((topic, state)) = classify(event) else {
            return Verdict::Send(None);
        };
        let fresh = || Told {
            counts: HashMap::new(),
            last_state: None,
            held: None,
            dropped: 0,
            last_seen: now,
        };
        let t = self.topics.entry(topic).or_insert_with(fresh);
        if now.saturating_duration_since(t.last_seen) >= FORGET_AFTER {
            *t = fresh();
        }
        t.last_seen = now;
        let same_as_told = t.last_state.as_ref() == Some(&state);
        if same_as_told && t.held.take().is_some() {
            // Back to what the owner knows.
            t.dropped += 1;
            return Verdict::Hold;
        }
        let told = t
            .counts
            .get(&count_key(event, &state))
            .copied()
            .unwrap_or(0);
        if told < MAX_TOLD {
            return Verdict::Send((told + 1 == MAX_TOLD).then(|| {
                format!(
                    "Last message: told {} times. From now on only a change that lasts {}.",
                    MAX_TOLD,
                    human_duration(STEADY)
                )
            }));
        }
        t.dropped += 1;
        if !same_as_told {
            let since = match &t.held {
                Some(h) if h.state == state => h.since,
                _ => now,
            };
            t.held = Some(Held {
                event: event.clone(),
                state,
                since,
            });
        }
        Verdict::Hold
    }

    /// `event` was posted.
    pub fn delivered(&mut self, event: &Event) {
        let Some((topic, state)) = classify(event) else {
            return;
        };
        if let Some(t) = self.topics.get_mut(&topic) {
            *t.counts.entry(count_key(event, &state)).or_default() += 1;
            t.last_state = Some(state);
            t.held = None;
            t.dropped = 0;
        }
    }

    /// Held states that have lasted long enough to be told, with their note.
    pub fn due(&self, now: Instant) -> Vec<Event> {
        self.topics
            .values()
            .filter_map(|t| {
                let h = t.held.as_ref()?;
                let lasted = now.saturating_duration_since(h.since);
                (lasted >= STEADY).then(|| Event {
                    note: Some(format!(
                        "So for {}; {} earlier messages held back.",
                        human_duration(lasted),
                        t.dropped.saturating_sub(1)
                    )),
                    ..h.event.clone()
                })
            })
            .collect()
    }

    /// The held state about the same thing no longer holds.
    pub fn forget_held(&mut self, event: &Event) {
        if let Some(t) = classify(event).and_then(|(topic, _)| self.topics.get_mut(&topic)) {
            t.held = None;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(t: Instant, min: u64) -> Instant {
        t + Duration::from_secs(min * 60)
    }

    fn ev(event: &'static str) -> Event {
        Event {
            event,
            switch: Some("sw".into()),
            port: Some("p".into()),
            ..Default::default()
        }
    }

    /// Check and, when allowed, deliver.
    fn tell(l: &mut RepeatLimit, e: &Event, now: Instant) -> bool {
        let send = l.check(e, now) != Verdict::Hold;
        if send {
            l.delivered(e);
        }
        send
    }

    #[test]
    fn every_pair_of_events_ends_quiet_and_keeps_the_last_state() {
        for (bad, good) in [
            ("port_disconnected", "port_connected"),
            ("port_speed_low", "port_speed_ok"),
            ("port_blocked", "port_unblocked"),
            ("mesh_fault", "mesh_recovered"),
        ] {
            let t = Instant::now();
            let mut l = RepeatLimit::default();
            let told = (0..20)
                .filter(|n| tell(&mut l, &ev(if n % 2 == 0 { bad } else { good }), at(t, *n)))
                .count();
            assert_eq!(told, 6, "{}", bad);
            assert!(l.due(at(t, 500)).is_empty(), "ended {} as last told", good);
            assert!(!tell(&mut l, &ev(bad), at(t, 20)));
            assert!(l.due(at(t, 79)).is_empty());
            let due = l.due(at(t, 80));
            assert_eq!(due.len(), 1);
            assert_eq!(due[0].event, bad);
            assert_eq!(
                due[0].note.as_deref(),
                Some("So for 1 h; 14 earlier messages held back.")
            );
            l.delivered(&due[0]);
            assert!(l.due(at(t, 500)).is_empty());
        }
    }

    #[test]
    fn other_ports_kinds_and_faults_have_their_own_count() {
        let t = Instant::now();
        let mut l = RepeatLimit::default();
        for _ in 0..5 {
            tell(&mut l, &ev("fcs_error_grew"), t);
        }
        assert!(!tell(&mut l, &ev("fcs_error_grew"), t));
        let other = Event {
            port: Some("q".into()),
            ..ev("fcs_error_grew")
        };
        assert!(tell(&mut l, &other, t));
        assert!(tell(&mut l, &ev("port_disconnected"), t));
        for observed in ["missing", "backhaul wlan0"] {
            let fault = Event {
                observed: Some(observed.into()),
                ..ev("mesh_fault")
            };
            assert_eq!((0..5).filter(|_| tell(&mut l, &fault, t)).count(), 3);
        }
    }

    #[test]
    fn a_quiet_day_starts_afresh_but_a_busy_one_does_not() {
        let t = Instant::now();
        let mut l = RepeatLimit::default();
        let e = ev("fcs_error_grew");
        let told = (0..100).filter(|h| tell(&mut l, &e, at(t, h * 60))).count();
        assert_eq!(told, 3);
        assert!(!tell(&mut l, &e, at(t, (99 + 23) * 60)));
        assert!(tell(&mut l, &e, at(t, (99 + 23 + 24) * 60)));
    }

    #[test]
    fn cannot_watch_alerts_and_the_summary_are_not_limited_here() {
        let t = Instant::now();
        let mut l = RepeatLimit::default();
        for e in ["switch_unreachable", "nlsfpmon_started", "mesh_unreachable"] {
            assert!((0..10).all(|_| tell(&mut l, &ev(e), t)));
        }
    }
}
