use crate::monitor::SwitchObservation;
use std::fmt::Write;

/// Build the multi-line Discord text for an `nlsfpmon_started` event.
///
/// Reachable switches listed first with `🟢` and per-port up/down status, then
/// unreachable switches with `⚠️ ... UNREACHABLE` and the captured error.
pub fn build_summary_text(switches: &[SwitchObservation]) -> String {
    let total_switches = switches.len();
    let unreachable: Vec<&SwitchObservation> = switches.iter().filter(|s| !s.reachable).collect();
    let total_unreachable = unreachable.len();
    let total_up: usize = switches
        .iter()
        .filter(|s| s.reachable)
        .flat_map(|s| s.ports.iter())
        .filter(|p| p.running)
        .count();
    let total_down: usize = switches
        .iter()
        .filter(|s| s.reachable)
        .flat_map(|s| s.ports.iter())
        .filter(|p| !p.running)
        .count();

    let mut out = String::with_capacity(1024);
    let _ = writeln!(out, "🚀 nlsfpmon started");
    let _ = writeln!(out);

    let mut bits = vec![format!("{} switches", total_switches)];
    bits.push(format!("{} SFP ports up", total_up));
    if total_down > 0 {
        bits.push(format!("{} down", total_down));
    }
    if total_unreachable > 0 {
        bits.push(format!("{} switch UNREACHABLE", total_unreachable));
    }
    let _ = writeln!(out, "📊 {}", bits.join(" · "));
    let _ = writeln!(out);

    for sw in switches.iter().filter(|s| s.reachable) {
        let _ = writeln!(out, "🟢 {}", sw.display_name);
        if sw.ports.is_empty() {
            let _ = writeln!(out, "   (no SFP ports matched prefix)");
        } else {
            for p in &sw.ports {
                if p.running {
                    let _ = writeln!(out, "   ✅ {} (fcs={})", p.name, p.fcs_error);
                } else {
                    let _ = writeln!(out, "   ❌ {} DOWN", p.name);
                }
            }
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::PortStats;

    fn ps(name: &str, running: bool, fcs: u64) -> PortStats {
        PortStats {
            name: name.into(),
            fcs_error: fcs,
            running,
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
        let text = build_summary_text(&switches);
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
        let text = build_summary_text(&switches);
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
        let text = build_summary_text(&switches);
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
        let text = build_summary_text(&switches);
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
        let text = build_summary_text(&switches);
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
        let text = build_summary_text(&switches);
        assert!(text.contains("4 switches"));
        assert!(text.contains("6 SFP ports up"));
        assert!(text.contains("2 down"));
        assert!(text.contains("2 switch UNREACHABLE"));
    }
}
