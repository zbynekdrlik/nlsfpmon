//! One mesh check: fetch the Cudy clients, evaluate every configured node, post alerts.
//! Nodes alert when they become faulty, when the fault changes and when they recover; an
//! unusable antenna follows the shared rules of `reachability`. The first check after start
//! is a baseline reported by the startup summary.

use crate::config::MeshConfig;
use crate::cudy::CudyClient;
use crate::mesh::{
    evaluate, fault_text, reachable_text, recovered_text, unreachable_text, MeshCheck, NodeResult,
    NodeStatus,
};
use crate::reachability::{safe_error, Outcome, Reachability};
use crate::types::{Clock, Event};
use crate::webhook::{NotTold, WebhookClient};
use chrono::Utc;
use std::collections::{HashMap, HashSet};

/// Overall limit on one antenna fetch (login + clients), so a hanging antenna cannot
/// stall the MikroTik poll loop the mesh check rides on.
pub const MESH_CHECK_LIMIT: std::time::Duration = std::time::Duration::from_secs(40);

#[derive(Debug, Default)]
pub struct MeshState {
    /// Node name → last reported fault (`NodeResult::fault_kind`), `None` = OK.
    node_fault: HashMap<String, Option<String>>,
    /// Nodes with a fault that could not be delivered: if it ends, the recovery is still told.
    undelivered: HashSet<String>,
    reachability: Reachability,
    /// Completed checks. Only check 0 (covered by the startup summary) baselines silently.
    checks_completed: u64,
}

impl MeshState {
    pub fn new() -> Self {
        Self::default()
    }
}

#[derive(Debug, Clone)]
pub struct MeshCheckResult {
    pub fires: usize,
    pub check: MeshCheck,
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
    clock: &dyn Clock,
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
    let startup = state.checks_completed == 0;
    let now = clock.now();
    webhook.begin_mesh_check(now);
    let outcome = state.reachability.observe(fetched.is_ok(), startup, now);
    let check = match fetched {
        Err(e) => {
            if !state.reachability.is_outage() {
                webhook.skip_check(Some("mesh"), None);
            }
            let err = safe_error(&format!("{:#}", e), &cfg.password);
            tracing::info!(checked_at = %checked_at, url = %client.url(), status = "unreachable", error = %err, "mesh check");
            if outcome == Outcome::Alert {
                let event = Event {
                    event: "mesh_unreachable",
                    error: Some(err.clone()),
                    text: Some(unreachable_text(client.url(), &err)),
                    note: state.reachability.note(),
                    timestamp: checked_at.clone(),
                    ..Default::default()
                };
                if webhook.post(&event).await.is_ok() {
                    fires += 1;
                    state.reachability.alert_delivered(now);
                }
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
            if let Outcome::Recovered { down_for } = outcome {
                let event = Event {
                    event: "mesh_reachable",
                    text: Some(reachable_text(client.url(), down_for)),
                    timestamp: checked_at.clone(),
                    ..Default::default()
                };
                if webhook.post(&event).await.is_ok() {
                    fires += 1;
                    state.reachability.recovery_delivered();
                }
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
    let fault = r.fault_kind();
    let prev = match state.node_fault.get(&r.name) {
        Some(p) => p.clone(),
        // First check: a baseline, reported by the startup summary.
        None if state.checks_completed == 0 => fault.clone(),
        // Not in the summary (antenna unreachable then): counts as "was fine".
        None => None,
    };
    let missed = fault.is_none() && state.undelivered.contains(&r.name);
    if prev == fault && !missed {
        state.node_fault.insert(r.name.clone(), fault);
        return 0;
    }
    let (name, text, observed) = match &r.status {
        NodeStatus::Ok => ("mesh_recovered", recovered_text(r), "ok".to_string()),
        NodeStatus::Fault(o) => ("mesh_fault", fault_text(r), o.clone()),
    };
    let event = Event {
        event: name,
        node: Some(r.name.clone()),
        observed: Some(observed),
        fault: fault.clone(),
        expected: Some(r.expected_rule().to_string()),
        meshtype: r.meshtype.clone(),
        backhaul: r.backhaul.clone(),
        text: Some(text),
        timestamp: checked_at.to_string(),
        ..Default::default()
    };
    if !webhook.is_retry(&event) {
        tracing::info!(node = %r.name, event = name, prev = ?prev, status = ?r.status, meshtype = ?r.meshtype, backhaul = ?r.backhaul, state = ?r.state, "mesh node state change");
    }
    if let Err(e) = webhook.post(&event).await {
        if matches!(e, NotTold::Failed(_)) && fault.is_some() {
            state.undelivered.insert(r.name.clone());
        }
        return 0; // state uncommitted: retried next check
    }
    state.undelivered.remove(&r.name);
    state.node_fault.insert(r.name.clone(), fault);
    1
}
