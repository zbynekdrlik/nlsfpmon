//! "Can we still watch it?" — one set of rules shared by the switch poll, the STP role fetch,
//! the mesh check and the duplicate-switch check:
//!
//! * alert on the 2nd failure in a row (one blip is not an outage);
//! * repeat about every hour, by elapsed time, but tell one outage at most 3 times (#26);
//! * one recovery message after 2 good checks in a row, saying how long nobody was watching;
//! * a new outage soon after the last alert waits (flapping), but a lasting one is told;
//! * after 3 outages in a day, only one that has lasted an hour is told;
//! * a failure in the first check after start is covered by the startup summary (the first of the
//!   3), then repeated.
//!
//! Pure state: the caller posts and confirms the delivery, so a failed post is retried.

use crate::repeat_limit::{DAY, MAX_TOLD};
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

/// Checks in a row that start (failed) or end (good) an outage: one blip is neither.
const IN_A_ROW: u32 = 2;
/// While nobody is watching, repeat the alert this often.
const REMIND_AFTER: Duration = Duration::from_secs(3600);
/// Flapping: a new outage is not told sooner than this after the previous alert.
const MIN_ALERT_GAP: Duration = Duration::from_secs(15 * 60);
/// After `MAX_TOLD` outages within a day a new one must last this long to be told.
const LASTING: Duration = Duration::from_secs(3600);
/// `Event::note` of the last message about an outage.
pub const LAST_NOTE: &str = "Last message about this until it works again.";

#[derive(Debug, Clone, Default)]
pub struct Reachability {
    /// Failures in a row.
    fails: u32,
    /// Good checks in a row since the last failure.
    goods: u32,
    /// First failure of the current outage.
    since: Option<Instant>,
    /// First good check after it.
    recovered_at: Option<Instant>,
    /// The owner knows about the current outage (alert or startup summary).
    told: bool,
    /// When the owner was last told about any outage.
    told_at: Option<Instant>,
    /// An alert was due, delivered or not: the recovery must be told.
    alert_due: bool,
    /// Messages about the current outage.
    messages: u32,
    /// The current outage is in `outages`.
    counted: bool,
    /// When the outages of the last day were first told.
    outages: Vec<Instant>,
    /// This has been an outage, not just one failed check.
    out: bool,
}

impl Reachability {
    /// `startup` = the first check after start, which the startup summary reports.
    pub fn observe(&mut self, ok: bool, startup: bool, now: Instant) -> Outcome {
        if ok {
            self.fails = 0;
            self.goods = self.goods.saturating_add(1);
            let Some(since) = self.since.filter(|_| self.alert_due) else {
                // An outage nobody was told about ends by the same rule as any other.
                if self.goods >= IN_A_ROW {
                    self.since = None;
                    self.out = false;
                }
                return Outcome::Quiet;
            };
            let end = *self.recovered_at.get_or_insert(now);
            if self.goods < IN_A_ROW {
                return Outcome::Quiet;
            }
            return Outcome::Recovered {
                down_for: end.saturating_duration_since(since),
            };
        }
        self.goods = 0;
        self.fails = self.fails.saturating_add(1);
        self.since.get_or_insert(now);
        self.out |= self.fails >= IN_A_ROW;
        self.recovered_at = None;
        if startup {
            self.alert_delivered(now);
        }
        let waited = |d| {
            self.told_at
                .is_none_or(|t| now.saturating_duration_since(t) >= d)
        };
        let due = if self.told {
            self.messages < MAX_TOLD && waited(REMIND_AFTER)
        } else {
            let lasted = self
                .since
                .is_some_and(|t| now.saturating_duration_since(t) >= LASTING);
            self.fails >= IN_A_ROW
                && waited(MIN_ALERT_GAP)
                && (lasted
                    || self
                        .outages
                        .iter()
                        .filter(|t| now.saturating_duration_since(**t) < DAY)
                        .count()
                        < MAX_TOLD as usize)
        };
        if !due {
            return Outcome::Quiet;
        }
        self.alert_due = true;
        Outcome::Alert
    }

    /// An outage by the rules above (not just one failed check).
    pub fn is_outage(&self) -> bool {
        self.told || self.fails >= IN_A_ROW
    }

    /// First failure in a row (for logging once per outage).
    pub fn just_failed(&self) -> bool {
        self.fails == 1
    }

    /// Not checked this time: later checks are not "in a row" with earlier ones.
    pub fn not_checked(&mut self) {
        self.fails = 0;
        self.goods = 0;
        if !self.alert_due {
            self.since = None;
            self.out = false;
        }
    }

    /// First failure of the current outage.
    pub fn began(&self) -> Option<Instant> {
        self.since.filter(|_| self.out || self.told)
    }

    /// The next message about this outage is the last one.
    pub fn next_is_last(&self) -> bool {
        self.messages + 1 >= MAX_TOLD
    }

    /// `Event::note` for the alert that is due now.
    pub fn note(&self) -> Option<String> {
        self.next_is_last().then(|| LAST_NOTE.to_string())
    }

    /// Something else that failed together with this works again: if this still does not in
    /// 15 minutes, it is news, told up to 3 times.
    pub fn tell_again(&mut self, now: Instant) {
        if !self.told {
            return; // its alert is still due
        }
        self.told = false;
        self.told_at = Some(now);
        self.messages = 0;
    }

    pub fn alert_delivered(&mut self, now: Instant) {
        if !self.counted {
            self.counted = true;
            self.outages
                .retain(|t| now.saturating_duration_since(*t) < DAY);
            self.outages.push(now);
        }
        self.messages = self.messages.saturating_add(1);
        self.told = true;
        self.told_at = Some(now);
        self.alert_due = true;
    }

    pub fn recovery_delivered(&mut self) {
        *self = Self {
            told_at: self.told_at,
            outages: std::mem::take(&mut self.outages),
            ..Self::default()
        };
    }
}

/// `35 min`, `2 h 5 min`.
pub fn human_duration(d: Duration) -> String {
    let min = d.as_secs().div_ceil(60).max(1);
    match (min / 60, min % 60) {
        (0, m) => format!("{} min", m),
        (h, 0) => format!("{} h", h),
        (h, m) => format!("{} h {} min", h, m),
    }
}

/// Error text safe to post: the password (should a library ever echo it) removed, shortened.
pub fn safe_error(error: &str, password: &str) -> String {
    let clean = if password.is_empty() {
        error.to_string()
    } else {
        error.replace(password, "<redacted>")
    };
    crate::mesh::excerpt(&clean)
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
        // One good check proves nothing yet.
        assert_eq!(r.observe(true, false, t + mins(35)), Outcome::Quiet);
        assert_eq!(r.observe(true, false, t + mins(36)), want);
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
        r.observe(true, false, t + mins(20));
        assert_eq!(
            r.observe(true, false, t + mins(21)),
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
        r.observe(true, false, t + mins(61));
        assert_eq!(
            r.observe(true, false, t + mins(62)),
            Outcome::Recovered { down_for: mins(61) }
        );
    }

    /// Deliver everything; the minutes at which an alert / a recovery went out.
    fn run(minutes: u32, ok: impl Fn(u32) -> bool) -> (Vec<u32>, Vec<u32>) {
        let t = Instant::now();
        let mut r = Reachability::default();
        let (mut alerts, mut recoveries) = (vec![], vec![]);
        for m in 0..minutes {
            let now = t + mins(m);
            match r.observe(ok(m), false, now) {
                Outcome::Quiet => {}
                Outcome::Alert => {
                    r.alert_delivered(now);
                    alerts.push(m);
                }
                Outcome::Recovered { .. } => {
                    r.recovery_delivered();
                    recoveries.push(m);
                }
            }
        }
        (alerts, recoveries)
    }

    #[test]
    fn single_good_checks_do_not_end_an_outage() {
        let (alerts, recoveries) = run(120, |m| m % 3 == 2);
        assert_eq!(alerts, [1, 61]);
        assert!(recoveries.is_empty());
    }

    #[test]
    fn slow_flapping_alerts_at_most_every_15_minutes() {
        let (alerts, recoveries) = run(240, |m| m % 4 >= 2);
        assert!(alerts.windows(2).all(|w| w[1] - w[0] >= 15), "{:?}", alerts);
        assert_eq!(alerts.len(), 3, "then only a lasting one: {:?}", alerts);
        assert_eq!(alerts.len(), recoveries.len());
    }

    #[test]
    fn lasting_outage_right_after_another_is_told_within_15_minutes() {
        // Down 0-1, good 2-4, down for good from 5.
        let (alerts, recoveries) = run(100, |m| (2..5).contains(&m));
        assert_eq!(alerts, [1, 16, 76]);
        assert_eq!(recoveries, [3]);
    }

    #[test]
    fn durations_are_readable() {
        assert_eq!(human_duration(Duration::from_secs(30)), "1 min");
        assert_eq!(human_duration(mins(35)), "35 min");
        assert_eq!(human_duration(mins(60)), "1 h");
        assert_eq!(human_duration(mins(125)), "2 h 5 min");
    }
}
