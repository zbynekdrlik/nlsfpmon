use crate::types::{PortStats, PortStatsSource};
use anyhow::{anyhow, Context, Result};
use mikrotik_rs::{CommandBuilder, Event, MikrotikDevice};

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
        switch_name: &str,
        host: &str,
        port: u16,
        username: &str,
        password: &str,
        sfp_prefix: &str,
    ) -> Result<Vec<PortStats>> {
        let addr = format!("{}:{}", host, port);

        let device = MikrotikDevice::connect(addr.as_str(), username, Some(password))
            .await
            .with_context(|| format!("connect {} ({})", switch_name, addr))?;

        let cmd = CommandBuilder::new()
            .command("/interface/ethernet/print")
            .attribute("stats", None)
            .build();

        let mut rx = device
            .send_command(cmd)
            .await
            .with_context(|| format!("send /interface/ethernet/print stats to {}", switch_name))?;

        let mut out = Vec::new();
        while let Some(event) = rx.recv().await {
            match event {
                Event::Reply { response, .. } => {
                    let attrs = &response.attributes;
                    let name = match attrs.get("name").and_then(|v| v.as_deref()) {
                        Some(n) => n.to_string(),
                        None => continue,
                    };
                    if !name.starts_with(sfp_prefix) {
                        continue;
                    }
                    let fcs = attrs
                        .get("rx-fcs-error")
                        .and_then(|v| v.as_deref())
                        .and_then(|s| s.parse::<u64>().ok())
                        .unwrap_or(0);
                    out.push(PortStats {
                        name,
                        fcs_error: fcs,
                    });
                }
                Event::Done { .. } | Event::Empty { .. } => break,
                Event::Trap { response, .. } => {
                    return Err(anyhow!(
                        "RouterOS trap from {}: {}",
                        switch_name,
                        response.message
                    ));
                }
                Event::Fatal { reason } => {
                    return Err(anyhow!("RouterOS fatal from {}: {}", switch_name, reason));
                }
            }
        }
        Ok(out)
    }
}
