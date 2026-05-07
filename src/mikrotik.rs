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
    async fn fetch_identity(
        &self,
        host: &str,
        port: u16,
        username: &str,
        password: &str,
    ) -> Result<String> {
        let addr = format!("{}:{}", host, port);
        let device = MikrotikDevice::connect(addr.as_str(), username, Some(password))
            .await
            .with_context(|| format!("connect for identity ({})", addr))?;

        let cmd = CommandBuilder::new()
            .command("/system/identity/print")
            .build();
        let mut rx = device
            .send_command(cmd)
            .await
            .with_context(|| format!("send /system/identity/print to {}", addr))?;

        while let Some(event) = rx.recv().await {
            match event {
                Event::Reply { response, .. } => {
                    if let Some(name) = response.attributes.get("name").and_then(|v| v.as_deref()) {
                        return Ok(name.to_string());
                    }
                }
                Event::Done { .. } | Event::Empty { .. } => break,
                Event::Trap { response, .. } => {
                    return Err(anyhow!(
                        "RouterOS trap fetching identity: {}",
                        response.message
                    ));
                }
                Event::Fatal { reason } => {
                    return Err(anyhow!("RouterOS fatal fetching identity: {}", reason));
                }
            }
        }
        Err(anyhow!("/system/identity/print returned no name attribute"))
    }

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
            .attribute("stats-detail", None)
            .build();

        let mut rx = device.send_command(cmd).await.with_context(|| {
            format!(
                "send /interface/ethernet/print stats-detail to {}",
                switch_name
            )
        })?;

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
                    let raw = attrs.get("rx-fcs-error").and_then(|v| v.as_deref());
                    let fcs = match raw {
                        Some(s) => match s.parse::<u64>() {
                            Ok(n) => n,
                            Err(e) => {
                                tracing::warn!(
                                    switch = switch_name,
                                    port = %name,
                                    raw = s,
                                    error = %e,
                                    "rx-fcs-error not parseable; skipping port"
                                );
                                continue;
                            }
                        },
                        None => {
                            tracing::warn!(
                                switch = switch_name,
                                port = %name,
                                "rx-fcs-error attribute missing on stats-detail row; skipping port"
                            );
                            continue;
                        }
                    };
                    let running = attrs
                        .get("running")
                        .and_then(|v| v.as_deref())
                        .map(|s| s.eq_ignore_ascii_case("true"))
                        .unwrap_or(false);
                    out.push(PortStats {
                        name,
                        fcs_error: fcs,
                        running,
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
