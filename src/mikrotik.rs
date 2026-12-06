use crate::types::{PortStats, PortStatsSource};
use anyhow::{anyhow, Context, Result};
use mikrotik_rs::{CommandBuilder, Event, MikrotikDevice};
use std::collections::HashMap;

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

type Attrs = HashMap<String, Option<String>>;

fn attr<'a>(attrs: &'a Attrs, key: &str) -> Option<&'a str> {
    attrs.get(key).and_then(|v| v.as_deref())
}

/// Turn one `/interface/ethernet/print stats-detail` row into a `PortStats`.
///
/// Every named port is returned. SFP ports (name starts with `sfp_prefix`) need a
/// parseable `rx-fcs-error` — without it the row is skipped, as before. Non-SFP ports
/// are only used for the link-speed check, so a missing FCS counter is recorded as 0.
fn port_from_print_row(switch_name: &str, attrs: &Attrs, sfp_prefix: &str) -> Option<PortStats> {
    let name = attr(attrs, "name")?.to_string();
    let sfp = name.starts_with(sfp_prefix);
    let raw = attr(attrs, "rx-fcs-error");
    let fcs = match raw.map(|s| s.parse::<u64>()) {
        Some(Ok(n)) => n,
        Some(Err(e)) if sfp => {
            tracing::warn!(
                switch = switch_name,
                port = %name,
                raw = raw.unwrap_or_default(),
                error = %e,
                "rx-fcs-error not parseable; skipping SFP port"
            );
            return None;
        }
        None if sfp => {
            tracing::warn!(
                switch = switch_name,
                port = %name,
                "rx-fcs-error attribute missing on stats-detail row; skipping SFP port"
            );
            return None;
        }
        _ => 0,
    };
    let running = attr(attrs, "running")
        .map(|s| s.eq_ignore_ascii_case("true"))
        .unwrap_or(false);
    Some(PortStats {
        name,
        fcs_error: fcs,
        running,
        sfp,
        rate: None,
    })
}

/// Attach `rate` values from `/interface/ethernet/monitor once` rows to the ports.
fn apply_rates(switch_name: &str, ports: &mut [PortStats], rates: HashMap<String, String>) {
    for p in ports.iter_mut() {
        p.rate = rates.get(&p.name).cloned();
        if p.running && p.rate.is_none() {
            tracing::debug!(switch = switch_name, port = %p.name, "running port has no rate in monitor output");
        }
    }
}

async fn fetch_rates(
    device: &MikrotikDevice,
    switch_name: &str,
    running: &[String],
) -> Result<HashMap<String, String>> {
    let numbers = running.join(",");
    let cmd = CommandBuilder::new()
        .command("/interface/ethernet/monitor")
        .attribute("numbers", Some(&numbers))
        .attribute("once", None)
        .attribute(".proplist", Some("name,status,rate"))
        .build();
    let mut rx = device
        .send_command(cmd)
        .await
        .with_context(|| format!("send /interface/ethernet/monitor to {}", switch_name))?;
    let mut out = HashMap::new();
    while let Some(event) = rx.recv().await {
        match event {
            Event::Reply { response, .. } => {
                let attrs = &response.attributes;
                if let (Some(name), Some(rate)) = (attr(attrs, "name"), attr(attrs, "rate")) {
                    out.insert(name.to_string(), rate.to_string());
                }
            }
            Event::Done { .. } | Event::Empty { .. } => break,
            Event::Trap { response, .. } => {
                return Err(anyhow!(
                    "RouterOS trap from {} (monitor): {}",
                    switch_name,
                    response.message
                ));
            }
            Event::Fatal { reason } => {
                return Err(anyhow!(
                    "RouterOS fatal from {} (monitor): {}",
                    switch_name,
                    reason
                ));
            }
        }
    }
    tracing::debug!(switch = switch_name, requested = running.len(), got = out.len(), rates = ?out, "link rates fetched");
    if out.len() < running.len() {
        let missing: Vec<&String> = running.iter().filter(|n| !out.contains_key(*n)).collect();
        tracing::warn!(
            switch = switch_name,
            requested = running.len(),
            got = out.len(),
            missing = ?missing,
            "monitor returned no rate for some running ports; slow-link check blind for them"
        );
    }
    Ok(out)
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
                    if let Some(ps) =
                        port_from_print_row(switch_name, &response.attributes, sfp_prefix)
                    {
                        out.push(ps);
                    }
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

        let running: Vec<String> = out
            .iter()
            .filter(|p| p.running)
            .map(|p| p.name.clone())
            .collect();
        if !running.is_empty() {
            // A failed rate fetch must not hide FCS/link data: log and continue with unknown rates.
            match fetch_rates(&device, switch_name, &running).await {
                Ok(rates) => apply_rates(switch_name, &mut out, rates),
                Err(e) => {
                    tracing::warn!(switch = switch_name, error = ?e, "link rate fetch failed; speed check skipped this cycle")
                }
            }
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(pairs: &[(&str, &str)]) -> Attrs {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), Some(v.to_string())))
            .collect()
    }

    #[test]
    fn sfp_row_parsed_with_fcs() {
        let p = port_from_print_row(
            "sw",
            &row(&[
                ("name", "sfp-sfpplus1"),
                ("rx-fcs-error", "7"),
                ("running", "true"),
            ]),
            "sfp",
        )
        .unwrap();
        assert_eq!(p.name, "sfp-sfpplus1");
        assert_eq!(p.fcs_error, 7);
        assert!(p.running);
        assert!(p.sfp);
        assert_eq!(p.rate, None);
    }

    #[test]
    fn sfp_row_without_fcs_is_skipped() {
        assert!(
            port_from_print_row("sw", &row(&[("name", "sfp1"), ("running", "true")]), "sfp")
                .is_none()
        );
        assert!(port_from_print_row(
            "sw",
            &row(&[("name", "sfp1"), ("rx-fcs-error", "x"), ("running", "true")]),
            "sfp"
        )
        .is_none());
    }

    #[test]
    fn copper_row_kept_even_without_fcs() {
        let p = port_from_print_row(
            "sw",
            &row(&[("name", "ether1"), ("running", "true")]),
            "sfp",
        )
        .unwrap();
        assert_eq!(p.name, "ether1");
        assert!(!p.sfp);
        assert!(p.running);
        assert_eq!(p.fcs_error, 0);
    }

    #[test]
    fn row_without_name_is_skipped() {
        assert!(port_from_print_row("sw", &row(&[("running", "true")]), "sfp").is_none());
    }

    #[test]
    fn missing_running_means_down() {
        let p = port_from_print_row("sw", &row(&[("name", "ether2")]), "sfp").unwrap();
        assert!(!p.running);
    }

    #[test]
    fn rates_applied_by_name() {
        let mut ports = vec![
            port_from_print_row(
                "sw",
                &row(&[("name", "ether1"), ("running", "true")]),
                "sfp",
            )
            .unwrap(),
            port_from_print_row(
                "sw",
                &row(&[("name", "ether2"), ("running", "false")]),
                "sfp",
            )
            .unwrap(),
        ];
        let rates: HashMap<String, String> = [("ether1".to_string(), "100Mbps".to_string())]
            .into_iter()
            .collect();
        apply_rates("sw", &mut ports, rates);
        assert_eq!(ports[0].rate.as_deref(), Some("100Mbps"));
        assert_eq!(ports[1].rate, None);
    }
}
