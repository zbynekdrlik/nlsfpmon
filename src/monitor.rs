use crate::config::Config;
use crate::reachability::safe_error;
use crate::types::{Clock, Event, Polled, PortStatsSource, SystemClock};
use crate::webhook::{NotTold, WebhookClient};
use chrono::Utc;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

#[derive(Debug, PartialEq, Eq)]
pub enum Decision {
    Fire { prev: u64, new: u64, delta: u64 },
    Baseline,
    NoChange,
    Decreased,
}

pub fn evaluate(prev: Option<u64>, new: u64) -> Decision {
    match prev {
        None => Decision::Baseline,
        Some(p) if new > p => Decision::Fire {
            prev: p,
            new,
            delta: new - p,
        },
        Some(p) if new == p => Decision::NoChange,
        Some(_) => Decision::Decreased,
    }
}

#[derive(Debug, Clone, Default)]
pub struct PortState {
    pub running: Option<bool>,
    /// `port_disconnected` could not be delivered: if the link returns, `port_connected` is sent.
    pub undelivered_down: bool,
    pub fcs: Option<u64>,
    pub link_up_at: Option<Instant>,
    pub healthy_reported: bool,
    /// Link-speed alert state (see `speed::decide_speed`). Tracked for every port.
    pub speed_low: Option<bool>,
    /// Expectation last resolved from a device (MAC) rule during the current link-up. Reused
    /// while the port has no learned MAC (bridge host aging of a quiet device), so the
    /// expectation does not flap to the default. Cleared when the port goes down.
    pub device_expectation: Option<crate::speed::Expectation>,
    /// Cycles a slow-link alert was deferred during the current link-up because no MAC
    /// was learned yet (see `SPEED_MAC_GRACE_CYCLES`). Reset when the port goes down or runs
    /// at its expected speed.
    pub speed_grace_used: u8,
    /// The owner knows this port as slow (alert delivered, or slow in the startup summary)
    /// and has not been told yet that it runs at its expected speed again (`port_speed_ok`).
    /// Kept across an unplug, so a replug at full speed is told too.
    pub speed_told: Option<SpeedTold>,
    /// FCS-ignored device (#24) last matched on this copper port. Kept while the link stays up
    /// and no MAC is learned (the antenna's MAC aged out, or the MAC table read failed).
    pub fcs_ignored: Option<String>,
}

/// What the owner was last told about a slow port (see `PortState::speed_told`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpeedTold {
    /// Expected speed in that alert (or the startup summary).
    pub mbps: u64,
    /// Device rule name in that alert.
    pub device: Option<String>,
    /// The expectation was sure: not "no MAC learned yet while device rules exist".
    pub sure: bool,
    /// Still the link-up of that alert (cleared when the port goes down).
    pub same_link_up: bool,
}

/// A port polled right after link-up often has no learned MAC yet, so a device rule
/// (e.g. an allowed 100M device) cannot apply, and a PC that sleeps or boots keeps its link at
/// 10Mbps without sending anything (seen live for up to 3 polls, #26). Defer a slow-link alert
/// this many cycles while the port has no MAC; a device that never shows one still alerts
/// afterwards.
const SPEED_MAC_GRACE_CYCLES: u8 = 5;

/// What we saw on one switch during one cycle. Used by monitor::run to build the startup summary.
#[derive(Debug, Clone)]
pub struct SwitchObservation {
    /// Switch `name` from the config (key for expected-speed port rules).
    pub config_name: String,
    pub display_name: String,
    /// RouterOS identity the device answered with this cycle (`None` = lookup failed).
    pub identity: Option<String>,
    pub reachable: bool,
    pub error: Option<String>,
    pub ports: Vec<crate::types::PortStats>,
    /// STP roles of the bridge ports (empty when unreachable or the fetch failed).
    pub bridge_ports: Vec<crate::types::BridgePortRole>,
    /// Why the link rates are unknown this cycle (switch reachable, read failed).
    pub rate_error: Option<String>,
    /// Why the bridge port roles are unknown this cycle (switch reachable, fetch failed).
    pub bridge_error: Option<String>,
}

#[derive(Debug, Clone)]
pub struct CycleResult {
    pub fires: usize,
    pub switches: Vec<SwitchObservation>,
}

/// Per-port state, keyed by (config switch name, port name). The config name is stable;
/// the RouterOS identity can fall back to the config name on a failed lookup, which would
/// otherwise make every port look new (and fire spurious alerts).
pub struct State {
    /// Text of the startup summary while it is not delivered.
    pub unsent_summary: Option<String>,
    inner: HashMap<(String, String), PortState>,
    /// (switch, port, raw rate) already warned about as unparseable (warn once, not every poll).
    warned_rates: std::collections::HashSet<(String, String, String)>,
    /// Completed poll cycles. Only cycle 0 (covered by the startup summary) may silently
    /// baseline a slow port; afterwards an unseen slow port alerts.
    cycles_completed: u64,
    /// STP blocked state per (config switch name, bridge port interface).
    stp_blocked: HashMap<(String, String), bool>,
    /// Ports whose `port_blocked` could not be delivered: if it ends, `port_unblocked` is sent.
    stp_undelivered: std::collections::HashSet<(String, String)>,
    /// Which switches / STP roles we fail to watch. Port state above is kept meanwhile.
    health: crate::switch_health::SwitchHealth,
}

impl State {
    pub fn new() -> Self {
        Self {
            unsent_summary: None,
            inner: HashMap::new(),
            warned_rates: std::collections::HashSet::new(),
            cycles_completed: 0,
            stp_blocked: HashMap::new(),
            stp_undelivered: Default::default(),
            health: Default::default(),
        }
    }

    pub fn get(&self, switch: &str, port: &str) -> PortState {
        self.inner
            .get(&(switch.to_string(), port.to_string()))
            .cloned()
            .unwrap_or_default()
    }

    pub fn set(&mut self, switch: &str, port: &str, value: PortState) {
        self.inner
            .insert((switch.to_string(), port.to_string()), value);
    }
}

impl Default for State {
    fn default() -> Self {
        Self::new()
    }
}

/// One per-cycle decision for one port. Distinct from Decision (FCS-only).
#[derive(Debug, PartialEq, Eq)]
enum CycleEvent {
    None,
    PortDisconnected,
    PortConnected,
    FcsErrorGrew { prev: u64, new: u64, delta: u64 },
    PortHealthyAfterReconnect,
}

/// Pure decision: given previous state and new observation, what event (if any) fires?
fn pick_event(
    prev: &PortState,
    new_running: bool,
    new_fcs: u64,
    healthy_after_reconnect: Duration,
    now: Instant,
) -> CycleEvent {
    // 1. Link transition
    match (prev.running, new_running) {
        (Some(true), false) => return CycleEvent::PortDisconnected,
        (Some(false), true) => return CycleEvent::PortConnected,
        _ => {}
    }
    // 2. FCS growth (only if running)
    if new_running {
        if let Decision::Fire {
            prev: p,
            new: n,
            delta: d,
        } = evaluate(prev.fcs, new_fcs)
        {
            return CycleEvent::FcsErrorGrew {
                prev: p,
                new: n,
                delta: d,
            };
        }
    }
    // 3. Healthy after reconnect (only if running)
    if new_running
        && !prev.healthy_reported
        && prev
            .link_up_at
            .is_some_and(|t| now.duration_since(t) >= healthy_after_reconnect)
    {
        return CycleEvent::PortHealthyAfterReconnect;
    }
    CycleEvent::None
}

#[allow(clippy::too_many_arguments)]
pub async fn run_cycle(
    cfg: &Config,
    state: &mut State,
    source: Arc<dyn PortStatsSource>,
    webhook: &WebhookClient,
    clock: &dyn Clock,
) -> CycleResult {
    webhook.begin_cycle(clock.now());
    // An undelivered summary goes out before newer alerts.
    crate::startup::send_summary(&mut state.unsent_summary, webhook).await;
    let mut fires = 0;
    let mut observations: Vec<SwitchObservation> = Vec::with_capacity(cfg.switches.len());
    let healthy_after = Duration::from_secs(cfg.healthy_after_reconnect_secs);
    for sw in &cfg.switches {
        let (identity, known_identity) = match source
            .fetch_identity(&sw.host, sw.port, &sw.username, &sw.password)
            .await
        {
            Ok(id) => (id.clone(), Some(id)),
            Err(e) => {
                let error = safe_error(&format!("{:#}", e), &sw.password);
                if state.health.is_out(&sw.name) {
                    tracing::debug!(switch = %sw.name, error = %error, "identity fetch still failing");
                } else {
                    tracing::warn!(switch = %sw.name, error = %error, "identity fetch failed; using the last known name");
                }
                (state.health.name(&sw.name), None)
            }
        };
        let Polled {
            ports: stats,
            rate_error,
        } = match source
            .poll(
                &sw.name,
                &sw.host,
                sw.port,
                &sw.username,
                &sw.password,
                &cfg.sfp_name_prefix,
            )
            .await
            .and_then(|p| {
                anyhow::ensure!(!p.ports.is_empty(), "the switch reported no ethernet ports");
                Ok(p)
            }) {
            Ok(p) => p,
            Err(e) => {
                let error = safe_error(&format!("{:#}", e), &sw.password);
                if state.health.is_out(&sw.name) {
                    tracing::debug!(switch = %identity, error = %error, "poll still failing");
                } else {
                    tracing::warn!(switch = %identity, error = %error, "poll failed, skipping switch this cycle");
                    webhook.skip_check(None, Some(&sw.name));
                }
                observations.push(SwitchObservation {
                    config_name: sw.name.clone(),
                    display_name: identity.clone(),
                    identity: known_identity,
                    reachable: false,
                    error: Some(error),
                    ports: vec![],
                    bridge_ports: vec![],
                    bridge_error: None,
                    rate_error: None,
                });
                continue;
            }
        };
        let (bridge_ports, bridge_error) = match source
            .bridge_port_roles(&sw.name, &sw.host, sw.port, &sw.username, &sw.password)
            .await
        {
            Ok(roles) => (roles, None),
            // Logged and alerted by `switch_health`.
            Err(e) => (vec![], Some(safe_error(&format!("{:#}", e), &sw.password))),
        };
        if bridge_error.is_some() && !state.health.is_blind_to_stp(&sw.name) {
            webhook.skip_check(Some("stp"), Some(&sw.name));
        }
        if rate_error.is_some() && !state.health.is_blind_to_rates(&sw.name) {
            webhook.skip_check(Some("speed"), Some(&sw.name));
        }
        for bp in &bridge_ports {
            fires += process_stp(&sw.name, &identity, bp, state, webhook).await;
        }
        observations.push(SwitchObservation {
            config_name: sw.name.clone(),
            display_name: identity.clone(),
            identity: known_identity,
            reachable: true,
            error: None,
            ports: stats.clone(),
            bridge_ports,
            bridge_error,
            rate_error: rate_error.map(|e| safe_error(&e, &sw.password)),
        });
        for ps in stats {
            // Order matters: process_sfp_port writes back a copy of the whole PortState it
            // read first; process_speed re-reads afterwards and only changes `speed_low`.
            if ps.sfp {
                fires += process_sfp_port(
                    &sw.name,
                    &identity,
                    &ps,
                    state,
                    webhook,
                    clock,
                    healthy_after,
                )
                .await;
            } else if ps.fcs_known {
                let mut port = state.get(&sw.name, &ps.name);
                let ignored = fcs_ignored_device(cfg, &ps, port.fcs_ignored.as_deref());
                // Growth counted up to the link drop is still the device's; forget it after.
                port.fcs_ignored = ignored.clone().filter(|_| ps.running);
                state.set(&sw.name, &ps.name, port);
                fires +=
                    process_fcs(&sw.name, &identity, &ps, ignored.as_deref(), state, webhook).await;
            }
            fires += process_speed(&sw.name, &identity, &ps, state, webhook, cfg).await;
        }
    }
    let startup = state.cycles_completed == 0;
    fires += state
        .health
        .report(cfg, &observations, startup, webhook, clock.now())
        .await;
    state.cycles_completed += 1;
    CycleResult {
        fires,
        switches: observations,
    }
}

/// STP role check for one bridge port. Returns 1 if an alert was posted.
async fn process_stp(
    key: &str,
    identity: &str,
    bp: &crate::types::BridgePortRole,
    state: &mut State,
    webhook: &WebhookClient,
) -> usize {
    let k = (key.to_string(), bp.interface.clone());
    // After the first cycle, a port never classified (switch or fetch failed at startup, or
    // the port was inactive) is not in the startup summary: treat it as "was forwarding".
    let prev = match state.stp_blocked.get(&k).copied() {
        None if state.cycles_completed > 0 => Some(false),
        other => other,
    };
    let mut decision = crate::stp::decide(prev, bp.role.as_deref());
    if state.stp_undelivered.contains(&k) {
        let ended = crate::stp::decide(Some(true), bp.role.as_deref());
        if ended.event == crate::stp::StpEvent::Unblocked {
            decision = ended;
        }
    }
    let role = bp.role.clone().unwrap_or_default();
    let event = match decision.event {
        crate::stp::StpEvent::None => None,
        crate::stp::StpEvent::Blocked => Some(Event {
            event: "port_blocked",
            text: Some(crate::stp::blocked_text(identity, &bp.interface, &role)),
            ..Default::default()
        }),
        crate::stp::StpEvent::Unblocked => Some(Event {
            event: "port_unblocked",
            text: Some(crate::stp::unblocked_text(identity, &bp.interface, &role)),
            ..Default::default()
        }),
    };
    let event = event.map(|e| Event {
        switch: Some(identity.to_string()),
        source: Some(key.to_string()),
        port: Some(bp.interface.clone()),
        role: Some(role),
        timestamp: Utc::now().to_rfc3339(),
        ..e
    });
    if decision.next_blocked != state.stp_blocked.get(&k).copied()
        && !event.as_ref().is_some_and(|e| webhook.is_retry(e))
    {
        tracing::info!(
            switch = %identity,
            port = %bp.interface,
            role = ?bp.role,
            prev_blocked = ?prev,
            next_blocked = ?decision.next_blocked,
            event = ?decision.event,
            "bridge port STP state change"
        );
    }
    let mut fired = 0;
    if let Some(event) = event {
        if let Err(e) = webhook.post(&event).await {
            if matches!(e, NotTold::Failed(_)) && decision.event == crate::stp::StpEvent::Blocked {
                state.stp_undelivered.insert(k);
            }
            return 0; // state uncommitted: retried next cycle
        }
        state.stp_undelivered.remove(&k);
        fired = 1;
    }
    match decision.next_blocked {
        Some(b) => {
            state.stp_blocked.insert(k, b);
        }
        None => {
            state.stp_blocked.remove(&k);
        }
    }
    fired
}

/// Slow-link check for one port (any port, SFP or not). Returns 1 if an alert was posted.
async fn process_speed(
    key: &str,
    identity: &str,
    ps: &crate::types::PortStats,
    state: &mut State,
    webhook: &WebhookClient,
    cfg: &Config,
) -> usize {
    let mut cur = state.get(key, &ps.name);
    let resolved = crate::speed::resolve_expected(cfg, key, &ps.name, &ps.macs);
    // Keep a device expectation for the whole link-up while its MAC is absent (aged out)
    // or still among the learned MACs (a second MAC appeared beside it).
    let remembered = cur.device_expectation.as_ref().filter(|r| {
        ps.running && (ps.macs.is_empty() || r.mac.as_ref().is_some_and(|m| ps.macs.contains(m)))
    });
    let expectation = if resolved.source == crate::speed::ExpectationSource::Device {
        resolved
    } else if let Some(r) = remembered {
        r.clone()
    } else {
        resolved
    };
    cur.device_expectation = (ps.running
        && expectation.source == crate::speed::ExpectationSource::Device)
        .then(|| expectation.clone());
    let slow_event = || Event {
        event: "port_speed_low",
        switch: Some(identity.to_string()),
        source: Some(key.to_string()),
        port: Some(ps.name.clone()),
        ..Default::default()
    };
    if !ps.running {
        cur.speed_grace_used = 0;
        if let Some(t) = cur.speed_told.as_mut() {
            t.same_link_up = false;
        }
    }
    let min_mbps = expectation.mbps;
    let rate_mbps = match ps.rate.as_deref() {
        Some(raw) => {
            let parsed = crate::speed::parse_rate_mbps(raw);
            if parsed.is_none() {
                if state
                    .warned_rates
                    .insert((key.to_string(), ps.name.clone(), raw.to_string()))
                {
                    tracing::warn!(switch = %identity, port = %ps.name, raw, "unparseable link rate; speed check skipped");
                } else {
                    tracing::debug!(switch = %identity, port = %ps.name, raw, "unparseable link rate; speed check skipped");
                }
            }
            parsed
        }
        None => None,
    };
    // After the first cycle, a port never classified (rate was unknown, or its switch was
    // unreachable at startup) is NOT in the startup summary — treat it as "was fine" so a
    // slow rate alerts instead of being baselined silently.
    let prev_low = match cur.speed_low {
        None if state.cycles_completed > 0 => Some(false),
        other => other,
    };
    let mut decision = crate::speed::decide_speed(prev_low, ps.running, rate_mbps, min_mbps);
    if decision.fire
        && ps.macs.is_empty()
        && !cfg.expected_speeds.devices.is_empty()
        && cur.speed_grace_used < SPEED_MAC_GRACE_CYCLES
        && !webhook.is_retry(&slow_event())
    {
        cur.speed_grace_used += 1;
        tracing::info!(
            switch = %identity,
            port = %ps.name,
            rate = ?ps.rate,
            expected_mbps = min_mbps,
            grace_used = cur.speed_grace_used,
            "slow link without learned MAC; alert deferred until a device rule can apply"
        );
        decision = crate::speed::SpeedDecision {
            fire: false,
            next_low: prev_low,
        };
    }
    if !ps.running || rate_mbps.is_some_and(|r| r >= min_mbps) {
        webhook.forget(&slow_event());
        cur.speed_grace_used = 0;
    }
    // "OK again" is judged against the speed the owner was told about while the current
    // expectation cannot overrule it: no MAC learned yet (a 2.5G device back at 1G), or the
    // same link-up as a sure alert (a second, unlisted MAC must not lower the bar). After a
    // replug with a learned MAC, or once a sure rule replaces an unsure one, the current
    // expectation counts (another device, a corrected startup summary).
    let sure_now = !(ps.macs.is_empty()
        && expectation.source != crate::speed::ExpectationSource::Device
        && !cfg.expected_speeds.devices.is_empty());
    let bar = cur.speed_told.as_ref().map(|t| {
        // A device rule on the only MAC overrules even a sure alert of the same link-up.
        let device_now = expectation.source == crate::speed::ExpectationSource::Device;
        if !sure_now || (t.sure && t.same_link_up && !device_now) {
            if t.mbps > min_mbps {
                (t.mbps, t.device.clone())
            } else {
                (min_mbps, expectation.name.clone())
            }
        } else {
            (min_mbps, expectation.name.clone())
        }
    });
    let recovered = !decision.fire
        && ps.running
        && bar
            .as_ref()
            .is_some_and(|(mbps, _)| rate_mbps.is_some_and(|r| r >= *mbps));
    let ok_event = recovered.then(|| {
        let (bar_mbps, bar_device) = bar.clone().unwrap_or((min_mbps, None));
        let rate = ps.rate.clone().unwrap_or_default();
        Event {
            event: "port_speed_ok",
            switch: Some(identity.to_string()),
            source: Some(key.to_string()),
            port: Some(ps.name.clone()),
            text: Some(crate::speed::ok_text(
                identity,
                &ps.name,
                bar_device.as_deref(),
                &rate,
                bar_mbps,
            )),
            rate: Some(rate),
            expected: Some(crate::speed::format_mbps(bar_mbps)),
            device: bar_device,
            timestamp: Utc::now().to_rfc3339(),
            ..Default::default()
        }
    });
    let event = decision.fire.then(|| {
        let rate = ps.rate.clone().unwrap_or_default();
        Event {
            event: "port_speed_low",
            switch: Some(identity.to_string()),
            source: Some(key.to_string()),
            port: Some(ps.name.clone()),
            prev_fcs: None,
            new_fcs: None,
            delta: None,
            text: Some(crate::speed::alert_text(
                identity,
                &ps.name,
                expectation.name.as_deref(),
                &rate,
                min_mbps,
            )),
            rate: Some(rate),
            expected: Some(crate::speed::format_mbps(min_mbps)),
            device: expectation.name.clone(),
            timestamp: Utc::now().to_rfc3339(),
            ..Default::default()
        }
    });
    if decision.next_low != cur.speed_low && !event.as_ref().is_some_and(|e| webhook.is_retry(e)) {
        tracing::info!(
            switch = %identity,
            port = %ps.name,
            running = ps.running,
            rate = ?ps.rate,
            expected_mbps = min_mbps,
            expected_name = ?expectation.name,
            expected_source = ?expectation.source,
            macs = ?ps.macs,
            prev_low = ?cur.speed_low,
            next_low = ?decision.next_low,
            fire = decision.fire,
            "link speed state change"
        );
    }
    let event = event.or(ok_event);
    let mut fired = 0;
    if let Some(event) = event {
        if webhook.post(&event).await.is_err() {
            // Keep speed_low uncommitted for the retry, but remember the expectation.
            // "OK again" follows from `speed_told`; until it is told, a new slow link is news.
            if recovered {
                cur.speed_low = decision.next_low;
            }
            state.set(key, &ps.name, cur);
            return 0;
        }
        fired = 1;
    }
    if recovered {
        tracing::info!(switch = %identity, port = %ps.name, rate = ?ps.rate, expected_mbps = min_mbps, "slow link runs at its expected speed again; told");
        cur.speed_told = None;
    }
    cur.speed_low = decision.next_low;
    // A delivered slow alert (or the startup baseline) is the last thing the owner was told.
    if cur.speed_low == Some(true) && (decision.fire || cur.speed_told.is_none()) {
        cur.speed_told = Some(SpeedTold {
            mbps: min_mbps,
            device: expectation.name.clone(),
            sure: sure_now,
            same_link_up: true,
        });
    }
    state.set(key, &ps.name, cur);
    fired
}

/// FCS growth check alone, regardless of link state: the only counter check of a copper port
/// (#15; no link up/down alerts there, devices are plugged in and out all day), and the check
/// of an SFP port whose link changed or is down (#19). Returns 1 if an alert was posted.
async fn process_fcs(
    key: &str,
    identity: &str,
    ps: &crate::types::PortStats,
    ignored: Option<&str>,
    state: &mut State,
    webhook: &WebhookClient,
) -> usize {
    let mut fires = 0;
    let prev = state.get(key, &ps.name);
    let decision = evaluate(prev.fcs, ps.fcs_error);
    if let (
        Decision::Fire {
            prev: p,
            new,
            delta,
        },
        Some(device),
    ) = (&decision, ignored)
    {
        tracing::info!(switch = %identity, port = %ps.name, device, prev_fcs = p, new_fcs = new, delta, "FCS errors grew on an FCS-ignored device's port; not alerted");
        webhook.forget(&Event {
            event: "fcs_error_grew",
            switch: Some(identity.to_string()),
            source: Some(key.to_string()),
            port: Some(ps.name.clone()),
            ..Default::default()
        });
    } else if let Decision::Fire {
        prev: p,
        new,
        delta,
    } = decision
    {
        let event = Event {
            event: "fcs_error_grew",
            switch: Some(identity.to_string()),
            source: Some(key.to_string()),
            port: Some(ps.name.clone()),
            prev_fcs: Some(p),
            new_fcs: Some(new),
            delta: Some(delta),
            timestamp: Utc::now().to_rfc3339(),
            ..Default::default()
        };
        if !webhook.is_retry(&event) {
            tracing::warn!(switch = %identity, port = %ps.name, prev_fcs = p, new_fcs = new, delta, running = ps.running, "FCS errors grew");
        }
        if webhook.post(&event).await.is_err() {
            return 0; // state uncommitted: retried next cycle
        }
        fires = 1;
    } else if decision == Decision::Decreased {
        tracing::info!(switch = %identity, port = %ps.name, prev_fcs = ?prev.fcs, new_fcs = ps.fcs_error, "FCS counter decreased (reset); re-baselining");
    }
    let mut next = prev;
    next.fcs = Some(ps.fcs_error);
    state.set(key, &ps.name, next);
    fires
}

/// The FCS-ignored device (#24) a copper port leads to: exactly one of the listed MACs is
/// learned there. A copper link between switches carries several antennas and keeps alerting.
/// `previous` is kept while no MAC is learned at all (MAC aged out, table read failed, or the
/// link just went down).
fn fcs_ignored_device(
    cfg: &Config,
    ps: &crate::types::PortStats,
    previous: Option<&str>,
) -> Option<String> {
    if ps.macs.is_empty() {
        return previous.map(String::from);
    }
    let mut found = ps
        .macs
        .iter()
        .filter_map(|m| cfg.fcs_ignore_devices.get(m.as_str()));
    match (found.next(), found.next()) {
        (Some(name), None) => Some(name.clone()),
        _ => None,
    }
}

/// SFP port: link up/down, FCS growth, healthy-after-reconnect. Returns the number of posts.
async fn process_sfp_port(
    key: &str,
    identity: &str,
    ps: &crate::types::PortStats,
    state: &mut State,
    webhook: &WebhookClient,
    clock: &dyn Clock,
    healthy_after: Duration,
) -> usize {
    let identity = identity.to_string();
    let mut fires = 0;
    let mut prev = state.get(key, &ps.name);
    if prev.undelivered_down && ps.running {
        prev.running = Some(false);
    }
    let now = clock.now();
    let evt = pick_event(&prev, ps.running, ps.fcs_error, healthy_after, now);

    // Build webhook event if needed.
    let webhook_event = match &evt {
        CycleEvent::None => None,
        CycleEvent::PortDisconnected => Some(Event {
            event: "port_disconnected",
            switch: Some(identity.clone()),
            source: Some(key.to_string()),
            port: Some(ps.name.clone()),
            prev_fcs: None,
            new_fcs: None,
            delta: None,
            rate: None,
            expected: None,
            device: None,
            text: None,
            timestamp: Utc::now().to_rfc3339(),
            ..Default::default()
        }),
        CycleEvent::PortConnected => Some(Event {
            event: "port_connected",
            switch: Some(identity.clone()),
            source: Some(key.to_string()),
            port: Some(ps.name.clone()),
            prev_fcs: None,
            new_fcs: None,
            delta: None,
            rate: None,
            expected: None,
            device: None,
            text: None,
            timestamp: Utc::now().to_rfc3339(),
            ..Default::default()
        }),
        CycleEvent::FcsErrorGrew {
            prev: p,
            new: n,
            delta: d,
        } => Some(Event {
            event: "fcs_error_grew",
            switch: Some(identity.clone()),
            source: Some(key.to_string()),
            port: Some(ps.name.clone()),
            prev_fcs: Some(*p),
            new_fcs: Some(*n),
            delta: Some(*d),
            rate: None,
            expected: None,
            device: None,
            text: None,
            timestamp: Utc::now().to_rfc3339(),
            ..Default::default()
        }),
        CycleEvent::PortHealthyAfterReconnect => Some(Event {
            event: "port_healthy_after_reconnect",
            switch: Some(identity.clone()),
            source: Some(key.to_string()),
            port: Some(ps.name.clone()),
            prev_fcs: None,
            new_fcs: None,
            delta: None,
            rate: None,
            expected: None,
            device: None,
            text: None,
            timestamp: Utc::now().to_rfc3339(),
            ..Default::default()
        }),
    };

    if let Some(e) = &webhook_event {
        if let Err(e) = webhook.post(e).await {
            // State uncommitted: retried next cycle.
            if matches!(e, NotTold::Held) {
                // That can take long: the counter is checked meanwhile, and the link is not
                // "clean" since it was last told as up.
                if !ps.running && prev.link_up_at.is_some() {
                    prev.link_up_at = Some(now);
                    state.set(key, &ps.name, prev);
                }
                return process_fcs(key, &identity, ps, None, state, webhook).await;
            }
            if evt == CycleEvent::PortDisconnected {
                prev.undelivered_down = true;
                state.set(key, &ps.name, prev);
            }
            return 0;
        }
        fires += 1;
    }

    let mut next = prev;
    next.undelivered_down = false;
    next.running = Some(ps.running);
    match evt {
        CycleEvent::PortConnected => {
            next.link_up_at = Some(now);
            next.healthy_reported = false;
        }
        CycleEvent::PortDisconnected
        | CycleEvent::FcsErrorGrew { .. }
        | CycleEvent::PortHealthyAfterReconnect => {
            next.healthy_reported = true;
        }
        CycleEvent::None => {}
    }
    // `pick_event` does not look at the counter when the link changed or is down: those
    // errors get their own alert, and do not cancel the healthy message of the new link.
    let fcs_unchecked = !ps.running || evt == CycleEvent::PortConnected;
    if !fcs_unchecked {
        next.fcs = Some(ps.fcs_error);
    }
    state.set(key, &ps.name, next);
    if fcs_unchecked {
        fires += process_fcs(key, &identity, ps, None, state, webhook).await;
    }
    fires
}

pub async fn run(cfg: Config) -> anyhow::Result<()> {
    let webhook = WebhookClient::new(cfg.webhook_url.clone())?;
    let source: Arc<dyn PortStatsSource> = Arc::new(crate::mikrotik::MikrotikSource::new());
    let clock: Box<dyn Clock> = Box::new(SystemClock);
    let mut state = State::new();
    let interval = Duration::from_secs(cfg.poll_interval_secs);
    tracing::info!(
        switches = cfg.switches.len(),
        interval_secs = cfg.poll_interval_secs,
        healthy_after_reconnect_secs = cfg.healthy_after_reconnect_secs,
        "starting monitor"
    );
    let mesh_client = match &cfg.mesh {
        Some(m) => {
            tracing::info!(url = %m.url, nodes = m.nodes.len(), interval_secs = m.poll_interval_secs, "mesh check enabled");
            Some(crate::cudy::CudyClient::new(m)?)
        }
        None => {
            tracing::info!("mesh check disabled (no mesh section in config)");
            None
        }
    };
    let mut mesh_state = crate::mesh_monitor::MeshState::new();
    let mut mesh_next_due = tokio::time::Instant::now();
    loop {
        let result = run_cycle(&cfg, &mut state, source.clone(), &webhook, clock.as_ref()).await;
        tracing::debug!(fires = result.fires, "cycle complete");

        let mut mesh = None;
        // The mesh check rides the poll loop on its own (longer) interval: it runs in the
        // first cycle (for the startup summary), then whenever its interval has elapsed.
        if let (Some(mesh_cfg), Some(client)) = (&cfg.mesh, &mesh_client) {
            let now = tokio::time::Instant::now();
            if now >= mesh_next_due {
                mesh_next_due = now + Duration::from_secs(mesh_cfg.poll_interval_secs);
                let r = crate::mesh_monitor::run_mesh_check(
                    mesh_cfg,
                    client,
                    &mut mesh_state,
                    &webhook,
                    clock.as_ref(),
                )
                .await;
                tracing::debug!(fires = r.fires, "mesh check complete");
                mesh = Some(r.check);
            }
        }

        if state.cycles_completed == 1 {
            // Built once, from the cycle whose faults were baselined, and resent unchanged.
            state.unsent_summary = Some(crate::startup::build_summary_text(
                &result.switches,
                mesh.as_ref(),
                &cfg,
            ));
            crate::startup::send_summary(&mut state.unsent_summary, &webhook).await;
        }

        tokio::time::sleep(interval).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn empty_state() -> PortState {
        PortState::default()
    }

    #[test]
    fn evaluate_first_sample_is_baseline() {
        assert_eq!(evaluate(None, 5), Decision::Baseline);
    }

    #[test]
    fn evaluate_growth_fires_with_delta() {
        assert_eq!(
            evaluate(Some(10), 17),
            Decision::Fire {
                prev: 10,
                new: 17,
                delta: 7
            }
        );
    }

    #[test]
    fn evaluate_equal_does_not_fire() {
        assert_eq!(evaluate(Some(10), 10), Decision::NoChange);
    }

    #[test]
    fn evaluate_decrease_does_not_fire() {
        assert_eq!(evaluate(Some(10), 3), Decision::Decreased);
    }

    fn t0() -> Instant {
        Instant::now()
    }

    #[test]
    fn first_observation_running_no_fire() {
        let evt = pick_event(&empty_state(), true, 0, Duration::from_secs(900), t0());
        assert_eq!(evt, CycleEvent::None);
    }

    #[test]
    fn first_observation_down_no_fire() {
        let evt = pick_event(&empty_state(), false, 0, Duration::from_secs(900), t0());
        assert_eq!(evt, CycleEvent::None);
    }

    #[test]
    fn link_up_to_down_fires_disconnected() {
        let prev = PortState {
            running: Some(true),
            ..Default::default()
        };
        let evt = pick_event(&prev, false, 0, Duration::from_secs(900), t0());
        assert_eq!(evt, CycleEvent::PortDisconnected);
    }

    #[test]
    fn link_down_to_up_fires_connected() {
        let prev = PortState {
            running: Some(false),
            ..Default::default()
        };
        let evt = pick_event(&prev, true, 0, Duration::from_secs(900), t0());
        assert_eq!(evt, CycleEvent::PortConnected);
    }

    #[test]
    fn growth_fires_when_running_steady() {
        let prev = PortState {
            running: Some(true),
            fcs: Some(10),
            ..Default::default()
        };
        let evt = pick_event(&prev, true, 17, Duration::from_secs(900), t0());
        assert_eq!(
            evt,
            CycleEvent::FcsErrorGrew {
                prev: 10,
                new: 17,
                delta: 7
            }
        );
    }

    #[test]
    fn no_growth_event_when_port_down() {
        let prev = PortState {
            running: Some(true),
            fcs: Some(10),
            ..Default::default()
        };
        // running goes false — link transition wins, fcs growth not even considered
        let evt = pick_event(&prev, false, 99, Duration::from_secs(900), t0());
        assert_eq!(evt, CycleEvent::PortDisconnected);
    }

    #[test]
    fn healthy_fires_after_window_with_no_errors() {
        let start = t0();
        let prev = PortState {
            running: Some(true),
            fcs: Some(0),
            link_up_at: Some(start),
            healthy_reported: false,
            undelivered_down: false,
            speed_low: None,
            device_expectation: None,
            speed_grace_used: 0,
            speed_told: None,
            fcs_ignored: None,
        };
        let evt = pick_event(
            &prev,
            true,
            0,
            Duration::from_secs(900),
            start + Duration::from_secs(900),
        );
        assert_eq!(evt, CycleEvent::PortHealthyAfterReconnect);
    }

    #[test]
    fn healthy_does_not_fire_before_window() {
        let start = t0();
        let prev = PortState {
            running: Some(true),
            fcs: Some(0),
            link_up_at: Some(start),
            healthy_reported: false,
            undelivered_down: false,
            speed_low: None,
            device_expectation: None,
            speed_grace_used: 0,
            speed_told: None,
            fcs_ignored: None,
        };
        let evt = pick_event(
            &prev,
            true,
            0,
            Duration::from_secs(900),
            start + Duration::from_secs(899),
        );
        assert_eq!(evt, CycleEvent::None);
    }

    #[test]
    fn healthy_does_not_fire_when_already_reported() {
        let start = t0();
        let prev = PortState {
            running: Some(true),
            fcs: Some(0),
            link_up_at: Some(start),
            healthy_reported: true,
            undelivered_down: false,
            speed_low: None,
            device_expectation: None,
            speed_grace_used: 0,
            speed_told: None,
            fcs_ignored: None,
        };
        let evt = pick_event(
            &prev,
            true,
            0,
            Duration::from_secs(900),
            start + Duration::from_secs(900),
        );
        assert_eq!(evt, CycleEvent::None);
    }

    #[test]
    fn healthy_does_not_fire_without_link_up_at() {
        // Port was up at first observation, no recorded reconnect — healthy never fires.
        let prev = PortState {
            running: Some(true),
            fcs: Some(0),
            link_up_at: None,
            healthy_reported: false,
            undelivered_down: false,
            speed_low: None,
            device_expectation: None,
            speed_grace_used: 0,
            speed_told: None,
            fcs_ignored: None,
        };
        let evt = pick_event(&prev, true, 0, Duration::from_secs(900), t0());
        assert_eq!(evt, CycleEvent::None);
    }

    #[test]
    fn growth_during_window_wins_over_healthy() {
        // FCS grew at exactly 900s mark. Growth fires, not healthy.
        let start = t0();
        let prev = PortState {
            running: Some(true),
            fcs: Some(0),
            link_up_at: Some(start),
            healthy_reported: false,
            undelivered_down: false,
            speed_low: None,
            device_expectation: None,
            speed_grace_used: 0,
            speed_told: None,
            fcs_ignored: None,
        };
        let evt = pick_event(
            &prev,
            true,
            5,
            Duration::from_secs(900),
            start + Duration::from_secs(900),
        );
        assert_eq!(
            evt,
            CycleEvent::FcsErrorGrew {
                prev: 0,
                new: 5,
                delta: 5
            }
        );
    }
}
