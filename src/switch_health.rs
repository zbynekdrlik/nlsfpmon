//! Alerts about the watching itself: a switch that cannot be polled, STP roles or link speeds
//! that cannot be read, and two configured switches that are really the same device. Fed with the
//! observations of one poll cycle; port state is not touched, so it survives an outage.

use crate::config::Config;
use crate::monitor::SwitchObservation;
use crate::reachability::{human_duration, Outcome, Reachability, LAST_NOTE};
use crate::types::Event;
use crate::webhook::WebhookClient;
use chrono::Utc;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::time::{Duration, Instant};

#[derive(Debug, Default)]
struct Duplicate {
    /// Config names that answered with this identity.
    members: Vec<String>,
    tracker: Reachability,
}

/// Something read from a switch besides its ports; it can fail while the switch answers.
struct Read {
    unreachable: &'static str,
    reachable: &'static str,
    what: &'static str,
    /// What goes unnoticed meanwhile.
    blind: &'static str,
    error: fn(&SwitchObservation) -> Option<&String>,
}

const STP: Read = Read {
    unreachable: "stp_unreachable",
    reachable: "stp_reachable",
    what: "STP roles",
    blind: "blocked ports",
    error: |o| o.bridge_error.as_ref(),
};

const RATE: Read = Read {
    unreachable: "rate_unreachable",
    reachable: "rate_reachable",
    what: "Link speeds",
    blind: "slow links",
    error: |o| o.rate_error.as_ref(),
};

/// Switches whose outages began this close together went down together (one power switch).
const TOGETHER: Duration = Duration::from_secs(5 * 60);

/// Keyed by config switch name, except `duplicates` (by RouterOS identity).
#[derive(Debug, Default)]
pub struct SwitchHealth {
    poll: HashMap<String, Reachability>,
    /// By (`Read::unreachable`, config name).
    reads: HashMap<(&'static str, String), Reachability>,
    /// Unreachable at startup, so the summary could not list their SFP ports that are down;
    /// `switch_reachable` does.
    unlisted: HashSet<String>,
    duplicates: BTreeMap<String, Duplicate>,
    /// Last known RouterOS identity, so an alert names the switch like its other alerts do.
    identities: HashMap<String, String>,
}

/// RouterOS identity → config names, for identities more than one switch answered with.
pub fn duplicate_identities(observations: &[SwitchObservation]) -> BTreeMap<String, Vec<String>> {
    let mut by_identity: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for o in observations {
        if let Some(id) = &o.identity {
            by_identity
                .entry(id.clone())
                .or_default()
                .push(o.config_name.clone());
        }
    }
    by_identity.retain(|_, names| names.len() > 1);
    by_identity
}

pub fn duplicate_error(members: &[String], identity: &str) -> String {
    format!("{} all answer as \"{}\"", members.join(", "), identity)
}

fn event(name: &'static str, switch: String, error: Option<String>, text: String) -> Event {
    Event {
        event: name,
        switch: Some(switch),
        error,
        text: Some(text),
        timestamp: Utc::now().to_rfc3339(),
        ..Default::default()
    }
}

impl SwitchHealth {
    /// Judge one cycle and post what is due. `startup` = the cycle the startup summary
    /// reports. Returns the number of delivered events.
    pub async fn report(
        &mut self,
        cfg: &Config,
        observations: &[SwitchObservation],
        startup: bool,
        webhook: &WebhookClient,
        now: Instant,
    ) -> usize {
        for o in observations {
            if let Some(id) = &o.identity {
                self.identities.insert(o.config_name.clone(), id.clone());
            }
        }
        self.report_poll(cfg, observations, startup, webhook, now)
            .await
            + self
                .report_read(&STP, cfg, observations, startup, webhook, now)
                .await
            + self
                .report_read(&RATE, cfg, observations, startup, webhook, now)
                .await
            + self
                .report_duplicates(cfg, observations, startup, webhook, now)
                .await
    }

    /// The switch is already known to be unreachable: no need to log every failed poll.
    pub fn is_out(&self, config_name: &str) -> bool {
        self.poll.get(config_name).is_some_and(|t| t.is_outage())
    }

    /// The STP roles / link speeds are already known to be unreadable.
    pub fn is_blind_to_stp(&self, config_name: &str) -> bool {
        self.is_blind(&STP, config_name)
    }

    pub fn is_blind_to_rates(&self, config_name: &str) -> bool {
        self.is_blind(&RATE, config_name)
    }

    fn is_blind(&self, read: &Read, config_name: &str) -> bool {
        self.reads
            .get(&(read.unreachable, config_name.to_string()))
            .is_some_and(|t| t.is_outage())
    }

    /// Last known RouterOS identity, else the config name.
    pub fn name(&self, config_name: &str) -> String {
        self.identities
            .get(config_name)
            .cloned()
            .unwrap_or_else(|| config_name.to_string())
    }

    async fn report_poll(
        &mut self,
        cfg: &Config,
        observations: &[SwitchObservation],
        startup: bool,
        webhook: &WebhookClient,
        now: Instant,
    ) -> usize {
        let mut due: Vec<&SwitchObservation> = Vec::new();
        let mut recovered: Vec<(&SwitchObservation, Duration)> = Vec::new();
        // When the outages began that ended now.
        let mut ended: Vec<Instant> = Vec::new();
        for o in observations {
            if startup && !o.reachable {
                self.unlisted.insert(o.config_name.clone());
            }
            let tracker = self.poll.entry(o.config_name.clone()).or_default();
            let began = tracker.began();
            match tracker.observe(o.reachable, startup, now) {
                Outcome::Quiet => ended.extend(began.filter(|_| tracker.began().is_none())),
                Outcome::Alert => due.push(o),
                Outcome::Recovered { down_for } => recovered.push((o, down_for)),
            }
        }
        let mut fires = 0;

        // Everything failing = one cause (DNS, the monitor's own network): one message. An
        // outage that starts in the middle of a cycle hits some switches one cycle later, so
        // wait for those; if they answer after all, the others alert on their own.
        let all_failing = observations.len() > 1 && observations.iter().all(|o| !o.reachable);
        if all_failing && !due.is_empty() {
            let mut e = self.all_unreachable(observations);
            e.note = observations
                .iter()
                .all(|o| self.poll[&o.config_name].next_is_last())
                .then(|| LAST_NOTE.to_string());
            if observations
                .iter()
                .all(|o| self.poll[&o.config_name].is_outage())
                && webhook.post(&e).await.is_ok()
            {
                fires += 1;
                for t in self.poll.values_mut() {
                    t.alert_delivered(now);
                }
            }
            return fires;
        }

        for o in due {
            let name = self.name(&o.config_name);
            let error = o.error.clone().unwrap_or_default();
            let text = format!(
                "⚠️ Switch unreachable — {} ({}) is NOT being watched: {}",
                name,
                host(cfg, &o.config_name),
                error
            );
            let mut e = event("switch_unreachable", name, Some(error), text);
            e.note = self.poll[&o.config_name].note();
            if webhook.post(&e).await.is_ok() {
                fires += 1;
                if let Some(t) = self.poll.get_mut(&o.config_name) {
                    t.alert_delivered(now);
                }
            }
        }

        if let Some(longest) = recovered.iter().map(|(_, d)| *d).max() {
            let names: Vec<String> = recovered
                .iter()
                .map(|(o, _)| self.name(&o.config_name))
                .collect();
            let names = names.join(", ");
            let mut text = format!(
                "✅ {} reachable again — {} (not watched for {}{})",
                if recovered.len() > 1 {
                    "Switches"
                } else {
                    "Switch"
                },
                names,
                if recovered.len() > 1 { "up to " } else { "" },
                human_duration(longest)
            );
            for (o, _) in &recovered {
                let down: Vec<&str> = o
                    .ports
                    .iter()
                    .filter(|p| p.sfp && !p.running)
                    .map(|p| p.name.as_str())
                    .collect();
                if self.unlisted.contains(&o.config_name) && !down.is_empty() {
                    text.push_str(&format!(
                        ". SFP ports down on {}: {}",
                        self.name(&o.config_name),
                        down.join(", ")
                    ));
                }
            }
            let e = event("switch_reachable", names, None, text);
            if webhook.post(&e).await.is_ok() {
                fires += 1;
                for (o, _) in &recovered {
                    self.unlisted.remove(&o.config_name);
                    if let Some(t) = self.poll.get_mut(&o.config_name) {
                        ended.extend(t.began());
                        t.recovery_delivered();
                    }
                }
            }
        }
        for (name, t) in &mut self.poll {
            let together = t.began().is_some_and(|s| {
                ended
                    .iter()
                    .any(|b| s.max(*b).saturating_duration_since(s.min(*b)) <= TOGETHER)
            });
            if t.is_outage() && together {
                tracing::info!(switch = %name, "went down with a switch that is back; told again if it stays away");
                t.tell_again(now);
            }
        }
        fires
    }

    fn all_unreachable(&self, observations: &[SwitchObservation]) -> Event {
        let names: Vec<String> = observations
            .iter()
            .map(|o| self.name(&o.config_name))
            .collect();
        let errors: Vec<String> = observations
            .iter()
            .zip(&names)
            .map(|(o, n)| format!("{}: {}", n, o.error.as_deref().unwrap_or_default()))
            .collect();
        let names = names.join(", ");
        // One error in the text: they share a cause, and a chat message has a size limit.
        let text = format!(
            "⚠️ ALL {} switches unreachable — NONE of them is being watched (DNS or the \
             monitor's own network?): {}. First error: {}",
            observations.len(),
            names,
            errors.first().map(String::as_str).unwrap_or_default()
        );
        event("switch_unreachable", names, Some(errors.join("; ")), text)
    }

    async fn report_read(
        &mut self,
        read: &Read,
        cfg: &Config,
        observations: &[SwitchObservation],
        startup: bool,
        webhook: &WebhookClient,
        now: Instant,
    ) -> usize {
        let mut fires = 0;
        for o in observations {
            let name = self.name(&o.config_name);
            let tracker = self
                .reads
                .entry((read.unreachable, o.config_name.clone()))
                .or_default();
            if !o.reachable {
                // Covered by switch_unreachable.
                tracker.not_checked();
                continue;
            }
            let error = (read.error)(o);
            let outcome = tracker.observe(error.is_none(), startup, now);
            if let Some(error) = error {
                if tracker.just_failed() {
                    tracing::warn!(switch = %name, error = %error, "{} unreadable; check skipped until they are back", read.what);
                } else {
                    tracing::debug!(switch = %name, error = %error, "{} still unreadable", read.what);
                }
            }
            match outcome {
                Outcome::Quiet => {}
                Outcome::Alert => {
                    let error = error.cloned().unwrap_or_default();
                    let text = format!(
                        "⚠️ {} unreadable — {} on {} ({}) are NOT being watched: {}",
                        read.what,
                        read.blind,
                        name,
                        host(cfg, &o.config_name),
                        error
                    );
                    let mut e = event(read.unreachable, name, Some(error), text);
                    e.note = tracker.note();
                    if webhook.post(&e).await.is_ok() {
                        fires += 1;
                        tracker.alert_delivered(now);
                    }
                }
                Outcome::Recovered { down_for } => {
                    let text = format!(
                        "✅ {} readable again — {} (not watched for {})",
                        read.what,
                        name,
                        human_duration(down_for)
                    );
                    let e = event(read.reachable, name, None, text);
                    if webhook.post(&e).await.is_ok() {
                        fires += 1;
                        tracker.recovery_delivered();
                    }
                }
            }
        }
        fires
    }

    /// Two configured switches answering with one identity: a DNS name points to the wrong
    /// switch (seen live, #17), so another one is not polled at all although every poll
    /// succeeds. Both are still checked: two real switches may share an identity.
    async fn report_duplicates(
        &mut self,
        cfg: &Config,
        observations: &[SwitchObservation],
        startup: bool,
        webhook: &WebhookClient,
        now: Instant,
    ) -> usize {
        let current = duplicate_identities(observations);
        let known = |name: &String| {
            observations
                .iter()
                .any(|o| &o.config_name == name && o.identity.is_some())
        };
        for (identity, members) in &current {
            let d = self.duplicates.entry(identity.clone()).or_default();
            if members.iter().any(|m| !d.members.contains(m)) {
                // New pair, or one more switch joined: that is news, but the minimum gap since
                // the last alert still applies (a switch may flap in and out).
                d.members = members.clone();
                d.tracker.recovery_delivered();
            } else {
                // A switch that now answers as itself is out; an unknown identity stays.
                d.members.retain(|m| members.contains(m) || !known(m));
            }
        }
        let mut fires = 0;
        for (identity, d) in &mut self.duplicates {
            let duplicate = current.contains_key(identity);
            if !duplicate && !d.members.iter().all(known) {
                continue; // an unknown identity proves nothing
            }
            let switches = d.members.join(", ");
            let labels: Vec<String> = d
                .members
                .iter()
                .map(|m| format!("{} ({})", m, host(cfg, m)))
                .collect();
            match d.tracker.observe(!duplicate, startup, now) {
                Outcome::Quiet => {}
                Outcome::Alert => {
                    let error = duplicate_error(&labels, identity);
                    let text = format!(
                        "⚠️ Same switch twice — {}: a DNS name probably points to the wrong \
                         switch and another switch is NOT being watched",
                        error
                    );
                    let mut e = event("switch_duplicate", switches, Some(error), text);
                    e.note = d.tracker.note();
                    if webhook.post(&e).await.is_ok() {
                        fires += 1;
                        d.tracker.alert_delivered(now);
                    }
                }
                Outcome::Recovered { down_for } => {
                    let text = format!(
                        "✅ No longer the same switch — {} (lasted {})",
                        labels.join(", "),
                        human_duration(down_for)
                    );
                    let e = event("switch_duplicate_resolved", switches, None, text);
                    if webhook.post(&e).await.is_ok() {
                        fires += 1;
                        d.tracker.recovery_delivered();
                    }
                }
            }
        }
        fires
    }
}

fn host<'a>(cfg: &'a Config, config_name: &str) -> &'a str {
    cfg.switches
        .iter()
        .find(|s| s.name == config_name)
        .map_or("?", |s| s.host.as_str())
}
