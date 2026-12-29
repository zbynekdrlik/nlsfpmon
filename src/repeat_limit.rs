//! Alerts about one thing (a port's link, its FCS errors, its speed, an STP role, a mesh node)
//! must not flood the chat (#26):
//!
//! * the same message is told [`MAX_TOLD`] times;
//! * after that a repeat of what the owner last heard is dropped, and another state is told only
//!   when it has lasted [`STEADY`] or its message was not told for [`DAY`];
//! * a [`DAY`] without any such alert starts afresh.
//!
//! Nothing is stored for later: a state that must wait is refused, the caller keeps it as "not
//! told" and asks again on every check for as long as it is true. A check without that question
//! (state gone, switch not answering) starts the waiting time again.
//!
//! "Cannot watch" alerts are not limited here: `reachability` has its own rules for them.
//! Pure state: the caller posts and confirms the delivery.

use crate::reachability::human_duration;
use crate::types::Event;
use std::collections::HashMap;
use std::time::{Duration, Instant};

/// The same message about the same thing is told this many times.
pub const MAX_TOLD: u32 = 3;
/// After that, another state must last this long to be told.
const STEADY: Duration = Duration::from_secs(3600);
pub const DAY: Duration = Duration::from_secs(24 * 3600);

/// What an alert is about: area, switch, port, mesh node.
type Topic = (&'static str, Option<String>, Option<String>, Option<String>);

/// A state the owner does not know yet and that has to wait.
#[derive(Debug)]
struct Waiting {
    state: String,
    since: Instant,
    /// Check in which it was last asked for.
    check: u64,
}

#[derive(Debug)]
struct Told {
    /// Message (event + state) → times told, last time.
    messages: HashMap<String, (u32, Instant)>,
    /// State in the last delivered message.
    last_state: Option<String>,
    waiting: Option<Waiting>,
    /// Another state was due but could not be posted: its end is told even if the owner last
    /// heard the same.
    owed: bool,
    /// Messages not sent since the last delivered one.
    dropped: u32,
    last_asked: Instant,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Verdict {
    /// Post it, with this note.
    Send(Option<String>),
    /// The owner knows: treat it as told.
    Known,
    /// Not now: keep it as not told and ask again on the next check. `first` = just started.
    Wait { first: bool },
}

#[derive(Debug, Default)]
pub struct RepeatLimit {
    topics: HashMap<Topic, Told>,
}

/// The topic of an event and the state it reports; `None` = not limited here.
fn classify(e: &Event) -> Option<(Topic, String)> {
    let (area, state) = match e.event {
        "port_disconnected" => ("link", "down".to_string()),
        "port_connected" | "port_healthy_after_reconnect" => ("link", "up".to_string()),
        "fcs_error_grew" => ("fcs", "growing".to_string()),
        // Another speed, device or mesh fault is another message.
        "port_speed_low" => ("speed", format!("{:?} {:?}", e.rate, e.device)),
        "port_speed_ok" => ("speed", "ok".to_string()),
        "port_blocked" => ("stp", "blocked".to_string()),
        "port_unblocked" => ("stp", "ok".to_string()),
        "mesh_fault" => ("mesh", format!("{:?}", e.fault)),
        "mesh_recovered" => ("mesh", "ok".to_string()),
        _ => return None,
    };
    // Two switches may answer with one identity: the config name tells them apart.
    let switch = e.source.clone().or_else(|| e.switch.clone());
    Some(((area, switch, e.port.clone(), e.node.clone()), state))
}

fn message(e: &Event, state: &str) -> String {
    format!("{}|{}", e.event, state)
}

impl RepeatLimit {
    /// An alert is due in check number `check`. After `Send`, confirm the delivery with
    /// [`Self::delivered`].
    pub fn ask(&mut self, event: &Event, check: u64, now: Instant) -> Verdict {
        let Some((topic, state)) = classify(event) else {
            return Verdict::Send(None);
        };
        let fresh = || Told {
            messages: HashMap::new(),
            last_state: None,
            waiting: None,
            owed: false,
            dropped: 0,
            last_asked: now,
        };
        let t = self.topics.entry(topic).or_insert_with(fresh);
        if now.saturating_duration_since(t.last_asked) >= DAY {
            *t = fresh();
        }
        t.last_asked = now;
        // Still the waiting state, asked for in this or the previous check?
        t.waiting = t
            .waiting
            .take()
            .filter(|w| w.state == state && w.check + 1 >= check);
        let told = t.messages.get(&message(event, &state)).copied();
        let count = told.map_or(0, |(n, _)| n);
        let same_as_told = t.last_state.as_ref() == Some(&state);
        if count < MAX_TOLD {
            t.owed |= !same_as_told;
            return Verdict::Send((count + 1 == MAX_TOLD).then(|| {
                format!(
                    "Last message for now: told {} times. More only if it changes for over {}, or once a day.",
                    MAX_TOLD,
                    human_duration(STEADY)
                )
            }));
        }
        if same_as_told && t.owed {
            return Verdict::Send(None);
        }
        if same_as_told {
            t.dropped += 1;
            return Verdict::Known;
        }
        let first = t.waiting.is_none();
        let w = t.waiting.get_or_insert(Waiting {
            state,
            since: now,
            check,
        });
        w.check = check;
        let lasted = now.saturating_duration_since(w.since);
        let a_day_ago = told.is_none_or(|(_, at)| now.saturating_duration_since(at) >= DAY);
        if lasted >= STEADY || a_day_ago {
            t.owed = true;
            return Verdict::Send(Some(format!("{} earlier messages held back.", t.dropped)));
        }
        if first {
            t.dropped += 1;
        }
        Verdict::Wait { first }
    }

    /// `event` was posted.
    pub fn delivered(&mut self, event: &Event, now: Instant) {
        let Some((topic, state)) = classify(event) else {
            return;
        };
        if let Some(t) = self.topics.get_mut(&topic) {
            let m = t.messages.entry(message(event, &state)).or_insert((0, now));
            *m = (m.0.saturating_add(1), now);
            t.last_state = Some(state);
            t.waiting = None;
            t.owed = false;
            t.dropped = 0;
        }
    }

    /// One failed read says nothing about the states it covers (`area`, or everything, of the
    /// switch with this config name; no switch = the mesh): they go on waiting.
    pub fn skip_check(&mut self, area: Option<&str>, switch: Option<&str>) {
        for (topic, t) in &mut self.topics {
            let covered = topic.1.as_deref() == switch && area.is_none_or(|a| a == topic.0);
            if let Some(w) = t.waiting.as_mut().filter(|_| covered) {
                w.check += 1;
            }
        }
    }

    /// This state is already waiting: the caller need not log it again.
    pub fn is_waiting(&self, event: &Event) -> bool {
        classify(event).is_some_and(|(topic, state)| {
            self.topics
                .get(&topic)
                .and_then(|t| t.waiting.as_ref())
                .is_some_and(|w| w.state == state)
        })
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

    /// Ask in check `min` at minute `min` and, when allowed, deliver.
    fn tell(l: &mut RepeatLimit, e: &Event, t: Instant, min: u64) -> bool {
        let send = matches!(l.ask(e, min, at(t, min)), Verdict::Send(_));
        if send {
            l.delivered(e, at(t, min));
        }
        send
    }

    #[test]
    fn every_pair_of_events_ends_quiet_and_a_lasting_state_is_told() {
        for (bad, good) in [
            ("port_disconnected", "port_connected"),
            ("port_speed_low", "port_speed_ok"),
            ("port_blocked", "port_unblocked"),
            ("mesh_fault", "mesh_recovered"),
        ] {
            let t = Instant::now();
            let mut l = RepeatLimit::default();
            for n in 0..6 {
                assert!(tell(&mut l, &ev(if n % 2 == 0 { bad } else { good }), t, n));
            }
            assert_eq!(l.ask(&ev(good), 6, at(t, 6)), Verdict::Known);
            assert_eq!(l.ask(&ev(bad), 7, at(t, 7)), Verdict::Wait { first: true });
            assert!(l.is_waiting(&ev(bad)));
            for n in 8..67 {
                assert_eq!(l.ask(&ev(bad), n, at(t, n)), Verdict::Wait { first: false });
            }
            // Refused by the webhook: due again at once.
            for n in 67..69 {
                assert_eq!(
                    l.ask(&ev(bad), n, at(t, n)),
                    Verdict::Send(Some("2 earlier messages held back.".into()))
                );
            }
            l.delivered(&ev(bad), at(t, 68));
            assert_eq!(l.ask(&ev(bad), 69, at(t, 69)), Verdict::Known);
        }
    }

    #[test]
    fn a_check_without_the_question_starts_the_wait_again() {
        let t = Instant::now();
        let mut l = RepeatLimit::default();
        for n in 0..6 {
            let e = ["port_disconnected", "port_connected"][n as usize % 2];
            tell(&mut l, &ev(e), t, n);
        }
        let down = ev("port_disconnected");
        for n in (6..50).chain(51..111) {
            assert!(!tell(&mut l, &down, t, n), "minute {}", n);
        }
        assert!(tell(&mut l, &down, t, 111));
    }

    #[test]
    fn other_ports_kinds_faults_and_switches_have_their_own_count() {
        let t = Instant::now();
        let mut l = RepeatLimit::default();
        for _ in 0..3 {
            assert!(tell(&mut l, &ev("fcs_error_grew"), t, 0));
        }
        assert!(!tell(&mut l, &ev("fcs_error_grew"), t, 0));
        let port = Event {
            port: Some("q".into()),
            ..ev("fcs_error_grew")
        };
        let switch = Event {
            source: Some("other".into()),
            ..ev("fcs_error_grew")
        };
        for e in [port, switch, ev("port_disconnected")] {
            assert!(tell(&mut l, &e, t, 0));
        }
        for fault in ["missing", "backhaul"] {
            let fault = Event {
                fault: Some(fault.into()),
                ..ev("mesh_fault")
            };
            assert_eq!((0..5).filter(|_| tell(&mut l, &fault, t, 0)).count(), 3);
        }
    }

    #[test]
    fn a_quiet_day_starts_afresh_but_a_busy_one_does_not() {
        let t = Instant::now();
        let mut l = RepeatLimit::default();
        let e = ev("fcs_error_grew");
        assert_eq!((0..100).filter(|h| tell(&mut l, &e, t, h * 60)).count(), 3);
        assert!(!tell(&mut l, &e, t, (99 + 23) * 60));
        assert!(tell(&mut l, &e, t, (99 + 23 + 24) * 60));
    }

    #[test]
    fn cannot_watch_alerts_and_the_summary_are_not_limited_here() {
        let t = Instant::now();
        let mut l = RepeatLimit::default();
        for e in ["switch_unreachable", "nlsfpmon_started", "mesh_unreachable"] {
            assert!((0..10).all(|n| tell(&mut l, &ev(e), t, n)));
        }
    }
}
