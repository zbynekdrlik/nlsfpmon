//! Link-speed handling: parse RouterOS `rate` strings and decide when a port
//! has come up below the configured minimum speed.

/// Parse a RouterOS `/interface/ethernet/monitor` `rate` value (e.g. `10Mbps`,
/// `100Mbps`, `1Gbps`, `2.5Gbps`, `10Gbps`) into Mbit/s.
/// Returns `None` for anything unrecognised.
pub fn parse_rate_mbps(raw: &str) -> Option<u64> {
    let s = raw.trim();
    let (num, mult) = match s.strip_suffix("Gbps") {
        Some(n) => (n, 1000.0),
        None => (s.strip_suffix("Mbps")?, 1.0),
    };
    let v: f64 = num.trim().parse().ok()?;
    if !v.is_finite() || v <= 0.0 {
        return None;
    }
    Some((v * mult).round() as u64)
}

/// Human form of a Mbit/s value: `1000` → `1Gbps`, `2500` → `2.5Gbps`, `100` → `100Mbps`.
pub fn format_mbps(mbps: u64) -> String {
    if mbps >= 1000 {
        format!("{}Gbps", mbps as f64 / 1000.0)
    } else {
        format!("{}Mbps", mbps)
    }
}

/// Outcome of one speed observation for one port.
#[derive(Debug, PartialEq, Eq)]
pub struct SpeedDecision {
    /// Fire a `port_speed_low` alert this cycle.
    pub fire: bool,
    /// New value of the per-port `speed_low` state to commit.
    pub next_low: Option<bool>,
}

/// Pure decision for the slow-link alert.
///
/// * `prev_low` — `None` = never observed (first cycle after start), `Some(true)` =
///   already known slow (alert already sent or baselined), `Some(false)` = down or fast.
/// * First observation of a slow port is a baseline (no alert; the startup summary lists it).
/// * A port that goes down or runs at/above the threshold re-arms the alert.
/// * A running port with an unknown rate keeps its previous state.
pub fn decide_speed(
    prev_low: Option<bool>,
    running: bool,
    rate_mbps: Option<u64>,
    min_mbps: u64,
) -> SpeedDecision {
    if !running {
        return SpeedDecision {
            fire: false,
            next_low: Some(false),
        };
    }
    let Some(rate) = rate_mbps else {
        return SpeedDecision {
            fire: false,
            next_low: prev_low,
        };
    };
    if rate >= min_mbps {
        return SpeedDecision {
            fire: false,
            next_low: Some(false),
        };
    }
    SpeedDecision {
        fire: prev_low == Some(false),
        next_low: Some(true),
    }
}

/// The speed a port is expected to run at, and where that expectation came from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Expectation {
    pub mbps: u64,
    /// Device name (MAC rule) or port-rule name; `None` for the global default.
    pub name: Option<String>,
    pub source: ExpectationSource,
    /// The device MAC for a device rule.
    pub mac: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExpectationSource {
    Device,
    Port,
    Default,
}

/// Resolve the expected speed of `port` on switch `switch` (config name):
/// 1. a device rule, when exactly one non-local MAC is learned on the port and it is listed;
/// 2. a port rule for (switch, port);
/// 3. `min_link_speed_mbps`.
pub fn resolve_expected(
    cfg: &crate::config::Config,
    switch: &str,
    port: &str,
    macs: &[String],
) -> Expectation {
    if let [mac] = macs {
        if let Some(d) = cfg.expected_speeds.devices.get(mac) {
            return Expectation {
                mbps: d.mbps,
                name: Some(d.name.clone()),
                source: ExpectationSource::Device,
                mac: Some(mac.clone()),
            };
        }
    }
    if let Some(p) = cfg
        .expected_speeds
        .ports
        .iter()
        .find(|p| p.switch == switch && p.port == port)
    {
        return Expectation {
            mbps: p.mbps,
            name: p.name.clone(),
            source: ExpectationSource::Port,
            mac: None,
        };
    }
    Expectation {
        mbps: cfg.min_link_speed_mbps,
        name: None,
        source: ExpectationSource::Default,
        mac: None,
    }
}

/// Discord text for a `port_speed_low` event.
pub fn alert_text(
    switch: &str,
    port: &str,
    device: Option<&str>,
    rate: &str,
    expected_mbps: u64,
) -> String {
    let dev = device.map(|d| format!(" ({})", d)).unwrap_or_default();
    format!(
        "🐢 Slow link — {} / {}{}: {}, expected {}",
        switch,
        port,
        dev,
        rate,
        format_mbps(expected_mbps)
    )
}

/// Discord text for a `port_speed_ok` event: a slow link runs at its expected speed again.
pub fn ok_text(
    switch: &str,
    port: &str,
    device: Option<&str>,
    rate: &str,
    expected_mbps: u64,
) -> String {
    let dev = device.map(|d| format!(" ({})", d)).unwrap_or_default();
    format!(
        "✅ Link speed OK again — {} / {}{}: {}, expected {}",
        switch,
        port,
        dev,
        rate,
        format_mbps(expected_mbps)
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_common_rates() {
        assert_eq!(parse_rate_mbps("10Mbps"), Some(10));
        assert_eq!(parse_rate_mbps("100Mbps"), Some(100));
        assert_eq!(parse_rate_mbps("1Gbps"), Some(1000));
        assert_eq!(parse_rate_mbps("2.5Gbps"), Some(2500));
        assert_eq!(parse_rate_mbps("5Gbps"), Some(5000));
        assert_eq!(parse_rate_mbps("10Gbps"), Some(10000));
        assert_eq!(parse_rate_mbps(" 25Gbps "), Some(25000));
    }

    #[test]
    fn rejects_garbage_rates() {
        assert_eq!(parse_rate_mbps(""), None);
        assert_eq!(parse_rate_mbps("fast"), None);
        assert_eq!(parse_rate_mbps("100"), None);
        assert_eq!(parse_rate_mbps("xGbps"), None);
        assert_eq!(parse_rate_mbps("0Mbps"), None);
        assert_eq!(parse_rate_mbps("-1Gbps"), None);
    }

    #[test]
    fn formats_mbps() {
        assert_eq!(format_mbps(10), "10Mbps");
        assert_eq!(format_mbps(100), "100Mbps");
        assert_eq!(format_mbps(1000), "1Gbps");
        assert_eq!(format_mbps(2500), "2.5Gbps");
        assert_eq!(format_mbps(10000), "10Gbps");
    }

    fn d(fire: bool, next_low: Option<bool>) -> SpeedDecision {
        SpeedDecision { fire, next_low }
    }

    #[test]
    fn first_observation_slow_is_baseline() {
        assert_eq!(
            decide_speed(None, true, Some(100), 1000),
            d(false, Some(true))
        );
    }

    #[test]
    fn first_observation_fast_is_not_low() {
        assert_eq!(
            decide_speed(None, true, Some(1000), 1000),
            d(false, Some(false))
        );
    }

    #[test]
    fn exactly_threshold_is_not_slow() {
        assert_eq!(
            decide_speed(Some(false), true, Some(1000), 1000),
            d(false, Some(false))
        );
    }

    #[test]
    fn down_then_slow_link_up_fires() {
        assert_eq!(
            decide_speed(Some(false), true, Some(100), 1000),
            d(true, Some(true))
        );
    }

    #[test]
    fn already_slow_does_not_fire_again() {
        assert_eq!(
            decide_speed(Some(true), true, Some(100), 1000),
            d(false, Some(true))
        );
    }

    #[test]
    fn port_down_rearms() {
        assert_eq!(
            decide_speed(Some(true), false, None, 1000),
            d(false, Some(false))
        );
        assert_eq!(decide_speed(None, false, None, 1000), d(false, Some(false)));
    }

    #[test]
    fn unknown_rate_keeps_state() {
        assert_eq!(
            decide_speed(Some(true), true, None, 1000),
            d(false, Some(true))
        );
        assert_eq!(
            decide_speed(Some(false), true, None, 1000),
            d(false, Some(false))
        );
        assert_eq!(decide_speed(None, true, None, 1000), d(false, None));
    }

    #[test]
    fn alert_text_names_switch_port_rate_and_expectation() {
        assert_eq!(
            alert_text("router", "ether1", None, "100Mbps", 1000),
            "🐢 Slow link — router / ether1: 100Mbps, expected 1Gbps"
        );
        assert_eq!(
            alert_text("foh2", "ether1", Some("stream-snv"), "1Gbps", 2500),
            "🐢 Slow link — foh2 / ether1 (stream-snv): 1Gbps, expected 2.5Gbps"
        );
    }

    fn cfg_with_rules() -> crate::config::Config {
        let yaml = r#"
webhook_url: "https://example.com/wh"
expected_speeds:
  devices:
    "AA:AA:AA:AA:AA:01": { mbps: 2500, name: pc25 }
    "AA:AA:AA:AA:AA:02": { mbps: 100, name: dante100 }
  ports:
    - { switch: sw1, port: sfp1, mbps: 10000, name: trunk }
    - { switch: sw1, port: ether9, mbps: 100 }
switches:
  - { name: sw1, host: 10.0.0.1, username: a, password: b }
  - { name: sw2, host: 10.0.0.2, username: a, password: b }
"#;
        let mut f = tempfile::NamedTempFile::new().unwrap();
        std::io::Write::write_all(&mut f, yaml.as_bytes()).unwrap();
        crate::config::Config::load(f.path()).unwrap()
    }

    fn macs(m: &[&str]) -> Vec<String> {
        m.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn device_rule_follows_single_mac_on_any_port() {
        let cfg = cfg_with_rules();
        let e = resolve_expected(&cfg, "sw2", "ether4", &macs(&["AA:AA:AA:AA:AA:01"]));
        assert_eq!(e.mbps, 2500);
        assert_eq!(e.name.as_deref(), Some("pc25"));
        assert_eq!(e.source, ExpectationSource::Device);
    }

    #[test]
    fn device_rule_beats_port_rule() {
        let cfg = cfg_with_rules();
        let e = resolve_expected(&cfg, "sw1", "ether9", &macs(&["AA:AA:AA:AA:AA:01"]));
        assert_eq!(e.mbps, 2500);
    }

    #[test]
    fn multiple_macs_ignore_device_rule_and_use_port_rule() {
        let cfg = cfg_with_rules();
        let e = resolve_expected(
            &cfg,
            "sw1",
            "sfp1",
            &macs(&["AA:AA:AA:AA:AA:01", "BB:BB:BB:BB:BB:BB"]),
        );
        assert_eq!(e.mbps, 10000);
        assert_eq!(e.name.as_deref(), Some("trunk"));
        assert_eq!(e.source, ExpectationSource::Port);
    }

    #[test]
    fn port_rule_is_per_switch() {
        let cfg = cfg_with_rules();
        let e = resolve_expected(&cfg, "sw2", "sfp1", &[]);
        assert_eq!(e.mbps, 1000);
        assert_eq!(e.source, ExpectationSource::Default);
        assert_eq!(e.name, None);
    }

    #[test]
    fn unknown_single_mac_falls_back_to_port_then_default() {
        let cfg = cfg_with_rules();
        let e = resolve_expected(&cfg, "sw1", "ether9", &macs(&["CC:CC:CC:CC:CC:CC"]));
        assert_eq!(e.mbps, 100);
        assert_eq!(e.name, None);
        assert_eq!(e.source, ExpectationSource::Port);
        let e = resolve_expected(&cfg, "sw1", "ether3", &macs(&["CC:CC:CC:CC:CC:CC"]));
        assert_eq!(e.mbps, 1000);
    }
}
