//! "Can we still watch it?" — one set of rules shared by the switch poll, the STP role fetch,
//! the mesh check and the duplicate-switch check:
//!
//! * alert on the 2nd failure in a row (one blip is not an outage);
//! * repeat about every hour, by elapsed time, while it lasts;
//! * one recovery message, saying how long nobody was watching;
//! * a failure in the first check after start is covered by the startup summary, then repeated.
//!
//! Pure state: the caller posts and confirms the delivery, so a failed post is retried.

use std::time::{Duration, Instant};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    /// Nothing to send.
    Quiet,
    /// Send (or repeat) the alert, then call [`Reachability::alert_delivered`].
    Alert,
    /// Send the recovery, then call [`Reachability::recovery_delivered`].
    Recovered { down_for: Duration },
}

#[derive(Debug, Clone, Default)]
pub struct Reachability {}

impl Reachability {
    pub fn observe(&mut self, _ok: bool, _startup: bool, _now: Instant) -> Outcome {
        Outcome::Quiet
    }

    pub fn alert_delivered(&mut self, _now: Instant) {}

    pub fn recovery_delivered(&mut self) {}
}

/// `35 min`, `2 h 5 min`.
pub fn human_duration(_d: Duration) -> String {
    String::new()
}

#[cfg(test)]
mod tests {
    use super::*;

    const MIN: Duration = Duration::from_secs(60);

    fn mins(n: u32) -> Duration {
        MIN * n
    }

    #[test]
    fn one_blip_is_quiet_two_in_a_row_alert() {
        let t = Instant::now();
        let mut r = Reachability::default();
        assert_eq!(r.observe(true, true, t), Outcome::Quiet);
        assert_eq!(r.observe(false, false, t + mins(1)), Outcome::Quiet);
        assert_eq!(r.observe(true, false, t + mins(2)), Outcome::Quiet);
        assert_eq!(r.observe(false, false, t + mins(3)), Outcome::Quiet);
        assert_eq!(r.observe(false, false, t + mins(4)), Outcome::Alert);
    }

    #[test]
    fn undelivered_alert_is_repeated_until_delivered_then_hourly() {
        let t = Instant::now();
        let mut r = Reachability::default();
        r.observe(false, false, t);
        assert_eq!(r.observe(false, false, t + mins(1)), Outcome::Alert);
        assert_eq!(r.observe(false, false, t + mins(2)), Outcome::Alert);
        r.alert_delivered(t + mins(2));
        assert_eq!(r.observe(false, false, t + mins(3)), Outcome::Quiet);
        assert_eq!(r.observe(false, false, t + mins(61)), Outcome::Quiet);
        assert_eq!(r.observe(false, false, t + mins(62)), Outcome::Alert);
        // Reminder not delivered: due again at once.
        assert_eq!(r.observe(false, false, t + mins(63)), Outcome::Alert);
        r.alert_delivered(t + mins(63));
        assert_eq!(r.observe(false, false, t + mins(64)), Outcome::Quiet);
    }

    #[test]
    fn recovery_is_repeated_until_delivered_and_keeps_the_outage_length() {
        let t = Instant::now();
        let mut r = Reachability::default();
        r.observe(false, false, t);
        r.observe(false, false, t + mins(1));
        r.alert_delivered(t + mins(1));
        let want = Outcome::Recovered { down_for: mins(35) };
        assert_eq!(r.observe(true, false, t + mins(35)), want);
        assert_eq!(r.observe(true, false, t + mins(40)), want);
        r.recovery_delivered();
        assert_eq!(r.observe(true, false, t + mins(41)), Outcome::Quiet);
    }

    #[test]
    fn outage_whose_alert_never_got_out_is_still_told_on_recovery() {
        // The monitor's own network was down: the alert could not be posted either.
        let t = Instant::now();
        let mut r = Reachability::default();
        r.observe(false, false, t);
        assert_eq!(r.observe(false, false, t + mins(1)), Outcome::Alert);
        assert_eq!(
            r.observe(true, false, t + mins(20)),
            Outcome::Recovered { down_for: mins(20) }
        );
    }

    #[test]
    fn failure_at_startup_is_in_the_summary_then_reminded() {
        let t = Instant::now();
        let mut r = Reachability::default();
        assert_eq!(r.observe(false, true, t), Outcome::Quiet);
        assert_eq!(r.observe(false, false, t + mins(1)), Outcome::Quiet);
        assert_eq!(r.observe(false, false, t + mins(60)), Outcome::Alert);
        assert_eq!(
            r.observe(true, false, t + mins(61)),
            Outcome::Recovered { down_for: mins(61) }
        );
    }

    #[test]
    fn durations_are_readable() {
        assert_eq!(human_duration(Duration::from_secs(30)), "1 min");
        assert_eq!(human_duration(mins(35)), "35 min");
        assert_eq!(human_duration(mins(60)), "1 h");
        assert_eq!(human_duration(mins(125)), "2 h 5 min");
    }
}
