//! Cudy mesh backhaul rules: parse the `admin/network/mesh/clients` JSON and decide, per
//! configured node, whether it is linked the way it must be (cabled backhaul). Pure — the
//! HTTP side lives in `cudy.rs`.

use crate::config::{MeshNodeConfig, MeshRole};
use serde::Serialize;
use serde_json::Value;

/// What the mesh root reports about one antenna.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct NodeReport {
    /// `sysreport.macaddr`, upper case.
    pub mac: String,
    /// Top-level `name` as the antenna calls itself.
    pub name: Option<String>,
    /// Top-level `state` (`connected` on satellites; the root has none).
    pub state: Option<String>,
    pub meshtype: Option<String>,
    /// `sysreport.backhaul` (`eth`, `wlan…`); the root has none.
    pub backhaul: Option<String>,
}

/// Longest body excerpt put into a warning / error.
const BODY_EXCERPT: usize = 300;

pub fn excerpt(body: &str) -> String {
    let mut s: String = body.chars().take(BODY_EXCERPT).collect();
    if body.chars().count() > BODY_EXCERPT {
        s.push('…');
    }
    s
}

fn str_field(v: &Value, key: &str) -> Option<String> {
    match v.get(key)? {
        Value::String(s) => Some(s.trim().to_string()),
        Value::Number(n) => Some(n.to_string()),
        Value::Bool(b) => Some(b.to_string()),
        _ => None,
    }
}

/// Parse the clients JSON (firmware AP3600 2.5.26): a top-level array with one entry per
/// antenna, `{id, name, state?, sysreport: {macaddr, meshtype, backhaul?, ...}}`.
///
/// Adapt HERE if a firmware changes the shape. An entry without `sysreport.macaddr` is
/// skipped with a warning; anything other than an array is an error (the check then
/// counts as failed instead of reporting every node missing).
pub fn parse_clients(body: &str) -> Result<Vec<NodeReport>, String> {
    let v: Value = serde_json::from_str(body)
        .map_err(|e| format!("mesh clients: not JSON ({}): {}", e, excerpt(body)))?;
    let Value::Array(entries) = v else {
        return Err(format!(
            "mesh clients: unrecognised shape (expected a JSON array): {}",
            excerpt(body)
        ));
    };
    let mut out = Vec::with_capacity(entries.len());
    for entry in &entries {
        let sys = entry.get("sysreport").unwrap_or(&Value::Null);
        let Some(mac) = str_field(sys, "macaddr") else {
            tracing::warn!(
                entry = %excerpt(&entry.to_string()),
                "mesh clients entry without sysreport.macaddr; skipped"
            );
            continue;
        };
        out.push(NodeReport {
            mac: mac.to_ascii_uppercase().replace('-', ":"),
            name: str_field(entry, "name"),
            state: str_field(entry, "state"),
            meshtype: str_field(sys, "meshtype"),
            backhaul: str_field(sys, "backhaul"),
        });
    }
    Ok(out)
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "status", content = "observed", rename_all = "lowercase")]
pub enum NodeStatus {
    Ok,
    /// What is wrong, e.g. `missing`, `meshtype auto`, `backhaul wlan0`, `state offline`.
    Fault(String),
}

/// One configured node's verdict in one check.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct NodeResult {
    pub name: String,
    pub role: &'static str,
    pub meshtype: Option<String>,
    pub backhaul: Option<String>,
    pub state: Option<String>,
    #[serde(flatten)]
    pub status: NodeStatus,
}

impl NodeResult {
    pub fn is_ok(&self) -> bool {
        self.status == NodeStatus::Ok
    }

    /// The whole rule for this node's role (the `expected` webhook field).
    pub fn expected_rule(&self) -> &'static str {
        if self.role == "root" {
            "meshtype wired"
        } else {
            "meshtype wired, backhaul eth"
        }
    }

    /// The expected values of the failing aspects, for alert texts (`wired`, `eth`,
    /// `connected`, `wired, eth`).
    pub fn expected(&self) -> String {
        let NodeStatus::Fault(o) = &self.status else {
            return "wired".into();
        };
        let expected: Vec<&str> = o
            .split(", ")
            .map(|aspect| match aspect {
                a if a.starts_with("backhaul") => "eth",
                a if a.starts_with("state") => "connected",
                _ => "wired",
            })
            .collect();
        expected.join(", ")
    }

    /// What makes this fault different from another one; `None` = OK. A change alerts again.
    /// The concrete WiFi band or connection state is left out: those flap by themselves.
    pub fn fault_kind(&self) -> Option<String> {
        let NodeStatus::Fault(o) = &self.status else {
            return None;
        };
        let kinds: Vec<&str> = o
            .split(", ")
            .map(|aspect| match aspect {
                a if a.starts_with("backhaul") => "backhaul",
                a if a.starts_with("state") => "state",
                a => a,
            })
            .collect();
        Some(kinds.join(", "))
    }
}

fn eq(v: Option<&str>, want: &str) -> bool {
    v.is_some_and(|s| s.eq_ignore_ascii_case(want))
}

fn shown(v: Option<&str>) -> &str {
    match v {
        Some(s) if !s.is_empty() => s,
        _ => "none",
    }
}

/// The rule for one configured node:
/// * root — OK iff `meshtype == wired`;
/// * wired — OK iff `meshtype == wired` AND `backhaul == eth` AND `state == connected`;
/// * a node not reported at all is `missing`.
///
/// The fault names every failing aspect (`meshtype auto, backhaul 5G WiFi`).
pub fn evaluate_node(node: &MeshNodeConfig, reports: &[NodeReport]) -> NodeResult {
    let report = reports
        .iter()
        .find(|r| r.mac.eq_ignore_ascii_case(&node.mac));
    let role = match node.role {
        MeshRole::Root => "root",
        MeshRole::Wired => "wired",
    };
    let status = match report {
        None => NodeStatus::Fault("missing".into()),
        Some(r) => {
            let meshtype = r.meshtype.as_deref();
            let backhaul = r.backhaul.as_deref();
            let state = r.state.as_deref();
            let wired_node = node.role == MeshRole::Wired;
            let mut faults = Vec::new();
            if !eq(meshtype, "wired") {
                faults.push(format!("meshtype {}", shown(meshtype)));
            }
            if wired_node && !eq(backhaul, "eth") {
                faults.push(format!("backhaul {}", shown(backhaul)));
            }
            // An absent state is only worth naming when nothing else is wrong.
            if wired_node && !eq(state, "connected") && (state.is_some() || faults.is_empty()) {
                faults.push(format!("state {}", shown(state)));
            }
            if faults.is_empty() {
                NodeStatus::Ok
            } else {
                NodeStatus::Fault(faults.join(", "))
            }
        }
    };
    NodeResult {
        name: node.name.clone(),
        role,
        meshtype: report.and_then(|r| r.meshtype.clone()),
        backhaul: report.and_then(|r| r.backhaul.clone()),
        state: report.and_then(|r| r.state.clone()),
        status,
    }
}

pub fn evaluate(nodes: &[MeshNodeConfig], reports: &[NodeReport]) -> Vec<NodeResult> {
    nodes.iter().map(|n| evaluate_node(n, reports)).collect()
}

/// `Err` when the answer does not list the mesh root (or anything at all): the root always
/// lists itself, so the answer is incomplete (antenna just booting) and says nothing about
/// the other nodes.
pub fn check_complete(nodes: &[MeshNodeConfig], reports: &[NodeReport]) -> Result<(), String> {
    let absent = nodes
        .iter()
        .filter(|n| n.role == MeshRole::Root)
        .find(|n| !reports.iter().any(|r| r.mac.eq_ignore_ascii_case(&n.mac)));
    match absent {
        Some(n) => Err(format!(
            "incomplete mesh answer: root {} ({}) not listed among {} nodes",
            n.name,
            n.mac,
            reports.len()
        )),
        None if reports.is_empty() => Err("incomplete mesh answer: no nodes listed".into()),
        None => Ok(()),
    }
}

/// Outcome of one mesh check (for the startup summary and tests).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MeshCheck {
    /// Login or fetch failed, or the answer was not understood.
    Unreachable(String),
    Checked(Vec<NodeResult>),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Transition {
    None,
    /// Went bad (node fault / mesh unreachable).
    Fault,
    /// Back to good.
    Recovered,
}

/// Transition for a two-state value. `prev_bad == None` = first observation: a baseline
/// (the startup summary reports it), no alert.
pub fn transition(prev_bad: Option<bool>, bad: bool) -> Transition {
    match (prev_bad, bad) {
        (Some(false), true) => Transition::Fault,
        (Some(true), false) => Transition::Recovered,
        _ => Transition::None,
    }
}

pub fn fault_text(r: &NodeResult) -> String {
    match &r.status {
        NodeStatus::Fault(o) if o == "missing" => format!("📡 Mesh — {}: missing", r.name),
        NodeStatus::Fault(o) => format!("📡 Mesh — {}: {} (expected {})", r.name, o, r.expected()),
        NodeStatus::Ok => format!("📡 Mesh — {}: OK", r.name),
    }
}

pub fn recovered_text(r: &NodeResult) -> String {
    let mut s = format!(
        "✅ Mesh — {}: OK (meshtype {}",
        r.name,
        shown(r.meshtype.as_deref())
    );
    if let Some(b) = &r.backhaul {
        s.push_str(&format!(", backhaul {}", b));
    }
    s.push(')');
    s
}

pub fn unreachable_text(url: &str, error: &str) -> String {
    format!(
        "⚠️ Mesh unreachable — antennas are NOT being watched ({}): {}",
        url, error
    )
}

pub fn reachable_text(url: &str, down_for: std::time::Duration) -> String {
    format!(
        "✅ Mesh reachable again — {} (not watched for {})",
        url,
        crate::reachability::human_duration(down_for)
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = include_str!("../tests/fixtures/cudy_mesh_clients.json");

    fn node(name: &str, mac: &str, role: MeshRole) -> MeshNodeConfig {
        MeshNodeConfig {
            name: name.into(),
            mac: mac.into(),
            role,
        }
    }

    fn nodes() -> Vec<MeshNodeConfig> {
        vec![
            node("FOH1", "D4:0D:AB:03:6C:78", MeshRole::Root),
            node("STAGE", "D4:0D:AB:03:67:04", MeshRole::Wired),
            node("FOH2", "D4:0D:AB:03:6F:AC", MeshRole::Wired),
        ]
    }

    fn report(
        mac: &str,
        state: Option<&str>,
        meshtype: Option<&str>,
        backhaul: Option<&str>,
    ) -> NodeReport {
        NodeReport {
            mac: mac.into(),
            name: None,
            state: state.map(String::from),
            meshtype: meshtype.map(String::from),
            backhaul: backhaul.map(String::from),
        }
    }

    #[test]
    fn parses_real_firmware_sample() {
        let r = parse_clients(SAMPLE).unwrap();
        assert_eq!(r.len(), 3);
        assert_eq!(r[0].mac, "D4:0D:AB:03:6C:78");
        assert_eq!(r[0].name.as_deref(), Some("FOH1"));
        assert_eq!(r[0].state, None);
        assert_eq!(r[0].meshtype.as_deref(), Some("wired"));
        assert_eq!(r[0].backhaul, None);
        assert_eq!(r[1].mac, "D4:0D:AB:03:67:04");
        assert_eq!(r[1].state.as_deref(), Some("connected"));
        assert_eq!(r[1].backhaul.as_deref(), Some("eth"));
    }

    #[test]
    fn real_sample_is_all_ok() {
        let results = evaluate(&nodes(), &parse_clients(SAMPLE).unwrap());
        assert!(results.iter().all(NodeResult::is_ok), "{:?}", results);
    }

    #[test]
    fn mac_lowercase_normalised_and_entry_without_mac_skipped() {
        let body = r#"[{"name":"x","sysreport":{"macaddr":"d4:0d:ab:03:67:04","meshtype":"wired"}},
                       {"name":"no-mac","sysreport":{"meshtype":"wired"}},
                       {"name":"no-sysreport"}]"#;
        let r = parse_clients(body).unwrap();
        assert_eq!(r.len(), 1);
        assert_eq!(r[0].mac, "D4:0D:AB:03:67:04");
    }

    #[test]
    fn non_array_or_non_json_is_an_error_with_excerpt() {
        let err = parse_clients(r#"{"clients":[]}"#).unwrap_err();
        assert!(err.contains("unrecognised shape"), "{}", err);
        assert!(err.contains("clients"), "{}", err);
        let long = format!("<html>{}</html>", "x".repeat(1000));
        let err = parse_clients(&long).unwrap_err();
        assert!(err.contains("not JSON"), "{}", err);
        assert!(err.len() < 500, "{}", err.len());
        assert!(parse_clients("[]").unwrap().is_empty());
    }

    #[test]
    fn root_ok_only_when_wired() {
        let n = node("FOH1", "AA:AA:AA:AA:AA:01", MeshRole::Root);
        let ok = evaluate_node(
            &n,
            &[report("AA:AA:AA:AA:AA:01", None, Some("wired"), None)],
        );
        assert!(ok.is_ok());
        let bad = evaluate_node(&n, &[report("AA:AA:AA:AA:AA:01", None, Some("auto"), None)]);
        assert_eq!(bad.status, NodeStatus::Fault("meshtype auto".into()));
        assert_eq!(
            fault_text(&bad),
            "📡 Mesh — FOH1: meshtype auto (expected wired)"
        );
    }

    #[test]
    fn wired_node_needs_wired_meshtype_and_eth_backhaul() {
        let n = node("STAGE", "AA:AA:AA:AA:AA:02", MeshRole::Wired);
        let mac = "AA:AA:AA:AA:AA:02";
        let c = Some("connected");
        assert!(evaluate_node(&n, &[report(mac, c, Some("wired"), Some("eth"))]).is_ok());
        assert!(evaluate_node(&n, &[report(mac, c, Some("WIRED"), Some("ETH"))]).is_ok());
        let wlan = evaluate_node(&n, &[report(mac, c, Some("wired"), Some("wlan0"))]);
        assert_eq!(wlan.status, NodeStatus::Fault("backhaul wlan0".into()));
        assert_eq!(
            fault_text(&wlan),
            "📡 Mesh — STAGE: backhaul wlan0 (expected eth)"
        );
        assert_eq!(wlan.backhaul.as_deref(), Some("wlan0"));
        let none = evaluate_node(&n, &[report(mac, c, Some("wired"), None)]);
        assert_eq!(none.status, NodeStatus::Fault("backhaul none".into()));
        let auto = evaluate_node(&n, &[report(mac, c, Some("auto"), Some("eth"))]);
        assert_eq!(auto.status, NodeStatus::Fault("meshtype auto".into()));
        let other = evaluate_node(&n, &[report(mac, c, Some("wired"), Some("eth1"))]);
        assert_eq!(other.status, NodeStatus::Fault("backhaul eth1".into()));
    }

    #[test]
    fn satellite_state_other_than_connected_is_a_fault() {
        let n = node("FOH2", "AA:AA:AA:AA:AA:03", MeshRole::Wired);
        let r = evaluate_node(
            &n,
            &[report(
                "AA:AA:AA:AA:AA:03",
                Some("disconnected"),
                Some("wired"),
                Some("eth"),
            )],
        );
        assert_eq!(r.status, NodeStatus::Fault("state disconnected".into()));
        assert_eq!(
            fault_text(&r),
            "📡 Mesh — FOH2: state disconnected (expected connected)"
        );
        assert_eq!(r.state.as_deref(), Some("disconnected"));
    }

    #[test]
    fn satellite_without_state_is_a_fault_but_root_is_not() {
        let mac = "AA:AA:AA:AA:AA:03";
        let reports = [report(mac, None, Some("wired"), Some("eth"))];
        let r = evaluate_node(&node("FOH2", mac, MeshRole::Wired), &reports);
        assert_eq!(r.status, NodeStatus::Fault("state none".into()));
        assert_eq!(
            fault_text(&r),
            "📡 Mesh — FOH2: state none (expected connected)"
        );
        assert!(evaluate_node(&node("FOH1", mac, MeshRole::Root), &reports).is_ok());
    }

    #[test]
    fn every_failing_aspect_is_named() {
        let mac = "AA:AA:AA:AA:AA:03";
        let r = evaluate_node(
            &node("FOH2", mac, MeshRole::Wired),
            &[report(
                mac,
                Some("connected"),
                Some("auto"),
                Some("5G WiFi"),
            )],
        );
        assert_eq!(
            fault_text(&r),
            "📡 Mesh — FOH2: meshtype auto, backhaul 5G WiFi (expected wired, eth)"
        );
    }

    #[test]
    fn missing_node_is_a_fault() {
        let n = node("FOH2", "AA:AA:AA:AA:AA:03", MeshRole::Wired);
        let r = evaluate_node(
            &n,
            &[report(
                "AA:AA:AA:AA:AA:09",
                None,
                Some("wired"),
                Some("eth"),
            )],
        );
        assert_eq!(r.status, NodeStatus::Fault("missing".into()));
        assert_eq!(fault_text(&r), "📡 Mesh — FOH2: missing");
        assert_eq!(r.meshtype, None);
    }

    #[test]
    fn transitions_baseline_fault_recovery() {
        assert_eq!(transition(None, true), Transition::None);
        assert_eq!(transition(None, false), Transition::None);
        assert_eq!(transition(Some(false), true), Transition::Fault);
        assert_eq!(transition(Some(true), true), Transition::None);
        assert_eq!(transition(Some(true), false), Transition::Recovered);
        assert_eq!(transition(Some(false), false), Transition::None);
    }

    #[test]
    fn recovered_text_shows_observed_values() {
        let n = node("STAGE", "AA:AA:AA:AA:AA:02", MeshRole::Wired);
        let r = evaluate_node(
            &n,
            &[report(
                "AA:AA:AA:AA:AA:02",
                Some("connected"),
                Some("wired"),
                Some("eth"),
            )],
        );
        assert_eq!(
            recovered_text(&r),
            "✅ Mesh — STAGE: OK (meshtype wired, backhaul eth)"
        );
    }

    #[test]
    fn node_result_serializes_status_and_observed_for_the_log_line() {
        let n = node("STAGE", "AA:AA:AA:AA:AA:02", MeshRole::Wired);
        let r = evaluate_node(
            &n,
            &[report(
                "AA:AA:AA:AA:AA:02",
                None,
                Some("wired"),
                Some("wlan0"),
            )],
        );
        let j = serde_json::to_value(&r).unwrap();
        assert_eq!(j["name"], "STAGE");
        assert_eq!(j["status"], "fault");
        assert_eq!(j["observed"], "backhaul wlan0");
        assert_eq!(j["backhaul"], "wlan0");
    }
}
