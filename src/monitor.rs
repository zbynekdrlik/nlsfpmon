use crate::config::Config;
use crate::types::{Clock, Event, PortStatsSource, SystemClock};
use crate::webhook::WebhookClient;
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
    /// was learned yet (see `SPEED_MAC_GRACE_CYCLES`). Reset when the port goes down.
    pub speed_grace_used: u8,
}

/// A port polled right after link-up often has no learned MAC yet, so a device rule
/// (e.g. an allowed 100M device) cannot apply. Defer a slow-link alert this many cycles
/// while the port has no MAC; a device that never shows a MAC still alerts afterwards.
const SPEED_MAC_GRACE_CYCLES: u8 = 2;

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
    inner: HashMap<(String, String), PortState>,
    /// (switch, port, raw rate) already warned about as unparseable (warn once, not every poll).
    warned_rates: std::collections::HashSet<(String, String, String)>,
    /// Completed poll cycles. Only cycle 0 (covered by the startup summary) may silently
    /// baseline a slow port; afterwards an unseen slow port alerts.
    cycles_completed: u64,
    /// STP blocked state per (config switch name, bridge port interface).
    stp_blocked: HashMap<(String, String), bool>,
    /// Config switch names whose bridge port role fetch is failing (warn once, info on recovery).
    stp_fail_warned: std::collections::HashSet<String>,
}

impl State {
    pub fn new() -> Self {
        Self {
            inner: HashMap::new(),
            warned_rates: std::collections::HashSet::new(),
            cycles_completed: 0,
            stp_blocked: HashMap::new(),
            stp_fail_warned: std::collections::HashSet::new(),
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
    let mut fires = 0;
    let mut observations: Vec<SwitchObservation> = Vec::with_capacity(cfg.switches.len());
    let healthy_after = Duration::from_secs(cfg.healthy_after_reconnect_secs);
    for sw in &cfg.switches {
        let identity = match source
            .fetch_identity(&sw.host, sw.port, &sw.username, &sw.password)
            .await
        {
            Ok(id) => id,
            Err(e) => {
                tracing::warn!(switch = %sw.name, error = format!("{:#}", e), "identity fetch failed; using config name");
                sw.name.clone()
            }
        };
        let stats = match source
            .poll(
                &sw.name,
                &sw.host,
                sw.port,
                &sw.username,
                &sw.password,
                &cfg.sfp_name_prefix,
            )
            .await
        {
            Ok(s) => s,
            Err(e) => {
                tracing::warn!(switch = %identity, error = format!("{:#}", e), "poll failed, skipping switch this cycle");
                observations.push(SwitchObservation {
                    config_name: sw.name.clone(),
                    display_name: identity.clone(),
                    identity: None,
                    reachable: false,
                    error: Some(format!("{:#}", e)),
                    ports: vec![],
                    bridge_ports: vec![],
                    bridge_error: None,
                });
                continue;
            }
        };
        let (bridge_ports, bridge_error) = match source
            .bridge_port_roles(&sw.name, &sw.host, sw.port, &sw.username, &sw.password)
            .await
        {
            Ok(roles) => {
                if state.stp_fail_warned.remove(&sw.name) {
                    tracing::info!(switch = %identity, "bridge port role fetch recovered");
                }
                (roles, None)
            }
            Err(e) => {
                let err = format!("{:#}", e);
                if state.stp_fail_warned.insert(sw.name.clone()) {
                    tracing::warn!(switch = %identity, error = %err, "bridge port role fetch failed; STP check skipped until it recovers");
                } else {
                    tracing::debug!(switch = %identity, error = %err, "bridge port role fetch still failing");
                }
                (vec![], Some(err))
            }
        };
        for bp in &bridge_ports {
            fires += process_stp(&sw.name, &identity, bp, state, webhook).await;
        }
        observations.push(SwitchObservation {
            config_name: sw.name.clone(),
            display_name: identity.clone(),
            identity: None,
            reachable: true,
            error: None,
            ports: stats.clone(),
            bridge_ports,
            bridge_error,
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
                fires += process_copper_fcs(&sw.name, &identity, &ps, state, webhook).await;
            }
            fires += process_speed(&sw.name, &identity, &ps, state, webhook, cfg).await;
        }
    }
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
    let decision = crate::stp::decide(prev, bp.role.as_deref());
    if decision.next_blocked != state.stp_blocked.get(&k).copied() {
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
    let mut fired = 0;
    if let Some(mut event) = event {
        event.switch = Some(identity.to_string());
        event.port = Some(bp.interface.clone());
        event.role = Some(role);
        event.timestamp = Utc::now().to_rfc3339();
        match webhook.post(&event).await {
            Ok(true) => fired = 1,
            Ok(false) => {} // 4xx terminal — commit to avoid spam
            Err(err) => {
                tracing::warn!(error = %err, switch = %identity, port = %bp.interface, "STP webhook failed; will retry next cycle");
                return 0;
            }
        }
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
    if !ps.running {
        cur.speed_grace_used = 0;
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
        && expectation.source != crate::speed::ExpectationSource::Device
        && !cfg.expected_speeds.devices.is_empty()
        && cur.speed_grace_used < SPEED_MAC_GRACE_CYCLES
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
    if decision.next_low != cur.speed_low {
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
    let mut fired = 0;
    if decision.fire {
        let rate = ps.rate.clone().unwrap_or_default();
        let event = Event {
            event: "port_speed_low",
            switch: Some(identity.to_string()),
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
        };
        match webhook.post(&event).await {
            Ok(true) => fired = 1,
            Ok(false) => {} // 4xx terminal — commit to avoid spam
            Err(err) => {
                tracing::warn!(error = %err, switch = %identity, port = %ps.name, "speed webhook failed; will retry next cycle");
                // Keep speed_low uncommitted for the retry, but remember the expectation.
                state.set(key, &ps.name, cur);
                return 0;
            }
        }
    }
    cur.speed_low = decision.next_low;
    state.set(key, &ps.name, cur);
    fired
}

/// Existing SFP logic: link up/down, FCS growth, healthy-after-reconnect. Returns 1 if posted.
/// FCS growth check for a non-SFP port (#15). Unlike SFP ports there are no link
/// up/down or healthy-after-reconnect alerts: devices are plugged in and out of copper
/// ports all day. The counter is compared across cycles regardless of link state.
/// Returns 1 if an alert was posted.
async fn process_copper_fcs(
    key: &str,
    identity: &str,
    ps: &crate::types::PortStats,
    state: &mut State,
    webhook: &WebhookClient,
) -> usize {
    let mut fires = 0;
    let prev = state.get(key, &ps.name);
    let decision = evaluate(prev.fcs, ps.fcs_error);
    if let Decision::Fire {
        prev: p,
        new,
        delta,
    } = decision
    {
        tracing::warn!(switch = %identity, port = %ps.name, prev_fcs = p, new_fcs = new, delta, "FCS errors grew on copper port");
        let event = Event {
            event: "fcs_error_grew",
            switch: Some(identity.to_string()),
            port: Some(ps.name.clone()),
            prev_fcs: Some(p),
            new_fcs: Some(new),
            delta: Some(delta),
            timestamp: Utc::now().to_rfc3339(),
            ..Default::default()
        };
        match webhook.post(&event).await {
            Ok(true) => fires += 1,
            Ok(false) => {} // 4xx terminal — commit to avoid spam
            Err(err) => {
                tracing::warn!(error = %err, switch = %identity, port = %ps.name, "webhook failed; will retry next cycle");
                return 0;
            }
        }
    } else if decision == Decision::Decreased {
        tracing::info!(switch = %identity, port = %ps.name, prev_fcs = ?prev.fcs, new_fcs = ps.fcs_error, "FCS counter decreased (reset); re-baselining");
    }
    let mut next = prev;
    next.fcs = Some(ps.fcs_error);
    state.set(key, &ps.name, next);
    fires
}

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
    let prev = state.get(key, &ps.name);
    let now = clock.now();
    let evt = pick_event(&prev, ps.running, ps.fcs_error, healthy_after, now);

    // Build webhook event if needed.
    let webhook_event = match &evt {
        CycleEvent::None => None,
        CycleEvent::PortDisconnected => Some(Event {
            event: "port_disconnected",
            switch: Some(identity.clone()),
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

    // Fire webhook (if any) and decide whether to commit state.
    let commit = match &webhook_event {
        None => true,
        Some(e) => match webhook.post(e).await {
            Ok(true) => {
                fires += 1;
                true
            }
            Ok(false) => true, // 4xx terminal — commit to avoid spam
            Err(err) => {
                tracing::warn!(error = %err, switch = %identity, port = %ps.name, "webhook failed; will retry next cycle");
                false
            }
        },
    };

    if commit {
        let mut next = prev.clone();
        next.running = Some(ps.running);
        next.fcs = Some(ps.fcs_error);
        match evt {
            CycleEvent::PortDisconnected => {
                next.healthy_reported = true;
            }
            CycleEvent::PortConnected => {
                next.link_up_at = Some(now);
                next.healthy_reported = false;
            }
            CycleEvent::FcsErrorGrew { .. } => {
                next.healthy_reported = true;
            }
            CycleEvent::PortHealthyAfterReconnect => {
                next.healthy_reported = true;
            }
            CycleEvent::None => {}
        }
        state.set(key, &ps.name, next);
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
    let mut summary = crate::startup::StartupSummary::new();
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
    let mut first_mesh: Option<crate::mesh::MeshCheck> = None;
    loop {
        let result = run_cycle(&cfg, &mut state, source.clone(), &webhook, clock.as_ref()).await;
        tracing::debug!(fires = result.fires, "cycle complete");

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
                first_mesh.get_or_insert(r.check);
            }
        }

        if let Some(text) = summary.pending(&result.switches, first_mesh.as_ref(), &cfg) {
            let event = Event {
                event: "nlsfpmon_started",
                switch: None,
                port: None,
                prev_fcs: None,
                new_fcs: None,
                delta: None,
                rate: None,
                expected: None,
                device: None,
                text: Some(text),
                timestamp: Utc::now().to_rfc3339(),
                ..Default::default()
            };
            match webhook.post(&event).await {
                Ok(_) => {
                    summary.mark_sent();
                    tracing::info!("startup summary posted");
                }
                Err(e) => {
                    tracing::warn!(error = %e, "startup summary post failed; will retry next cycle");
                }
            }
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
            speed_low: None,
            device_expectation: None,
            speed_grace_used: 0,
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
            speed_low: None,
            device_expectation: None,
            speed_grace_used: 0,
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
            speed_low: None,
            device_expectation: None,
            speed_grace_used: 0,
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
            speed_low: None,
            device_expectation: None,
            speed_grace_used: 0,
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
            speed_low: None,
            device_expectation: None,
            speed_grace_used: 0,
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
