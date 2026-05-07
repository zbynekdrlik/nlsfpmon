use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PortStats {
    pub name: String,
    pub fcs_error: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Event {
    pub event: &'static str,
    pub switch: String,
    pub port: String,
    pub prev_fcs: u64,
    pub new_fcs: u64,
    pub delta: u64,
    pub timestamp: String, // RFC 3339 UTC
}

#[async_trait::async_trait]
pub trait PortStatsSource: Send + Sync {
    /// Poll one switch and return only SFP ports (caller filters by prefix).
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn event_serializes_with_expected_keys() {
        let e = Event {
            event: "fcs_error_grew",
            switch: "switch-1".into(),
            port: "sfp-sfpplus1".into(),
            prev_fcs: 12,
            new_fcs: 17,
            delta: 5,
            timestamp: "2026-05-07T11:30:00Z".into(),
        };
        let json = serde_json::to_value(&e).unwrap();
        assert_eq!(json["event"], "fcs_error_grew");
        assert_eq!(json["switch"], "switch-1");
        assert_eq!(json["port"], "sfp-sfpplus1");
        assert_eq!(json["prev_fcs"], 12);
        assert_eq!(json["new_fcs"], 17);
        assert_eq!(json["delta"], 5);
        assert_eq!(json["timestamp"], "2026-05-07T11:30:00Z");
    }
}
