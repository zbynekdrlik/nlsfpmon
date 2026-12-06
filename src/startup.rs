use crate::monitor::SwitchObservation;
use crate::speed::{format_mbps, parse_rate_mbps};
use std::fmt::Write;

/// Build the multi-line Discord text for an `nlsfpmon_started` event.
///
/// Reachable switches listed first with `🟢` and per-SFP-port up/down status, then
/// every running port (any type) negotiated below `min_link_speed_mbps`, then
/// unreachable switches with `⚠️ ... UNREACHABLE` and the captured error.
pub fn build_summary_text(switches: &[SwitchObservation], min_link_speed_mbps: u64) -> String {
    let total_switches = switches.len();
    let unreachable: Vec<&SwitchObservation> = switches.iter().filter(|s| !s.reachable).collect();
    let total_unreachable = unreachable.len();
    let total_up: usize = switches
        .iter()
        .filter(|s| s.reachable)
        .flat_map(|s| s.ports.iter())
        .filter(|p| p.sfp && p.running)
        .count();
    let total_down: usize = switches
        .iter()
        .filter(|s| s.reachable)
        .flat_map(|s| s.ports.iter())
        .filter(|p| p.sfp && !p.running)
        .count();
    let slow: Vec<(&str, &str, &str)> = switches
        .iter()
        .filter(|s| s.reachable)
        .flat_map(|s| s.ports.iter().map(move |p| (s, p)))
        .filter(|(_, p)| p.running)
        .filter_map(|(s, p)| {
            let raw = p.rate.as_deref()?;
            let mbps = parse_rate_mbps(raw)?;
            (mbps < min_link_speed_mbps).then_some((s.display_name.as_str(), p.name.as_str(), raw))
        })
        .collect();

    let mut out = String::with_capacity(1024);
    let _ = writeln!(out, "🚀 nlsfpmon started");
    let _ = writeln!(out);

    let mut bits = vec![format!("{} switches", total_switches)];
    bits.push(format!("{} SFP ports up", total_up));
    if total_down > 0 {
        bits.push(format!("{} down", total_down));
    }
    if !slow.is_empty() {
        bits.push(format!("{} slow links", slow.len()));
    }
    if total_unreachable > 0 {
        bits.push(format!("{} switch UNREACHABLE", total_unreachable));
    }
    let _ = writeln!(out, "📊 {}", bits.join(" · "));
    let _ = writeln!(out);

    for sw in switches.iter().filter(|s| s.reachable) {
        let _ = writeln!(out, "🟢 {}", sw.display_name);
        let sfp_ports: Vec<_> = sw.ports.iter().filter(|p| p.sfp).collect();
        if sfp_ports.is_empty() {
            let _ = writeln!(out, "   (no SFP ports matched prefix)");
        } else {
            for p in sfp_ports {
                if p.running {
                    let _ = writeln!(out, "   ✅ {} (fcs={})", p.name, p.fcs_error);
                } else {
                    let _ = writeln!(out, "   ❌ {} DOWN", p.name);
                }
            }
        }
        let _ = writeln!(out);
    }
    if !slow.is_empty() {
        let _ = writeln!(
            out,
            "🐢 Slow links (< {})",
            format_mbps(min_link_speed_mbps)
        );
        for (sw, port, rate) in &slow {
            let _ = writeln!(out, "   {} / {}: {}", sw, port, rate);
        }
        let _ = writeln!(out);
    }
    for sw in unreachable {
        let _ = writeln!(out, "⚠️ {} UNREACHABLE", sw.display_name);
        if let Some(e) = &sw.error {
            let _ = writeln!(out, "   {}", e);
        }
        let _ = writeln!(out);
    }

    out.trim_end().to_string()
}

/// The `nlsfpmon_started` message, built ONCE from the first cycle (the cycle whose slow
/// ports are baselined) and resent unchanged if posting fails, so a retry never drops a
/// baselined port or lists a port that already got its own alert.
#[derive(Debug, Default)]
pub struct StartupSummary {
    text: Option<String>,
    sent: bool,
}

impl StartupSummary {
    pub fn new() -> Self {
        Self::default()
    }

    /// Text to post after this cycle, or `None` once sent.
    pub fn pending(
        &mut self,
        switches: &[SwitchObservation],
        min_link_speed_mbps: u64,
    ) -> Option<String> {
        if self.sent {
            return None;
        }
        let text = self
            .text
            .get_or_insert_with(|| build_summary_text(switches, min_link_speed_mbps));
        Some(text.clone())
    }

    pub fn mark_sent(&mut self) {
        self.sent = true;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::PortStats;

    fn ps(name: &str, running: bool, fcs: u64) -> PortStats {
        PortStats {
            name: name.into(),
            fcs_error: fcs,
            running,
            sfp: true,
            rate: None,
        }
    }

    fn copper(name: &str, running: bool, rate: Option<&str>) -> PortStats {
        PortStats {
            name: name.into(),
            fcs_error: 0,
            running,
            sfp: false,
            rate: rate.map(String::from),
        }
    }

    fn obs(
        display: &str,
        reachable: bool,
        error: Option<&str>,
        ports: Vec<PortStats>,
    ) -> SwitchObservation {
        SwitchObservation {
            display_name: display.into(),
            reachable,
            error: error.map(String::from),
            ports,
        }
    }

    #[test]
    fn summary_all_up() {
        let switches = vec![
            obs(
                "foh1",
                true,
                None,
                vec![ps("sfp1", true, 0), ps("sfp2", true, 0)],
            ),
            obs(
                "stage",
                true,
                None,
                vec![ps("sfp1", true, 0), ps("sfp2", true, 0)],
            ),
        ];
        let text = build_summary_text(&switches, 1000);
        assert!(text.starts_with("🚀 nlsfpmon started"));
        assert!(text.contains("2 switches"));
        assert!(text.contains("4 SFP ports up"));
        assert!(!text.contains(" down"));
        assert!(!text.contains("UNREACHABLE"));
        assert!(text.contains("🟢 foh1"));
        assert!(text.contains("🟢 stage"));
        assert!(text.contains("✅ sfp1 (fcs=0)"));
    }

    #[test]
    fn summary_some_down() {
        let switches = vec![obs(
            "foh1",
            true,
            None,
            vec![ps("sfp1", true, 0), ps("sfp2", false, 0)],
        )];
        let text = build_summary_text(&switches, 1000);
        assert!(text.contains("1 SFP ports up · 1 down"));
        assert!(text.contains("✅ sfp1 (fcs=0)"));
        assert!(text.contains("❌ sfp2 DOWN"));
    }

    #[test]
    fn summary_some_unreachable() {
        let switches = vec![
            obs("foh1", true, None, vec![ps("sfp1", true, 0)]),
            obs("stage", false, Some("connect timeout"), vec![]),
        ];
        let text = build_summary_text(&switches, 1000);
        assert!(text.contains("2 switches"));
        assert!(text.contains("1 SFP ports up"));
        assert!(text.contains("1 switch UNREACHABLE"));
        assert!(text.contains("🟢 foh1"));
        assert!(text.contains("⚠️ stage UNREACHABLE"));
        assert!(text.contains("connect timeout"));
        let foh1_pos = text.find("🟢 foh1").unwrap();
        let stage_pos = text.find("⚠️ stage").unwrap();
        assert!(foh1_pos < stage_pos);
    }

    #[test]
    fn summary_all_unreachable() {
        let switches = vec![
            obs("foh1", false, Some("connect timeout"), vec![]),
            obs("stage", false, Some("auth failed"), vec![]),
        ];
        let text = build_summary_text(&switches, 1000);
        assert!(text.contains("0 SFP ports up"));
        assert!(text.contains("2 switch UNREACHABLE"));
        assert!(text.contains("⚠️ foh1 UNREACHABLE"));
        assert!(text.contains("⚠️ stage UNREACHABLE"));
        assert!(text.contains("connect timeout"));
        assert!(text.contains("auth failed"));
    }

    #[test]
    fn summary_reachable_no_ports() {
        let switches = vec![obs("foh1", true, None, vec![])];
        let text = build_summary_text(&switches, 1000);
        assert!(text.contains("🟢 foh1"));
        assert!(text.contains("(no SFP ports matched prefix)"));
        assert!(text.contains("0 SFP ports up"));
    }

    #[test]
    fn summary_total_count_correct() {
        let switches = vec![
            obs(
                "a",
                true,
                None,
                vec![
                    ps("p1", true, 0),
                    ps("p2", true, 0),
                    ps("p3", true, 0),
                    ps("p4", false, 0),
                ],
            ),
            obs(
                "b",
                true,
                None,
                vec![
                    ps("p1", true, 0),
                    ps("p2", true, 0),
                    ps("p3", true, 0),
                    ps("p4", false, 0),
                ],
            ),
            obs("c", false, Some("err"), vec![]),
            obs("d", false, Some("err"), vec![]),
        ];
        let text = build_summary_text(&switches, 1000);
        assert!(text.contains("4 switches"));
        assert!(text.contains("6 SFP ports up"));
        assert!(text.contains("2 down"));
        assert!(text.contains("2 switch UNREACHABLE"));
    }

    #[test]
    fn summary_lists_slow_links_and_ignores_copper_in_sfp_counts() {
        let mut sfp_fast = ps("sfp-sfpplus1", true, 0);
        sfp_fast.rate = Some("10Gbps".into());
        let switches = vec![
            obs(
                "router",
                true,
                None,
                vec![
                    copper("ether1", true, Some("100Mbps")),
                    copper("ether2", true, Some("1Gbps")),
                    copper("ether3", false, None),
                    sfp_fast,
                ],
            ),
            obs(
                "stage",
                true,
                None,
                vec![copper("ether5", true, Some("10Mbps"))],
            ),
        ];
        let text = build_summary_text(&switches, 1000);
        assert!(text.contains("1 SFP ports up"), "{}", text);
        assert!(!text.contains(" down"), "{}", text);
        assert!(text.contains("2 slow links"), "{}", text);
        assert!(text.contains("🐢 Slow links (< 1Gbps)"), "{}", text);
        assert!(text.contains("router / ether1: 100Mbps"), "{}", text);
        assert!(text.contains("stage / ether5: 10Mbps"), "{}", text);
        assert!(!text.contains("ether2"), "{}", text);
        assert!(!text.contains("ether3"), "{}", text);
        // copper ports are not listed as SFP ports
        assert!(text.contains("(no SFP ports matched prefix)"), "{}", text);
    }

    #[test]
    fn summary_without_slow_links_has_no_slow_section() {
        let switches = vec![obs(
            "a",
            true,
            None,
            vec![copper("ether1", true, Some("1Gbps"))],
        )];
        let text = build_summary_text(&switches, 1000);
        assert!(!text.contains("slow"), "{}", text);
        assert!(!text.contains("🐢"), "{}", text);
    }

    #[test]
    fn startup_summary_text_frozen_from_first_cycle_until_sent() {
        let mut first_sw = copper("ether1", true, Some("100Mbps"));
        first_sw.name = "ether1".into();
        let cycle0 = vec![obs("router", true, None, vec![first_sw])];
        // Later cycle: rate unknown, different port slow.
        let cycle1 = vec![obs(
            "router",
            true,
            None,
            vec![
                copper("ether1", true, None),
                copper("ether2", true, Some("10Mbps")),
            ],
        )];
        let mut s = StartupSummary::new();
        let t0 = s.pending(&cycle0, 1000).expect("text on first cycle");
        assert!(t0.contains("router / ether1: 100Mbps"), "{}", t0);
        // Post failed (5xx): retry must resend the cycle-0 text, not a rebuilt one.
        let t1 = s.pending(&cycle1, 1000).expect("still pending");
        assert_eq!(t0, t1);
        s.mark_sent();
        assert!(s.pending(&cycle1, 1000).is_none());
    }
}
