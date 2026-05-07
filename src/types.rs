use serde::{Deserialize, Serialize};
use std::time::Instant;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PortStats {
    pub name: String,
    pub fcs_error: u64,
    pub running: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Event {
    pub event: &'static str,
    pub switch: String,
    pub port: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub prev_fcs: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub new_fcs: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub delta: Option<u64>,
    pub timestamp: String,
}

#[async_trait::async_trait]
pub trait PortStatsSource: Send + Sync {
    /// Fetch the switch's RouterOS /system identity name.
    /// Caller falls back to the config `name` on Err.
    async fn fetch_identity(
        &self,
        host: &str,
        port: u16,
        username: &str,
        password: &str,
    ) -> anyhow::Result<String>;

    /// Poll one switch and return SFP-prefixed ports with their FCS counter and running flag.
    async fn poll(
        &self,
        switch_name: &str,
        host: &str,
        port: u16,
        username: &str,
        password: &str,
        sfp_prefix: &str,
    ) -> anyhow::Result<Vec<PortStats>>;
}

/// Injected clock for testable time-based logic in the monitor.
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
            switch: "snv-fast-rack".into(),
            port: "sfp-sfpplus1".into(),
            prev_fcs: Some(12),
            new_fcs: Some(17),
            delta: Some(5),
            timestamp: "2026-05-07T11:30:00Z".into(),
        };
        let json = serde_json::to_value(&e).unwrap();
        assert_eq!(json["event"], "fcs_error_grew");
        assert_eq!(json["switch"], "snv-fast-rack");
        assert_eq!(json["port"], "sfp-sfpplus1");
        assert_eq!(json["prev_fcs"], 12);
        assert_eq!(json["new_fcs"], 17);
        assert_eq!(json["delta"], 5);
        assert_eq!(json["timestamp"], "2026-05-07T11:30:00Z");
    }

    #[test]
    fn link_event_omits_fcs_fields() {
        let e = Event {
            event: "port_connected",
            switch: "snv-fast-rack".into(),
            port: "sfp-sfpplus1".into(),
            prev_fcs: None,
            new_fcs: None,
            delta: None,
            timestamp: "2026-05-07T11:30:00Z".into(),
        };
        let json = serde_json::to_value(&e).unwrap();
        assert_eq!(json["event"], "port_connected");
        assert!(
            json.get("prev_fcs").is_none(),
            "prev_fcs should be omitted, got: {}",
            json
        );
        assert!(json.get("new_fcs").is_none());
        assert!(json.get("delta").is_none());
    }
}
