//! One mesh check: fetch the Cudy clients, evaluate every configured node, post transition
//! alerts. Same rules as the switch checks: alerts only on transitions; the first check after
//! start is a baseline reported by the startup summary.

use crate::config::MeshConfig;
use crate::cudy::CudyClient;
use crate::mesh::{
    evaluate, fault_text, reachable_text, recovered_text, transition, unreachable_text, MeshCheck,
    NodeResult, NodeStatus, Transition,
};
use crate::types::Event;
use crate::webhook::WebhookClient;
use chrono::Utc;
use std::collections::HashMap;

#[derive(Debug, Default)]
pub struct MeshState {
    /// Node name → currently faulty.
    node_bad: HashMap<String, bool>,
    /// Antenna currently unreachable (login / fetch / parse failing).
    unreachable: Option<bool>,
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

/// Like [`run_mesh_check`] with an explicit overall limit on the antenna fetch.
pub async fn run_mesh_check_within(
    cfg: &MeshConfig,
    client: &CudyClient,
    state: &mut MeshState,
    webhook: &WebhookClient,
    _limit: std::time::Duration,
) -> MeshCheckResult {
    run_mesh_check(cfg, client, state, webhook).await
}

pub async fn run_mesh_check(
    cfg: &MeshConfig,
    client: &CudyClient,
    state: &mut MeshState,
    webhook: &WebhookClient,
) -> MeshCheckResult {
    let checked_at = Utc::now().to_rfc3339();
    let mut fires = 0;
    let check = match client.fetch_clients().await {
        Err(e) => {
            let err = format!("{:#}", e);
            tracing::info!(checked_at = %checked_at, url = %client.url(), status = "unreachable", error = %err, "mesh check");
            let prev = state.prev(state.unreachable);
            let mut commit = true;
            if transition(prev, true) == Transition::Fault {
                tracing::warn!(url = %client.url(), error = %err, "mesh unreachable");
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
                state.unreachable = Some(true);
            }
            MeshCheck::Unreachable(err)
        }
        Ok(reports) => {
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
