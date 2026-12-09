//! One mesh check: fetch the Cudy clients, evaluate every configured node, post transition
//! alerts. Same rules as the switch checks: alerts only on transitions; the first check after
//! start is a baseline reported by the startup summary.

use crate::config::MeshConfig;
use crate::cudy::CudyClient;
use crate::mesh::{
    evaluate, fault_text, reachable_text, recovered_text, transition, unreachable_text, MeshCheck,
    NodeResult, NodeStatus, Transition,
};
use crate::types::{Clock, Event};
use crate::webhook::WebhookClient;
use chrono::Utc;
use std::collections::HashMap;

/// Overall limit on one antenna fetch (login + clients), so a hanging antenna cannot
/// stall the MikroTik poll loop the mesh check rides on.
pub const MESH_CHECK_LIMIT: std::time::Duration = std::time::Duration::from_secs(40);
/// Consecutive failed fetches before `mesh_unreachable` fires.
const UNREACHABLE_AFTER_FAILS: u32 = 2;
/// While the antenna stays unreachable nobody watches the mesh: repeat the alert this often.
const UNREACHABLE_REMIND_SECS: u64 = 3600;

#[derive(Debug, Default)]
pub struct MeshState {
    /// Node name → currently faulty.
    node_bad: HashMap<String, bool>,
    /// Antenna currently unreachable (login / fetch / parse failing).
    unreachable: Option<bool>,
    /// Consecutive failed fetches; a single blip does not count as unreachable.
    fail_streak: u32,
    /// `fail_streak` when unreachable was last reported (alert, reminder or startup summary).
    reported_at_streak: u32,
    /// Completed checks. Only check 0 (covered by the startup summary) baselines silently.
    checks_completed: u64,
}

impl MeshState {
    pub fn new() -> Self {
        Self::default()
    }

    /// Previous value, where "never seen" after the first check counts as "was fine".
    fn prev(&self, v: Option<bool>) -> Option<bool> {
        match v {
            None if self.checks_completed > 0 => Some(false),
            other => other,
        }
    }
}

#[derive(Debug, Clone)]
pub struct MeshCheckResult {
    pub fires: usize,
    pub check: MeshCheck,
}

/// Post `event`; `Some(fired)` when the state may be committed (2xx or terminal 4xx),
/// `None` on a retryable failure (state stays, the next check retries).
async fn post(webhook: &WebhookClient, event: &Event) -> Option<usize> {
    match webhook.post(event).await {
        Ok(true) => Some(1),
        Ok(false) => Some(0),
        Err(err) => {
            tracing::warn!(error = %err, event = event.event, node = ?event.node, "mesh webhook failed; will retry next check");
            None
        }
    }
}

/// One mesh check with the default overall limit [`MESH_CHECK_LIMIT`].
pub async fn run_mesh_check(
    cfg: &MeshConfig,
    client: &CudyClient,
    state: &mut MeshState,
    webhook: &WebhookClient,
    clock: &dyn Clock,
) -> MeshCheckResult {
    run_mesh_check_within(cfg, client, state, webhook, clock, MESH_CHECK_LIMIT).await
}

/// One mesh check with an explicit overall limit on the antenna fetch.
pub async fn run_mesh_check_within(
    cfg: &MeshConfig,
    client: &CudyClient,
    state: &mut MeshState,
    webhook: &WebhookClient,
    _clock: &dyn Clock,
    limit: std::time::Duration,
) -> MeshCheckResult {
    let checked_at = Utc::now().to_rfc3339();
    let mut fires = 0;
    let fetched = match tokio::time::timeout(limit, client.fetch_clients()).await {
        Ok(r) => r,
        Err(_) => Err(anyhow::anyhow!(
            "no answer within {}s (login + clients)",
            limit.as_secs_f32()
        )),
    };
    let check = match fetched {
        Err(e) => {
            let err = format!("{:#}", e);
            state.fail_streak += 1;
            tracing::info!(checked_at = %checked_at, url = %client.url(), status = "unreachable", fail_streak = state.fail_streak, error = %err, "mesh check");
            // After the startup baseline, one failed fetch between good checks is a blip:
            // keep the state and only alert when the next check fails too.
            if state.checks_completed > 0 && state.fail_streak < UNREACHABLE_AFTER_FAILS {
                state.checks_completed += 1;
                return MeshCheckResult {
                    fires,
                    check: MeshCheck::Unreachable(err),
                };
            }
            let prev = state.prev(state.unreachable);
            let mut commit = true;
            let remind_checks = UNREACHABLE_REMIND_SECS.div_ceil(cfg.poll_interval_secs.max(1));
            let remind = prev == Some(true)
                && u64::from(state.fail_streak - state.reported_at_streak) >= remind_checks;
            let report = remind || transition(prev, true) == Transition::Fault;
            if report {
                tracing::warn!(url = %client.url(), error = %err, reminder = remind, "mesh unreachable");
                let event = Event {
                    event: "mesh_unreachable",
                    error: Some(err.clone()),
                    text: Some(unreachable_text(client.url(), &err)),
                    timestamp: checked_at.clone(),
                    ..Default::default()
                };
                match post(webhook, &event).await {
                    Some(n) => fires += n,
                    None => commit = false,
                }
            }
            if commit {
                if report || prev.is_none() {
                    state.reported_at_streak = state.fail_streak;
                }
                state.unreachable = Some(true);
            }
            MeshCheck::Unreachable(err)
        }
        Ok(reports) => {
            state.fail_streak = 0;
            state.reported_at_streak = 0;
            let results = evaluate(&cfg.nodes, &reports);
            let faults = results.iter().filter(|r| !r.is_ok()).count();
            tracing::info!(
                checked_at = %checked_at,
                url = %client.url(),
                status = if faults == 0 { "ok" } else { "fault" },
                ok = results.len() - faults,
                faults,
                reported = reports.len(),
                nodes = %serde_json::to_string(&results).unwrap_or_default(),
                "mesh check"
            );
            let prev = state.prev(state.unreachable);
            let mut commit = true;
            if transition(prev, false) == Transition::Recovered {
                tracing::info!(url = %client.url(), "mesh reachable again");
                let event = Event {
                    event: "mesh_reachable",
                    text: Some(reachable_text(client.url())),
                    timestamp: checked_at.clone(),
                    ..Default::default()
                };
                match post(webhook, &event).await {
                    Some(n) => fires += n,
                    None => commit = false,
                }
            }
            if commit {
                state.unreachable = Some(false);
            }
            for r in &results {
                fires += process_node(r, state, webhook, &checked_at).await;
            }
            MeshCheck::Checked(results)
        }
    };
    state.checks_completed += 1;
    MeshCheckResult { fires, check }
}

async fn process_node(
    r: &NodeResult,
    state: &mut MeshState,
    webhook: &WebhookClient,
    checked_at: &str,
) -> usize {
    let bad = !r.is_ok();
    let prev = state.prev(state.node_bad.get(&r.name).copied());
    let t = transition(prev, bad);
    let (name, text) = match t {
        Transition::None => {
            state.node_bad.insert(r.name.clone(), bad);
            return 0;
        }
        Transition::Fault => ("mesh_fault", fault_text(r)),
        Transition::Recovered => ("mesh_recovered", recovered_text(r)),
    };
    tracing::info!(node = %r.name, event = name, status = ?r.status, meshtype = ?r.meshtype, backhaul = ?r.backhaul, state = ?r.state, "mesh node state change");
    let observed = match &r.status {
        NodeStatus::Ok => "ok".to_string(),
        NodeStatus::Fault(o) => o.clone(),
    };
    let event = Event {
        event: name,
        node: Some(r.name.clone()),
        observed: Some(observed),
        expected: Some(r.expected_rule().to_string()),
        meshtype: r.meshtype.clone(),
        backhaul: r.backhaul.clone(),
        text: Some(text),
        timestamp: checked_at.to_string(),
        ..Default::default()
    };
    match post(webhook, &event).await {
        Some(n) => {
            state.node_bad.insert(r.name.clone(), bad);
            n
        }
        None => 0,
    }
}
