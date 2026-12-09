use crate::types::{BridgePortRole, Polled, PortStats, PortStatsSource};
use anyhow::{anyhow, Context, Result};
use mikrotik_rs::{CommandBuilder, Event, MikrotikDevice};
use std::collections::{HashMap, HashSet};
use std::sync::Mutex;

pub struct MikrotikSource {
    /// (switch, port) already warned about as "running but no rate" — warn once until a rate
    /// shows up again, instead of every poll.
    rate_missing_warned: Mutex<HashSet<(String, String)>>,
    /// Switches whose bridge host fetch is currently failing (warn once, info on recovery).
    bridge_fail_warned: Mutex<HashSet<String>>,
}

impl MikrotikSource {
    pub fn new() -> Self {
        Self {
            rate_missing_warned: Mutex::new(HashSet::new()),
            bridge_fail_warned: Mutex::new(HashSet::new()),
        }
    }

    /// Ports that newly lack a rate (returned for warning); ports that got a rate again are
    /// forgotten so a later loss warns again.
    fn newly_missing(
        &self,
        switch_name: &str,
        running: &[String],
        rates: &HashMap<String, String>,
    ) -> Vec<String> {
        let mut warned = self
            .rate_missing_warned
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut out = Vec::new();
        for name in running {
            let k = (switch_name.to_string(), name.clone());
            if rates.contains_key(name) {
                warned.remove(&k);
            } else if warned.insert(k) {
                out.push(name.clone());
            }
        }
        out
    }
}

impl Default for MikrotikSource {
    fn default() -> Self {
        Self::new()
    }
}

type Attrs = HashMap<String, Option<String>>;

/// Upper bound for one command's complete reply. RouterOS answers these one-shot
/// commands in milliseconds; this only turns a stuck command into an error so one
/// device cannot stall the monitor loop.
const REPLY_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

/// Collect every reply row of one command until `!done` / `!empty`.
/// `!trap` / `!fatal` are errors naming `what` on `switch_name`.
async fn collect_rows(
    rx: &mut tokio::sync::mpsc::UnboundedReceiver<Event>,
    switch_name: &str,
    what: &str,
) -> Result<Vec<Attrs>> {
    let mut rows = Vec::new();
    let deadline = tokio::time::Instant::now() + REPLY_TIMEOUT;
    loop {
        let next = match tokio::time::timeout_at(deadline, rx.recv()).await {
            Ok(next) => next,
            Err(_) => {
                return Err(anyhow!(
                    "RouterOS reply from {} ({}) had no !done within {:?} ({} rows so far)",
                    switch_name,
                    what,
                    REPLY_TIMEOUT,
                    rows.len()
                ));
            }
        };
        match next {
            Some(Event::Reply { response, .. }) => rows.push(response.attributes),
            Some(Event::Done { .. }) | Some(Event::Empty { .. }) => return Ok(rows),
            Some(Event::Trap { response, .. }) => {
                return Err(anyhow!(
                    "RouterOS trap from {} ({}): {}",
                    switch_name,
                    what,
                    response.message
                ));
            }
            Some(Event::Fatal { reason }) => {
                return Err(anyhow!(
                    "RouterOS fatal from {} ({}): {}",
                    switch_name,
                    what,
                    reason
                ));
            }
            None => {
                return Err(anyhow!(
                    "RouterOS reply from {} ({}) ended without !done after {} rows (command cancelled or connection lost)",
                    switch_name,
                    what,
                    rows.len()
                ));
            }
        }
    }
}

fn attr<'a>(attrs: &'a Attrs, key: &str) -> Option<&'a str> {
    attrs.get(key).and_then(|v| v.as_deref())
}

/// Turn one `/interface/ethernet/print stats-detail` row into a `PortStats`.
///
/// Every named port is returned. SFP ports (name starts with `sfp_prefix`) need a
/// parseable `rx-fcs-error` — without it the row is skipped, as before. A non-SFP port
/// without a parseable counter is kept for the link-speed check with `fcs_known = false`
/// (no FCS check).
fn port_from_print_row(switch_name: &str, attrs: &Attrs, sfp_prefix: &str) -> Option<PortStats> {
    let name = attr(attrs, "name")?.to_string();
    let sfp = name.starts_with(sfp_prefix);
    let raw = attr(attrs, "rx-fcs-error");
    let parsed = raw.map(|s| s.parse::<u64>());
    let fcs_known = matches!(parsed, Some(Ok(_)));
    let fcs = match parsed {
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
        fcs_known,
        running,
        sfp,
        rate: None,
        macs: Vec::new(),
    })
}

/// Group `/interface/bridge/host` rows into port → sorted unique non-local MACs (upper case).
fn macs_by_port(rows: &[Attrs]) -> HashMap<String, Vec<String>> {
    let mut map: HashMap<String, Vec<String>> = HashMap::new();
    for r in rows {
        if attr(r, "local") == Some("true") {
            continue;
        }
        let port = attr(r, "on-interface").or_else(|| attr(r, "interface"));
        if let (Some(port), Some(mac)) = (port, attr(r, "mac-address")) {
            map.entry(port.to_string())
                .or_default()
                .push(mac.to_ascii_uppercase());
        }
    }
    for v in map.values_mut() {
        v.sort();
        v.dedup();
    }
    map
}

async fn fetch_bridge_hosts(device: &MikrotikDevice, switch_name: &str) -> Result<Vec<Attrs>> {
    let cmd = CommandBuilder::new()
        .command("/interface/bridge/host/print")
        .attribute(
            ".proplist",
            Some("mac-address,on-interface,interface,local"),
        )
        .build();
    let mut rx = device
        .send_command(cmd)
        .await
        .with_context(|| format!("send /interface/bridge/host/print to {}", switch_name))?;
    collect_rows(&mut rx, switch_name, "bridge host").await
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

/// Upper bound for TCP connect + API login (normally milliseconds on the LAN).
const CONNECT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(15);

/// TCP connect + API login, bounded by `CONNECT_TIMEOUT` so a device that accepts the
/// connection but never answers `/login` cannot stall the monitor loop.
async fn connect_device(addr: &str, username: &str, password: &str) -> Result<MikrotikDevice> {
    match tokio::time::timeout(
        CONNECT_TIMEOUT,
        MikrotikDevice::connect(addr, username, Some(password)),
    )
    .await
    {
        Ok(res) => Ok(res?),
        Err(_) => Err(anyhow!(
            "{}: no login answer within {:?}",
            addr,
            CONNECT_TIMEOUT
        )),
    }
}

/// `/interface/ethernet/monitor numbers=<running> once` — `once` makes it a one-shot
/// command; without it `monitor` streams forever.
fn monitor_command(running: &[String]) -> mikrotik_rs::Command {
    CommandBuilder::new()
        .command("/interface/ethernet/monitor")
        .attribute("numbers", Some(&running.join(",")))
        .flag("once")
        .attribute(".proplist", Some("name,status,rate"))
        .build()
}

/// `/interface/ethernet/print stats-detail` — `stats-detail` carries `rx-fcs-error`.
fn ethernet_print_command() -> mikrotik_rs::Command {
    CommandBuilder::new()
        .command("/interface/ethernet/print")
        .flag("stats-detail")
        .build()
}

/// `/interface/bridge/port/print` — `.id` is what `monitor numbers=` takes.
fn bridge_port_print_command() -> mikrotik_rs::Command {
    CommandBuilder::new()
        .command("/interface/bridge/port/print")
        .attribute(".proplist", Some(".id,interface,disabled,inactive"))
        .build()
}

/// `/interface/bridge/port/monitor numbers=<ids> once` — one-shot, like the ethernet monitor.
fn bridge_monitor_command(ids: &[String]) -> mikrotik_rs::Command {
    CommandBuilder::new()
        .command("/interface/bridge/port/monitor")
        .attribute("numbers", Some(&ids.join(",")))
        .flag("once")
        .build()
}

/// Enabled bridge ports from `/interface/bridge/port/print` rows: (`.id`, interface).
fn bridge_ports_from_print(rows: &[Attrs]) -> Vec<(String, String)> {
    rows.iter()
        .filter(|r| attr(r, "disabled") != Some("true"))
        .filter_map(|r| {
            Some((
                attr(r, ".id")?.to_string(),
                attr(r, "interface")?.to_string(),
            ))
        })
        .collect()
}

/// Monitor rows → roles. RouterOS answers in `numbers=` order; a row without `interface`
/// falls back to the interface requested at that position.
fn roles_from_monitor(ports: &[(String, String)], rows: &[Attrs]) -> Vec<BridgePortRole> {
    rows.iter()
        .enumerate()
        .filter_map(|(i, r)| {
            let interface = attr(r, "interface")
                .map(str::to_string)
                .or_else(|| ports.get(i).map(|(_, name)| name.clone()))?;
            let role = attr(r, "role")
                .filter(|v| !v.is_empty())
                .map(str::to_string);
            Some(BridgePortRole { interface, role })
        })
        .collect()
}

/// No role although the bridge has active ports: the answer is useless, not "nothing blocked".
/// Inactive ports (link down) have no role, so a bridge with only those is fine.
fn check_roles(print: &[Attrs], monitor: &[Attrs]) -> Result<()> {
    let active = print
        .iter()
        .any(|r| attr(r, "disabled") != Some("true") && attr(r, "inactive") != Some("true"));
    // A link may go down between the two commands.
    let all_went_down = !monitor.is_empty()
        && monitor
            .iter()
            .all(|r| attr(r, "status") == Some("inactive"));
    let any_role = monitor
        .iter()
        .any(|r| attr(r, "role").is_some_and(|v| !v.is_empty()));
    if active && !any_role && !all_went_down {
        return Err(anyhow!("no STP role reported for any active bridge port"));
    }
    Ok(())
}

async fn fetch_rates(
    device: &MikrotikDevice,
    switch_name: &str,
    running: &[String],
) -> Result<HashMap<String, String>> {
    let cmd = monitor_command(running);
    let mut rx = device
        .send_command(cmd)
        .await
        .with_context(|| format!("send /interface/ethernet/monitor to {}", switch_name))?;
    let mut out = HashMap::new();
    for attrs in collect_rows(&mut rx, switch_name, "monitor").await? {
        if let (Some(name), Some(rate)) = (attr(&attrs, "name"), attr(&attrs, "rate")) {
            out.insert(name.to_string(), rate.to_string());
        }
    }
    tracing::debug!(switch = switch_name, requested = running.len(), got = out.len(), rates = ?out, "link rates fetched");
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
        let device = connect_device(&addr, username, password)
            .await
            .with_context(|| format!("connect for identity ({})", addr))?;

        let cmd = CommandBuilder::new()
            .command("/system/identity/print")
            .build();
        let mut rx = device
            .send_command(cmd)
            .await
            .with_context(|| format!("send /system/identity/print to {}", addr))?;

        let rows = collect_rows(&mut rx, &addr, "identity").await?;
        rows.iter()
            .find_map(|r| attr(r, "name").map(str::to_string))
            .ok_or_else(|| anyhow!("/system/identity/print returned no name attribute"))
    }

    async fn poll(
        &self,
        switch_name: &str,
        host: &str,
        port: u16,
        username: &str,
        password: &str,
        sfp_prefix: &str,
    ) -> Result<Polled> {
        let addr = format!("{}:{}", host, port);

        let device = connect_device(&addr, username, password)
            .await
            .with_context(|| format!("connect {} ({})", switch_name, addr))?;

        let cmd = ethernet_print_command();

        let mut rx = device.send_command(cmd).await.with_context(|| {
            format!(
                "send /interface/ethernet/print stats-detail to {}",
                switch_name
            )
        })?;

        let mut out = Vec::new();
        for attrs in collect_rows(&mut rx, switch_name, "ethernet print").await? {
            if let Some(ps) = port_from_print_row(switch_name, &attrs, sfp_prefix) {
                out.push(ps);
            }
        }

        let running: Vec<String> = out
            .iter()
            .filter(|p| p.running)
            .map(|p| p.name.clone())
            .collect();
        let mut rate_error = None;
        if !running.is_empty() {
            // A failed rate fetch must not hide FCS/link data: continue with unknown rates.
            match fetch_rates(&device, switch_name, &running).await {
                Ok(rates) => {
                    let missing = self.newly_missing(switch_name, &running, &rates);
                    if !missing.is_empty() {
                        tracing::warn!(
                            switch = switch_name,
                            requested = running.len(),
                            got = rates.len(),
                            missing = ?missing,
                            "monitor returned no rate for running ports; slow-link check blind for them"
                        );
                    }
                    apply_rates(switch_name, &mut out, rates)
                }
                Err(e) => rate_error = Some(format!("{:#}", e)),
            }
        }
        if !running.is_empty() {
            // MACs identify devices for per-device expected speeds; failure only loses that.
            match fetch_bridge_hosts(&device, switch_name).await {
                Ok(rows) => {
                    let mut by_port = macs_by_port(&rows);
                    for p in out.iter_mut() {
                        p.macs = by_port.remove(&p.name).unwrap_or_default();
                    }
                    tracing::debug!(
                        switch = switch_name,
                        rows = rows.len(),
                        "bridge hosts fetched"
                    );
                    if self
                        .bridge_fail_warned
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .remove(switch_name)
                    {
                        tracing::info!(switch = switch_name, "bridge host fetch recovered");
                    }
                }
                Err(e) => {
                    let first = self
                        .bridge_fail_warned
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .insert(switch_name.to_string());
                    if first {
                        tracing::warn!(switch = switch_name, error = ?e, "bridge host fetch failed; per-device speed rules skipped until it recovers")
                    } else {
                        tracing::debug!(switch = switch_name, error = ?e, "bridge host fetch still failing")
                    }
                }
            }
        }
        Ok(Polled {
            ports: out,
            rate_error,
        })
    }

    async fn bridge_port_roles(
        &self,
        switch_name: &str,
        host: &str,
        port: u16,
        username: &str,
        password: &str,
    ) -> Result<Vec<BridgePortRole>> {
        let addr = format!("{}:{}", host, port);
        let device = connect_device(&addr, username, password)
            .await
            .with_context(|| format!("connect {} ({}) for bridge ports", switch_name, addr))?;
        let mut rx = device
            .send_command(bridge_port_print_command())
            .await
            .with_context(|| format!("send /interface/bridge/port/print to {}", switch_name))?;
        let print = collect_rows(&mut rx, switch_name, "bridge port print").await?;
        let ports = bridge_ports_from_print(&print);
        if ports.is_empty() {
            tracing::debug!(switch = switch_name, "no enabled bridge ports");
            return Ok(vec![]);
        }
        let ids: Vec<String> = ports.iter().map(|(id, _)| id.clone()).collect();
        let mut rx = device
            .send_command(bridge_monitor_command(&ids))
            .await
            .with_context(|| format!("send /interface/bridge/port/monitor to {}", switch_name))?;
        let rows = collect_rows(&mut rx, switch_name, "bridge port monitor").await?;
        check_roles(&print, &rows)?;
        let roles = roles_from_monitor(&ports, &rows);
        tracing::debug!(switch = switch_name, ports = ports.len(), roles = ?roles, "bridge port roles fetched");
        Ok(roles)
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
        assert!(!p.fcs_known, "missing counter must not look like a real 0");
    }

    #[test]
    fn copper_row_with_fcs_is_known() {
        let p = port_from_print_row(
            "sw",
            &row(&[
                ("name", "ether7"),
                ("rx-fcs-error", "1571"),
                ("running", "true"),
            ]),
            "sfp",
        )
        .unwrap();
        assert_eq!(p.fcs_error, 1571);
        assert!(p.fcs_known);
        let p = port_from_print_row(
            "sw",
            &row(&[
                ("name", "ether7"),
                ("rx-fcs-error", "x"),
                ("running", "true"),
            ]),
            "sfp",
        )
        .unwrap();
        assert!(!p.fcs_known);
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

    #[test]
    fn missing_rate_warned_once_until_it_returns() {
        let src = MikrotikSource::new();
        let running = vec!["ether1".to_string(), "ether2".to_string()];
        let only1: HashMap<String, String> = [("ether1".to_string(), "1Gbps".to_string())]
            .into_iter()
            .collect();
        let both: HashMap<String, String> = [
            ("ether1".to_string(), "1Gbps".to_string()),
            ("ether2".to_string(), "1Gbps".to_string()),
        ]
        .into_iter()
        .collect();
        assert_eq!(src.newly_missing("sw", &running, &only1), vec!["ether2"]);
        assert!(src.newly_missing("sw", &running, &only1).is_empty());
        assert!(src.newly_missing("sw", &running, &both).is_empty());
        assert_eq!(src.newly_missing("sw", &running, &only1), vec!["ether2"]);
        // Same port name on another switch is tracked separately.
        assert_eq!(src.newly_missing("sw2", &running, &only1), vec!["ether2"]);
    }

    #[test]
    fn macs_grouped_per_port_excluding_local_and_deduped() {
        let rows = vec![
            row(&[
                ("mac-address", "aa:aa:aa:aa:aa:01"),
                ("on-interface", "ether1"),
                ("local", "false"),
            ]),
            row(&[
                ("mac-address", "AA:AA:AA:AA:AA:01"),
                ("on-interface", "ether1"),
                ("local", "false"),
            ]),
            row(&[
                ("mac-address", "38:32:7A:00:00:01"),
                ("on-interface", "ether1"),
                ("local", "true"),
            ]),
            row(&[
                ("mac-address", "BB:BB:BB:BB:BB:02"),
                ("interface", "sfp1"),
                ("local", "false"),
            ]),
            row(&[
                ("mac-address", "CC:CC:CC:CC:CC:03"),
                ("on-interface", "sfp1"),
            ]),
        ];
        let m = macs_by_port(&rows);
        assert_eq!(m["ether1"], vec!["AA:AA:AA:AA:AA:01"]);
        assert_eq!(m["sfp1"], vec!["BB:BB:BB:BB:BB:02", "CC:CC:CC:CC:CC:03"]);
        assert_eq!(m.len(), 2);
    }

    fn reply(i: usize) -> Event {
        let tag = mikrotik_rs::Tag::from_raw(7);
        let mut attributes = HashMap::new();
        attributes.insert(
            "mac-address".to_string(),
            Some(format!("02:00:00:00:00:{:02X}", i)),
        );
        Event::Reply {
            tag,
            response: mikrotik_rs::ReplyResponse {
                tag,
                attributes,
                attributes_raw: Default::default(),
            },
        }
    }

    // #10: every row up to !done is returned. (The 16-row cut-off itself lived in
    // mikrotik-tokio 0.2; the unbounded receiver type of 0.10 is what rules it out.)
    #[tokio::test]
    async fn collect_rows_returns_every_row_until_done() {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        for i in 0..121 {
            tx.send(reply(i)).unwrap();
        }
        tx.send(Event::Done {
            tag: mikrotik_rs::Tag::from_raw(7),
        })
        .unwrap();
        let rows = collect_rows(&mut rx, "router", "bridge host")
            .await
            .unwrap();
        assert_eq!(rows.len(), 121);
    }

    // #10: a reply stream that ends without !done (library cancelled the command, connection
    // lost) is a truncated answer — it must be an error, never partial rows.
    #[tokio::test]
    async fn collect_rows_errors_when_stream_ends_without_done() {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        for i in 0..16 {
            tx.send(reply(i)).unwrap();
        }
        drop(tx);
        let err = collect_rows(&mut rx, "router", "bridge host")
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("ended without !done"), "{}", err);
        assert!(err.contains("router"), "{}", err);
        assert!(err.contains("16 rows"), "{}", err);
    }

    fn contains(hay: &[u8], needle: &[u8]) -> bool {
        hay.windows(needle.len()).any(|w| w == needle)
    }

    // #10: mikrotik-rs 0.10 drops `attribute(key, None)`; without `=once=` monitor never ends.
    #[test]
    fn monitor_command_is_one_shot() {
        let cmd = monitor_command(&["ether1".to_string(), "sfp-sfpplus1".to_string()]);
        let data = cmd.data();
        assert!(contains(data, b"/interface/ethernet/monitor"));
        assert!(contains(data, b"=numbers=ether1,sfp-sfpplus1"));
        assert!(
            contains(data, b"=once="),
            "{:?}",
            String::from_utf8_lossy(data)
        );
    }

    #[test]
    fn bridge_monitor_command_is_one_shot_with_ids() {
        let cmd = bridge_monitor_command(&["*1".to_string(), "*A".to_string()]);
        let data = cmd.data();
        assert!(contains(data, b"/interface/bridge/port/monitor"));
        assert!(contains(data, b"=numbers=*1,*A"));
        assert!(
            contains(data, b"=once="),
            "{:?}",
            String::from_utf8_lossy(data)
        );
    }

    #[test]
    fn bridge_print_asks_for_id_and_interface() {
        let data = bridge_port_print_command().data().to_vec();
        assert!(contains(&data, b"/interface/bridge/port/print"));
        assert!(contains(&data, b"=.proplist=.id,interface,disabled"));
    }

    #[test]
    fn bridge_print_rows_skip_disabled_and_incomplete() {
        let rows = vec![
            row(&[
                (".id", "*1"),
                ("interface", "sfp-sfpplus1 FOH1 audio"),
                ("disabled", "false"),
            ]),
            row(&[(".id", "*2"), ("interface", "ether2"), ("disabled", "true")]),
            row(&[(".id", "*3")]),
            row(&[(".id", "*4"), ("interface", "ether4")]),
        ];
        assert_eq!(
            bridge_ports_from_print(&rows),
            vec![
                ("*1".to_string(), "sfp-sfpplus1 FOH1 audio".to_string()),
                ("*4".to_string(), "ether4".to_string())
            ]
        );
    }

    #[test]
    fn monitor_rows_give_roles_and_inactive_ports_have_none() {
        let ports = vec![
            ("*1".to_string(), "sfp-sfpplus1 FOH1 audio".to_string()),
            ("*4".to_string(), "ether4".to_string()),
            ("*5".to_string(), "ether5".to_string()),
        ];
        let rows = vec![
            row(&[
                ("interface", "sfp-sfpplus1 FOH1 audio"),
                ("role", "alternate-port"),
            ]),
            row(&[("interface", "ether4"), ("status", "inactive")]),
            row(&[("role", "designated-port")]), // no interface: positional fallback
        ];
        let roles = roles_from_monitor(&ports, &rows);
        assert_eq!(
            roles,
            vec![
                BridgePortRole {
                    interface: "sfp-sfpplus1 FOH1 audio".into(),
                    role: Some("alternate-port".into())
                },
                BridgePortRole {
                    interface: "ether4".into(),
                    role: None
                },
                BridgePortRole {
                    interface: "ether5".into(),
                    role: Some("designated-port".into())
                },
            ]
        );
    }

    #[test]
    fn active_bridge_ports_without_any_role_are_an_error() {
        let active = row(&[("interface", "ether1"), ("inactive", "false")]);
        let inactive = row(&[("interface", "ether2"), ("inactive", "true")]);
        let disabled = row(&[("interface", "ether3"), ("disabled", "true")]);
        let role = row(&[("interface", "ether1"), ("role", "root-port")]);
        let no_role = row(&[("interface", "ether1")]);
        let down = row(&[("interface", "ether1"), ("status", "inactive")]);
        let both = [active.clone(), inactive.clone()];
        assert!(check_roles(&both, &[]).is_err());
        assert!(check_roles(&both, &[no_role]).is_err());
        assert!(check_roles(&both, &[role, down.clone()]).is_ok());
        // Nothing active: nothing to read.
        assert!(check_roles(&[inactive, disabled], &[]).is_ok());
        // The link went down between the two commands.
        assert!(check_roles(&[active], &[down]).is_ok());
    }

    #[test]
    fn ethernet_print_requests_stats_detail() {
        let data = ethernet_print_command().data().to_vec();
        assert!(
            contains(&data, b"=stats-detail="),
            "{:?}",
            String::from_utf8_lossy(&data)
        );
    }

    // #10: a command whose reply never ends must not block the monitor forever.
    #[tokio::test(start_paused = true)]
    async fn collect_rows_times_out_on_a_reply_that_never_ends() {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        tx.send(reply(1)).unwrap();
        let res = tokio::time::timeout(
            std::time::Duration::from_secs(120),
            collect_rows(&mut rx, "sw", "monitor"),
        )
        .await
        .expect("collect_rows must give up on its own before 120 s");
        let err = res.unwrap_err().to_string();
        assert!(err.contains("no !done within"), "{}", err);
        drop(tx);
    }

    // A device that accepts TCP but never answers /login must not stall the monitor.
    #[tokio::test(start_paused = true)]
    async fn connect_times_out_when_login_never_answers() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let _hold = tokio::spawn(async move {
            let (sock, _) = listener.accept().await.unwrap();
            std::future::pending::<()>().await;
            drop(sock);
        });
        let res = tokio::time::timeout(
            std::time::Duration::from_secs(120),
            connect_device(&addr, "u", "p"),
        )
        .await
        .expect("connect_device must give up on its own before 120 s");
        let err = format!("{:#}", res.expect_err("must be an error"));
        assert!(err.contains("no login answer within"), "{}", err);
    }
}
