// Minimal stub so the library compiles for Task 6.
// Real implementation lands in Task 7.
use crate::types::{PortStats, PortStatsSource};

pub struct MikrotikSource;

impl MikrotikSource {
    pub fn new() -> Self {
        Self
    }
}

impl Default for MikrotikSource {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait::async_trait]
impl PortStatsSource for MikrotikSource {
    async fn poll(
        &self,
        _switch_name: &str,
        _host: &str,
        _port: u16,
        _username: &str,
        _password: &str,
        _sfp_prefix: &str,
    ) -> anyhow::Result<Vec<PortStats>> {
        Ok(vec![])
    }
}
