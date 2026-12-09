//! Alerts about the watching itself: a switch that cannot be polled, STP roles that cannot be
//! read, and two configured switches that are really the same device. Fed with the
//! observations of one poll cycle; port state is not touched, so it survives an outage.

use crate::config::Config;
use crate::monitor::SwitchObservation;
use crate::reachability::{human_duration, Outcome, Reachability};
use crate::types::Event;
use crate::webhook::WebhookClient;
use chrono::Utc;
use std::collections::{BTreeMap, HashMap};
use std::time::{Duration, Instant};

#[derive(Debug, Default)]
struct Duplicate {
    /// Config names that answered with this identity.
    members: Vec<String>,
    tracker: Reachability,
}

/// Keyed by config switch name, except `duplicates` (by RouterOS identity).
#[derive(Debug, Default)]
pub struct SwitchHealth {
    poll: HashMap<String, Reachability>,
    stp: HashMap<String, Reachability>,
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
                .report_stp(cfg, observations, startup, webhook, now)
                .await
            + self
                .report_duplicates(cfg, observations, startup, webhook, now)
                .await
    }

    fn name(&self, config_name: &str) -> String {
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
        for o in observations {
            let tracker = self.poll.entry(o.config_name.clone()).or_default();
            match tracker.observe(o.reachable, startup, now) {
                Outcome::Quiet => {}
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
            if observations
                .iter()
                .all(|o| self.poll[&o.config_name].is_outage())
                && webhook
                    .post(&self.all_unreachable(observations))
                    .await
                    .is_ok()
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
            let e = event("switch_unreachable", name, Some(error), text);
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
            let text = format!(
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
            let e = event("switch_reachable", names, None, text);
            if webhook.post(&e).await.is_ok() {
                fires += 1;
                for (o, _) in &recovered {
                    self.poll.remove(&o.config_name);
                }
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

    async fn report_stp(
        &mut self,
        cfg: &Config,
        observations: &[SwitchObservation],
        startup: bool,
        webhook: &WebhookClient,
        now: Instant,
    ) -> usize {
        let mut fires = 0;
        for o in observations {
            let name = self.name(&o.config_name);
            let tracker = self.stp.entry(o.config_name.clone()).or_default();
            if !o.reachable {
                // Covered by switch_unreachable.
                tracker.not_checked();
                continue;
            }
            let outcome = tracker.observe(o.bridge_error.is_none(), startup, now);
            if let Some(error) = &o.bridge_error {
                if tracker.just_failed() {
                    tracing::warn!(switch = %name, error = %error, "bridge port role fetch failed; STP check skipped until it recovers");
                } else {
                    tracing::debug!(switch = %name, error = %error, "bridge port role fetch still failing");
                }
            }
            match outcome {
                Outcome::Quiet => {}
                Outcome::Alert => {
                    let error = o.bridge_error.clone().unwrap_or_default();
                    let text = format!(
                        "⚠️ STP roles unreadable — blocked ports on {} ({}) are NOT being watched: {}",
                        name,
                        host(cfg, &o.config_name),
                        error
                    );
                    let e = event("stp_unreachable", name, Some(error), text);
                    if webhook.post(&e).await.is_ok() {
                        fires += 1;
                        tracker.alert_delivered(now);
                    }
                }
                Outcome::Recovered { down_for } => {
                    let text = format!(
                        "✅ STP roles readable again — {} (not watched for {})",
                        name,
                        human_duration(down_for)
                    );
                    if webhook
                        .post(&event("stp_reachable", name, None, text))
                        .await
                        .is_ok()
                    {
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
        for (identity, members) in &current {
            let d = self.duplicates.entry(identity.clone()).or_default();
            if members.iter().any(|m| !d.members.contains(m)) {
                // New pair, or one more switch joined: that is news.
                *d = Duplicate {
                    members: members.clone(),
                    tracker: Reachability::default(),
                };
            }
        }
        let known = |name: &String| {
            observations
                .iter()
                .any(|o| &o.config_name == name && o.identity.is_some())
        };
        let mut fires = 0;
        let mut resolved = Vec::new();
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
                Outcome::Quiet if !duplicate => resolved.push(identity.clone()),
                Outcome::Quiet => {}
                Outcome::Alert => {
                    let error = duplicate_error(&labels, identity);
                    let text = format!(
                        "⚠️ Same switch twice — {}: a DNS name probably points to the wrong \
                         switch and another switch is NOT being watched",
                        error
                    );
                    let e = event("switch_duplicate", switches, Some(error), text);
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
                        resolved.push(identity.clone());
                    }
                }
            }
        }
        for identity in resolved {
            self.duplicates.remove(&identity);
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
