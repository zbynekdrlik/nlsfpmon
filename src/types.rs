use serde::{Deserialize, Serialize};
use std::time::Instant;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PortStats {
    pub name: String,
    pub fcs_error: u64,
    /// RouterOS reported a parseable `rx-fcs-error` for this port. Always true for SFP
    /// ports (rows without it are skipped); a non-SFP port without it gets no FCS check.
    #[serde(default)]
    pub fcs_known: bool,
    pub running: bool,
    /// Name matched `sfp_name_prefix`: link up/down + healthy-after-reconnect monitoring
    /// applies. FCS growth and link speed are checked on every port.
    pub sfp: bool,
    /// Negotiated rate as RouterOS reports it (`100Mbps`, `1Gbps`, ...); `None` if down/unknown.
    pub rate: Option<String>,
    /// Non-local MACs learned on this port (bridge host table), upper case, deduplicated.
    pub macs: Vec<String>,
}

/// One successful poll of a switch.
#[derive(Debug, Clone, Default)]
pub struct Polled {
    pub ports: Vec<PortStats>,
    /// The link rates could not be read: every `rate` is unknown this time.
    pub rate_error: Option<String>,
}

impl From<Vec<PortStats>> for Polled {
    fn from(ports: Vec<PortStats>) -> Self {
        Self {
            ports,
            rate_error: None,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct Event {
    pub event: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub switch: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub port: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub prev_fcs: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub new_fcs: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub delta: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rate: Option<String>,
    /// Expected rate for `port_speed_low` (e.g. `2.5Gbps`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expected: Option<String>,
    /// Name of the expected device / port rule, if any.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub device: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    /// Config name of the switch; `switch` carries its RouterOS identity, which two switches may
    /// share.
    #[serde(skip)]
    pub source: Option<String>,
    /// Kind of a mesh fault (`NodeResult::fault_kind`): `observed` without what flaps by itself.
    #[serde(skip)]
    pub fault: Option<String>,
    /// Remark shown under the message, e.g. that it is the last one (#26).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    /// STP role of a bridge port (`port_blocked` / `port_unblocked`), e.g. `alternate-port`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub role: Option<String>,
    /// Configured mesh node name (`mesh_fault` / `mesh_recovered`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub node: Option<String>,
    /// What was observed on a mesh node, e.g. `backhaul wlan0`, `missing`, `state offline`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub observed: Option<String>,
    /// Mesh node `sysreport.meshtype` as reported (absent when the node is missing).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub meshtype: Option<String>,
    /// Mesh node `sysreport.backhaul` as reported (the root node reports none).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub backhaul: Option<String>,
    /// Error text for `mesh_unreachable`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    pub timestamp: String,
}

/// One bridge port and its current STP role (`/interface/bridge/port/monitor once`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BridgePortRole {
    pub interface: String,
    /// `designated-port`, `root-port`, `alternate-port`, ...; `None` for an inactive port.
    pub role: Option<String>,
}

#[async_trait::async_trait]
pub trait PortStatsSource: Send + Sync {
    async fn fetch_identity(
        &self,
        host: &str,
        port: u16,
        username: &str,
        password: &str,
    ) -> anyhow::Result<String>;

    async fn poll(
        &self,
        switch_name: &str,
        host: &str,
        port: u16,
        username: &str,
        password: &str,
        sfp_prefix: &str,
    ) -> anyhow::Result<Polled>;

    /// STP role of every enabled bridge port on the switch.
    async fn bridge_port_roles(
        &self,
        switch_name: &str,
        host: &str,
        port: u16,
        username: &str,
        password: &str,
    ) -> anyhow::Result<Vec<BridgePortRole>>;
}

pub trait Clock: Send + Sync {
    fn now(&self) -> Instant;
}

pub struct SystemClock;

impl Clock for SystemClock {
    fn now(&self) -> Instant {
        Instant::now()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fcs_event_serializes_with_all_three_fcs_fields() {
        let e = Event {
            event: "fcs_error_grew",
            switch: Some("snv-fast-rack".into()),
            port: Some("sfp-sfpplus1".into()),
            prev_fcs: Some(12),
            new_fcs: Some(17),
            delta: Some(5),
            rate: None,
            expected: None,
            device: None,
            text: None,
            timestamp: "2026-05-07T11:30:00Z".into(),
            ..Default::default()
        };
        let json = serde_json::to_value(&e).unwrap();
        assert_eq!(json["event"], "fcs_error_grew");
        assert_eq!(json["switch"], "snv-fast-rack");
        assert_eq!(json["port"], "sfp-sfpplus1");
        assert_eq!(json["prev_fcs"], 12);
        assert_eq!(json["new_fcs"], 17);
        assert_eq!(json["delta"], 5);
        assert_eq!(json["timestamp"], "2026-05-07T11:30:00Z");
        assert!(json.get("text").is_none());
    }

    #[test]
    fn link_event_omits_fcs_and_text_fields() {
        let e = Event {
            event: "port_connected",
            switch: Some("snv-fast-rack".into()),
            port: Some("sfp-sfpplus1".into()),
            prev_fcs: None,
            new_fcs: None,
            delta: None,
            rate: None,
            expected: None,
            device: None,
            text: None,
            timestamp: "2026-05-07T11:30:00Z".into(),
            ..Default::default()
        };
        let json = serde_json::to_value(&e).unwrap();
        assert_eq!(json["event"], "port_connected");
        assert!(json.get("prev_fcs").is_none());
        assert!(json.get("new_fcs").is_none());
        assert!(json.get("delta").is_none());
        assert!(json.get("text").is_none());
        assert_eq!(json["switch"], "snv-fast-rack");
        assert_eq!(json["port"], "sfp-sfpplus1");
    }

    #[test]
    fn startup_event_omits_per_port_fields() {
        let e = Event {
            event: "nlsfpmon_started",
            switch: None,
            port: None,
            prev_fcs: None,
            new_fcs: None,
            delta: None,
            rate: None,
            expected: None,
            device: None,
            text: Some("🚀 nlsfpmon started\n...".into()),
            timestamp: "2026-05-07T11:30:00Z".into(),
            ..Default::default()
        };
        let json = serde_json::to_value(&e).unwrap();
        assert_eq!(json["event"], "nlsfpmon_started");
        assert!(json["text"].as_str().unwrap().starts_with("🚀"));
        assert_eq!(json["timestamp"], "2026-05-07T11:30:00Z");
        assert!(json.get("switch").is_none());
        assert!(json.get("port").is_none());
        assert!(json.get("prev_fcs").is_none());
        assert!(json.get("rate").is_none());
    }

    #[test]
    fn speed_low_event_carries_rate_and_text() {
        let e = Event {
            event: "port_speed_low",
            switch: Some("router".into()),
            port: Some("ether1".into()),
            prev_fcs: None,
            new_fcs: None,
            delta: None,
            rate: Some("100Mbps".into()),
            expected: None,
            device: None,
            text: Some("🐢 Slow link".into()),
            timestamp: "2026-12-06T11:30:00Z".into(),
            ..Default::default()
        };
        let json = serde_json::to_value(&e).unwrap();
        assert_eq!(json["event"], "port_speed_low");
        assert_eq!(json["rate"], "100Mbps");
        assert_eq!(json["port"], "ether1");
        assert!(json.get("prev_fcs").is_none());
    }

    #[test]
    fn mesh_and_stp_events_carry_only_their_fields() {
        let e = Event {
            event: "mesh_fault",
            node: Some("STAGE".into()),
            observed: Some("backhaul wlan0".into()),
            expected: Some("meshtype wired, backhaul eth".into()),
            meshtype: Some("wired".into()),
            backhaul: Some("wlan0".into()),
            text: Some("📡 Mesh — STAGE: backhaul wlan0 (expected eth)".into()),
            timestamp: "2026-12-07T10:00:00Z".into(),
            ..Default::default()
        };
        let json = serde_json::to_value(&e).unwrap();
        assert_eq!(json["node"], "STAGE");
        assert_eq!(json["observed"], "backhaul wlan0");
        assert_eq!(json["backhaul"], "wlan0");
        assert!(json.get("switch").is_none());
        assert!(json.get("role").is_none());
        assert!(json.get("error").is_none());

        let e = Event {
            event: "port_blocked",
            switch: Some("router".into()),
            port: Some("sfp-sfpplus1 FOH1 audio".into()),
            role: Some("alternate-port".into()),
            timestamp: "2026-12-07T10:00:00Z".into(),
            ..Default::default()
        };
        let json = serde_json::to_value(&e).unwrap();
        assert_eq!(json["role"], "alternate-port");
        assert!(json.get("node").is_none());
        assert!(json.get("meshtype").is_none());
    }
}
