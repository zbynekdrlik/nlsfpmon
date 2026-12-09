use crate::config::Config;
use crate::mesh::{MeshCheck, NodeStatus};
use crate::monitor::SwitchObservation;
use crate::speed::{format_mbps, parse_rate_mbps, resolve_expected};
use crate::types::Event;
use crate::webhook::WebhookClient;
use std::fmt::Write;

/// Build the multi-line Discord text for an `nlsfpmon_started` event.
///
/// Reachable switches listed first with `🟢` and per-SFP-port up/down status, then
/// every running port (any type) negotiated below its expected speed (see
/// `speed::resolve_expected`), then
/// unreachable switches with `⚠️ ... UNREACHABLE` and the captured error.
pub fn build_summary_text(
    switches: &[SwitchObservation],
    mesh: Option<&MeshCheck>,
    cfg: &Config,
) -> String {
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
    // (switch, port, device/rule name, rate, expected)
    let slow: Vec<(&str, &str, Option<String>, &str, u64)> = switches
        .iter()
        .filter(|s| s.reachable)
        .flat_map(|s| s.ports.iter().map(move |p| (s, p)))
        .filter(|(_, p)| p.running)
        .filter_map(|(s, p)| {
            let raw = p.rate.as_deref()?;
            let mbps = parse_rate_mbps(raw)?;
            let exp = resolve_expected(cfg, &s.config_name, &p.name, &p.macs);
            (mbps < exp.mbps).then_some((
                s.display_name.as_str(),
                p.name.as_str(),
                exp.name,
                raw,
                exp.mbps,
            ))
        })
        .collect();

    // (switch, port, role)
    let blocked: Vec<(&str, &str, &str)> = switches
        .iter()
        .flat_map(|s| s.bridge_ports.iter().map(move |b| (s, b)))
        .filter_map(|(s, b)| {
            let role = b.role.as_deref()?;
            crate::stp::is_blocked(role).then_some((
                s.display_name.as_str(),
                b.interface.as_str(),
                role,
            ))
        })
        .collect();
    let stp_unknown: Vec<(&str, &str)> = switches
        .iter()
        .filter_map(|s| Some((s.display_name.as_str(), s.bridge_error.as_deref()?)))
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
    if !blocked.is_empty() {
        bits.push(format!("{} blocked ports", blocked.len()));
    }
    match mesh {
        Some(MeshCheck::Unreachable(_)) => bits.push("mesh UNREACHABLE".to_string()),
        Some(MeshCheck::Checked(nodes)) => {
            let faults = nodes.iter().filter(|n| !n.is_ok()).count();
            if faults > 0 {
                bits.push(format!("{} mesh faults", faults));
            }
        }
        None => {}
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
        let _ = writeln!(out, "🐢 Slow links (below expected speed)");
        for (sw, port, name, rate, exp) in &slow {
            let dev = name
                .as_deref()
                .map(|n| format!(" ({})", n))
                .unwrap_or_default();
            let _ = writeln!(
                out,
                "   {} / {}{}: {}, expected {}",
                sw,
                port,
                dev,
                rate,
                format_mbps(*exp)
            );
        }
        let _ = writeln!(out);
    }
    match mesh {
        Some(MeshCheck::Checked(nodes)) if nodes.iter().all(|n| n.is_ok()) => {
            let names: Vec<&str> = nodes.iter().map(|n| n.name.as_str()).collect();
            let _ = writeln!(out, "📡 Mesh OK — {} on cable", names.join(", "));
            let _ = writeln!(out);
        }
        Some(MeshCheck::Checked(nodes)) => {
            let _ = writeln!(out, "📡 Mesh problems");
            for n in nodes {
                match &n.status {
                    NodeStatus::Ok => {
                        let _ = writeln!(out, "   ✅ {}", n.name);
                    }
                    NodeStatus::Fault(o) if o == "missing" => {
                        let _ = writeln!(out, "   ❌ {}: missing", n.name);
                    }
                    NodeStatus::Fault(o) => {
                        let _ =
                            writeln!(out, "   ❌ {}: {} (expected {})", n.name, o, n.expected());
                    }
                }
            }
            let _ = writeln!(out);
        }
        Some(MeshCheck::Unreachable(err)) => {
            let _ = writeln!(out, "⚠️ Mesh UNREACHABLE");
            let _ = writeln!(out, "   {}", err);
            let _ = writeln!(out);
        }
        None => {}
    }
    if !blocked.is_empty() || !stp_unknown.is_empty() {
        let _ = writeln!(out, "⛔ Blocked ports (STP)");
        for (sw, port, role) in &blocked {
            let _ = writeln!(out, "   {} / {}: role {}", sw, port, role);
        }
        for (sw, err) in &stp_unknown {
            let _ = writeln!(out, "   ⚠️ {}: STP roles unknown ({})", sw, err);
        }
        let _ = writeln!(out);
    }
    for (identity, members) in crate::switch_health::duplicate_identities(switches) {
        let _ = writeln!(out, "⚠️ Same switch twice (wrong DNS name?)");
        let _ = writeln!(
            out,
            "   {}",
            crate::switch_health::duplicate_error(&members, &identity)
        );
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
        mesh: Option<&MeshCheck>,
        cfg: &Config,
    ) -> Option<String> {
        if self.sent {
            return None;
        }
        let text = self
            .text
            .get_or_insert_with(|| build_summary_text(switches, mesh, cfg));
        Some(text.clone())
    }

    /// Post the summary if it is built and not delivered yet; a failed post stays pending.
    pub async fn send(&mut self, webhook: &WebhookClient) {
        let Some(text) = self.text.clone().filter(|_| !self.sent) else {
            return;
        };
        let event = Event {
            event: "nlsfpmon_started",
            text: Some(text),
            timestamp: chrono::Utc::now().to_rfc3339(),
            ..Default::default()
        };
        if webhook.post(&event).await.is_ok() {
            self.mark_sent();
            tracing::info!("startup summary posted");
        }
    }

    pub fn mark_sent(&mut self) {
        self.sent = true;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::PortStats;

    fn cfg_yaml(extra: &str) -> Config {
        let yaml = format!(
            "webhook_url: \"https://example.com/wh\"\n{}switches:\n  - {{ name: router, host: 10.0.0.1, username: a, password: b }}\n  - {{ name: stage, host: 10.0.0.2, username: a, password: b }}\n",
            extra
        );
        let mut f = tempfile::NamedTempFile::new().unwrap();
        std::io::Write::write_all(&mut f, yaml.as_bytes()).unwrap();
        Config::load(f.path()).unwrap()
    }

    fn cfg() -> Config {
        cfg_yaml("")
    }

    fn ps(name: &str, running: bool, fcs: u64) -> PortStats {
        PortStats {
            name: name.into(),
            fcs_error: fcs,
            fcs_known: true,
            running,
            sfp: true,
            rate: None,
            macs: Vec::new(),
        }
    }

    fn copper(name: &str, running: bool, rate: Option<&str>) -> PortStats {
        PortStats {
            name: name.into(),
            fcs_error: 0,
            fcs_known: true,
            running,
            sfp: false,
            rate: rate.map(String::from),
            macs: Vec::new(),
        }
    }

    fn obs(
        display: &str,
        reachable: bool,
        error: Option<&str>,
        ports: Vec<PortStats>,
    ) -> SwitchObservation {
        SwitchObservation {
            config_name: display.into(),
            display_name: display.into(),
            identity: None,
            reachable,
            error: error.map(String::from),
            ports,
            bridge_ports: vec![],
            bridge_error: None,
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
        let text = build_summary_text(&switches, None, &cfg());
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
        let text = build_summary_text(&switches, None, &cfg());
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
        let text = build_summary_text(&switches, None, &cfg());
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
        let text = build_summary_text(&switches, None, &cfg());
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
        let text = build_summary_text(&switches, None, &cfg());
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
        let text = build_summary_text(&switches, None, &cfg());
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
        let text = build_summary_text(&switches, None, &cfg());
        assert!(text.contains("1 SFP ports up"), "{}", text);
        assert!(!text.contains(" down"), "{}", text);
        assert!(text.contains("2 slow links"), "{}", text);
        assert!(
            text.contains("🐢 Slow links (below expected speed)"),
            "{}",
            text
        );
        assert!(
            text.contains("router / ether1: 100Mbps, expected 1Gbps"),
            "{}",
            text
        );
        assert!(
            text.contains("stage / ether5: 10Mbps, expected 1Gbps"),
            "{}",
            text
        );
        assert!(!text.contains("ether2"), "{}", text);
        assert!(!text.contains("ether3"), "{}", text);
        // copper ports are not listed as SFP ports
        assert!(text.contains("(no SFP ports matched prefix)"), "{}", text);
    }

    #[test]
    fn summary_lists_blocked_ports_only_when_present() {
        let mut router = obs("router", true, None, vec![]);
        router.bridge_ports = vec![
            crate::types::BridgePortRole {
                interface: "sfp-sfpplus1 FOH1 audio".into(),
                role: Some("alternate-port".into()),
            },
            crate::types::BridgePortRole {
                interface: "ether2".into(),
                role: Some("designated-port".into()),
            },
            crate::types::BridgePortRole {
                interface: "ether3".into(),
                role: None,
            },
        ];
        let mut stage = obs("stage", true, None, vec![]);
        stage.bridge_error = Some("bridge monitor trap".into());
        let text = build_summary_text(&[router.clone(), stage], None, &cfg());
        assert!(text.contains("1 blocked ports"), "{}", text);
        assert!(text.contains("⛔ Blocked ports (STP)"), "{}", text);
        assert!(
            text.contains("router / sfp-sfpplus1 FOH1 audio: role alternate-port"),
            "{}",
            text
        );
        assert!(!text.contains("ether2"), "{}", text);
        assert!(
            text.contains("⚠️ stage: STP roles unknown (bridge monitor trap)"),
            "{}",
            text
        );

        router.bridge_ports.remove(0);
        let text = build_summary_text(&[router], None, &cfg());
        assert!(!text.contains("⛔"), "{}", text);
        assert!(!text.contains("blocked"), "{}", text);
    }

    fn mesh_result(name: &str, status: NodeStatus) -> crate::mesh::NodeResult {
        crate::mesh::NodeResult {
            name: name.into(),
            role: "wired",
            meshtype: Some("wired".into()),
            backhaul: Some("wlan0".into()),
            state: Some("connected".into()),
            status,
        }
    }

    #[test]
    fn summary_mesh_ok_is_one_line() {
        let sw = vec![obs("router", true, None, vec![])];
        let mesh = MeshCheck::Checked(vec![
            mesh_result("FOH1", NodeStatus::Ok),
            mesh_result("STAGE", NodeStatus::Ok),
        ]);
        let text = build_summary_text(&sw, Some(&mesh), &cfg());
        assert!(
            text.contains("📡 Mesh OK — FOH1, STAGE on cable"),
            "{}",
            text
        );
        assert!(!text.contains("mesh faults"), "{}", text);
        assert!(!text.contains("problems"), "{}", text);
        // Mesh not configured: no mesh line at all.
        assert!(!build_summary_text(&sw, None, &cfg()).contains("Mesh"));
    }

    #[test]
    fn summary_mesh_faults_and_unreachable_listed() {
        let sw = vec![obs("router", true, None, vec![])];
        let mesh = MeshCheck::Checked(vec![
            mesh_result("FOH1", NodeStatus::Ok),
            mesh_result("STAGE", NodeStatus::Fault("backhaul wlan0".into())),
            mesh_result("FOH2", NodeStatus::Fault("missing".into())),
        ]);
        let text = build_summary_text(&sw, Some(&mesh), &cfg());
        assert!(text.contains("2 mesh faults"), "{}", text);
        assert!(text.contains("📡 Mesh problems"), "{}", text);
        assert!(
            text.contains("❌ STAGE: backhaul wlan0 (expected eth)"),
            "{}",
            text
        );
        assert!(text.contains("❌ FOH2: missing"), "{}", text);
        assert!(text.contains("✅ FOH1"), "{}", text);

        let down = MeshCheck::Unreachable("login rejected".into());
        let text = build_summary_text(&sw, Some(&down), &cfg());
        assert!(text.contains("mesh UNREACHABLE"), "{}", text);
        assert!(
            text.contains("⚠️ Mesh UNREACHABLE\n   login rejected"),
            "{}",
            text
        );
    }

    #[test]
    fn summary_without_slow_links_has_no_slow_section() {
        let switches = vec![obs(
            "a",
            true,
            None,
            vec![copper("ether1", true, Some("1Gbps"))],
        )];
        let text = build_summary_text(&switches, None, &cfg());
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
        let t0 = s
            .pending(&cycle0, None, &cfg())
            .expect("text on first cycle");
        assert!(t0.contains("router / ether1: 100Mbps"), "{}", t0);
        // Post failed (5xx): retry must resend the cycle-0 text, not a rebuilt one.
        let t1 = s.pending(&cycle1, None, &cfg()).expect("still pending");
        assert_eq!(t0, t1);
        s.mark_sent();
        assert!(s.pending(&cycle1, None, &cfg()).is_none());
    }

    #[tokio::test]
    async fn refused_startup_summary_is_sent_again_until_delivered() {
        use wiremock::{matchers::method, Mock, MockServer, ResponseTemplate};
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(404))
            .up_to_n_times(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200))
            .mount(&server)
            .await;
        let webhook = crate::webhook::WebhookClient::new(server.uri()).unwrap();
        let mut s = StartupSummary::new();
        s.send(&webhook).await; // nothing built yet: no post
        s.pending(
            &[obs("stage", false, Some("connect timeout"), vec![])],
            None,
            &cfg(),
        );
        for _ in 0..4 {
            s.send(&webhook).await;
        }
        let got = server.received_requests().await.unwrap();
        assert_eq!(got.len(), 2, "refused once, delivered once, then silent");
        assert_eq!(got[0].url, got[1].url);
        let v: serde_json::Value = serde_json::from_slice(&got[1].body).unwrap();
        assert_eq!(v["event"], "nlsfpmon_started");
        assert!(v["text"].as_str().unwrap().contains("stage UNREACHABLE"));
    }

    #[test]
    fn summary_lists_two_switches_answering_as_the_same_device() {
        let mut a = obs("foh1", true, None, vec![]);
        let mut b = obs("foh1", true, None, vec![]);
        a.config_name = "foh1_audio".into();
        b.config_name = "stage_av".into();
        a.identity = Some("foh1".into());
        b.identity = Some("foh1".into());
        let text = build_summary_text(&[a.clone(), b], None, &cfg());
        assert!(
            text.contains("foh1_audio, stage_av all answer as \"foh1\""),
            "{}",
            text
        );
        assert!(!build_summary_text(&[a], None, &cfg()).contains("all answer as"));
    }

    #[test]
    fn summary_uses_device_and_port_expectations() {
        let cfg = cfg_yaml(
            "expected_speeds:\n  devices:\n    \"AA:AA:AA:AA:AA:01\": { mbps: 100, name: dante100 }\n    \"AA:AA:AA:AA:AA:02\": { mbps: 2500, name: stream }\n  ports:\n    - { switch: router, port: sfp-sfpplus1, mbps: 10000, name: trunk }\n",
        );
        let with_mac = |name: &str, rate: &str, mac: &str| {
            let mut p = copper(name, true, Some(rate));
            p.macs = vec![mac.to_string()];
            p
        };
        let mut trunk = ps("sfp-sfpplus1", true, 0);
        trunk.rate = Some("1Gbps".into());
        trunk.macs = vec!["01:01:01:01:01:01".into(), "02:02:02:02:02:02".into()];
        let switches = vec![obs(
            "router",
            true,
            None,
            vec![
                with_mac("ether2", "100Mbps", "AA:AA:AA:AA:AA:01"), // allowed 100M
                with_mac("ether3", "1Gbps", "AA:AA:AA:AA:AA:02"),   // 2.5G device at 1G
                trunk,                                              // 10G trunk at 1G
            ],
        )];
        let text = build_summary_text(&switches, None, &cfg);
        assert!(text.contains("2 slow links"), "{}", text);
        assert!(!text.contains("ether2"), "{}", text);
        assert!(
            text.contains("router / ether3 (stream): 1Gbps, expected 2.5Gbps"),
            "{}",
            text
        );
        assert!(
            text.contains("router / sfp-sfpplus1 (trunk): 1Gbps, expected 10Gbps"),
            "{}",
            text
        );
    }
}
