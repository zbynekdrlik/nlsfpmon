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

/// Discord text for a `port_speed_low` event.
pub fn alert_text(switch: &str, port: &str, rate: &str, min_mbps: u64) -> String {
    format!(
        "🐢 Slow link (< {}) — {} / {}: {}",
        format_mbps(min_mbps),
        switch,
        port,
        rate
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
    fn alert_text_names_switch_port_rate() {
        assert_eq!(
            alert_text("router", "ether1", "100Mbps", 1000),
            "🐢 Slow link (< 1Gbps) — router / ether1: 100Mbps"
        );
    }
}
