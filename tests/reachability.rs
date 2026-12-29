//! Nobody may be left believing a switch is watched when it is not (#19).

use async_trait::async_trait;
use nlsfpmon::config::{Config, SwitchConfig};
use nlsfpmon::monitor::{run_cycle, State};
use nlsfpmon::types::{BridgePortRole, Clock, Polled, PortStats, PortStatsSource};
use nlsfpmon::webhook::WebhookClient;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use wiremock::matchers::method;
use wiremock::{Mock, MockServer, Request, ResponseTemplate};

#[derive(Clone)]
struct Dev {
    identity: Option<String>,
    ports: Vec<PortStats>,
    role: &'static str,
    up: bool,
    stp_ok: bool,
    rates_ok: bool,
}

/// Devices by host name, changed by the test between cycles.
struct Net(Mutex<HashMap<String, Dev>>);

impl Net {
    fn dev(&self, host: &str) -> Dev {
        self.0.lock().unwrap()[host].clone()
    }
}

#[async_trait]
impl PortStatsSource for Net {
    async fn fetch_identity(&self, host: &str, _: u16, _: &str, _: &str) -> anyhow::Result<String> {
        let d = self.dev(host);
        d.identity
            .filter(|_| d.up)
            .ok_or_else(|| anyhow::anyhow!("identity timeout"))
    }

    async fn poll(
        &self,
        _: &str,
        host: &str,
        _: u16,
        _: &str,
        password: &str,
        _: &str,
    ) -> anyhow::Result<Polled> {
        let d = self.dev(host);
        if !d.up {
            anyhow::bail!("connect {}: timeout (login {})", host, password);
        }
        let mut polled = Polled::from(d.ports);
        if !d.rates_ok {
            polled.ports.iter_mut().for_each(|p| p.rate = None);
            polled.rate_error = Some("ethernet trap".into());
        }
        Ok(polled)
    }

    async fn bridge_port_roles(
        &self,
        _: &str,
        host: &str,
        _: u16,
        _: &str,
        _: &str,
    ) -> anyhow::Result<Vec<BridgePortRole>> {
        let d = self.dev(host);
        if !d.up || !d.stp_ok {
            anyhow::bail!("bridge monitor trap");
        }
        Ok(vec![BridgePortRole {
            interface: "trunk".into(),
            role: Some(d.role.into()),
        }])
    }
}

struct TestClock(Mutex<Instant>);

impl Clock for TestClock {
    fn now(&self) -> Instant {
        *self.0.lock().unwrap()
    }
}

fn port(name: &str, fcs: u64, running: bool, rate: &str) -> PortStats {
    PortStats {
        name: name.into(),
        fcs_error: fcs,
        fcs_known: true,
        running,
        sfp: name.starts_with("sfp"),
        rate: running.then(|| rate.to_string()),
        macs: vec![],
    }
}

struct Rig {
    net: Arc<Net>,
    cfg: Config,
    state: State,
    webhook: WebhookClient,
    wh: MockServer,
    codes: Arc<Mutex<Vec<u16>>>,
    clock: TestClock,
    seen: usize,
}

impl Rig {
    async fn new(names: &[&str]) -> Self {
        let wh = MockServer::start().await;
        let codes: Arc<Mutex<Vec<u16>>> = Arc::default();
        let c = codes.clone();
        Mock::given(method("POST"))
            .respond_with(move |_: &Request| {
                let mut c = c.lock().unwrap();
                ResponseTemplate::new(if c.is_empty() { 200 } else { c.remove(0) })
            })
            .mount(&wh)
            .await;
        let mut cfg: Config =
            serde_yaml::from_str("webhook_url: http://x\nswitches: []\n").unwrap();
        let mut devs = HashMap::new();
        for n in names {
            cfg.switches.push(SwitchConfig {
                name: n.to_string(),
                host: format!("{}.lan", n),
                username: "admin".into(),
                password: "hunter2".into(),
                port: 8728,
            });
            devs.insert(
                format!("{}.lan", n),
                Dev {
                    identity: Some(format!("{}_id", n)),
                    ports: vec![
                        port("sfp1", 0, true, "10Gbps"),
                        port("ether1", 0, true, "1Gbps"),
                    ],
                    role: "root-port",
                    up: true,
                    stp_ok: true,
                    rates_ok: true,
                },
            );
        }
        Self {
            net: Arc::new(Net(Mutex::new(devs))),
            cfg,
            state: State::new(),
            webhook: WebhookClient::new(wh.uri()).unwrap(),
            wh,
            codes,
            clock: TestClock(Mutex::new(Instant::now())),
            seen: 0,
        }
    }

    fn set(&self, name: &str, f: impl Fn(&mut Dev)) {
        let mut g = self.net.0.lock().unwrap();
        f(g.get_mut(&format!("{}.lan", name)).unwrap());
    }

    fn set_all(&self, up: bool) {
        for d in self.net.0.lock().unwrap().values_mut() {
            d.up = up;
        }
    }

    fn answer(&self, codes: &[u16]) {
        *self.codes.lock().unwrap() = codes.to_vec();
    }

    /// One cycle, one minute after the previous; the events posted in it.
    async fn cycle(&mut self) -> Vec<serde_json::Value> {
        *self.clock.0.lock().unwrap() += Duration::from_secs(60);
        run_cycle(
            &self.cfg,
            &mut self.state,
            self.net.clone(),
            &self.webhook,
            &self.clock,
        )
        .await;
        let all = self.wh.received_requests().await.unwrap();
        let new = all[self.seen..]
            .iter()
            .map(|r| serde_json::from_slice(&r.body).unwrap())
            .collect();
        self.seen = all.len();
        new
    }

    async fn names(&mut self) -> Vec<String> {
        names(&self.cycle().await)
    }
}

/// `event switch` of each post.
fn names(posts: &[serde_json::Value]) -> Vec<String> {
    posts
        .iter()
        .map(|p| {
            format!(
                "{} {}",
                p["event"].as_str().unwrap(),
                p["switch"].as_str().unwrap()
            )
        })
        .collect()
}

#[tokio::test]
async fn lost_switch_alerts_on_second_failure_repeats_hourly_and_recovers() {
    let mut r = Rig::new(&["foh1", "stage"]).await;
    assert!(r.cycle().await.is_empty());
    r.set("stage", |d| d.up = false);
    let mut fired = vec![];
    for n in 1..=125 {
        for p in r.cycle().await {
            // The dead switch's STP fetch fails too: only switch_unreachable is sent.
            assert_eq!(p["event"], "switch_unreachable");
            assert_eq!(p["switch"], "stage_id");
            assert!(!p["timestamp"].as_str().unwrap().is_empty());
            assert_eq!(
                p["text"],
                "⚠️ Switch unreachable — stage_id (stage.lan) is NOT being watched: \
                 connect stage.lan: timeout (login <redacted>)"
            );
            assert_eq!(p["error"], "connect stage.lan: timeout (login <redacted>)");
            fired.push(n);
        }
    }
    assert_eq!(fired, [2, 62, 122]);
    r.set("stage", |d| d.up = true);
    assert!(r.cycle().await.is_empty(), "one good check proves nothing");
    let p = r.cycle().await;
    assert_eq!(names(&p), ["switch_reachable stage_id"]);
    assert_eq!(
        p[0]["text"],
        "✅ Switch reachable again — stage_id (not watched for 2 h 5 min)"
    );
    assert!(r.cycle().await.is_empty());
}

#[tokio::test]
async fn one_failed_poll_is_not_an_outage() {
    let mut r = Rig::new(&["foh1"]).await;
    r.cycle().await;
    for up in [false, true, false, true] {
        r.set("foh1", |d| d.up = up);
        assert!(r.cycle().await.is_empty());
    }
}

#[tokio::test]
async fn switch_unreachable_and_reachable_are_retried_until_delivered() {
    let mut r = Rig::new(&["foh1", "stage"]).await;
    r.cycle().await;
    r.set("stage", |d| d.up = false);
    r.cycle().await;
    r.answer(&[503, 404]);
    for _ in 0..3 {
        assert_eq!(r.names().await, ["switch_unreachable stage_id"]);
    }
    assert!(r.cycle().await.is_empty());
    r.set("stage", |d| d.up = true);
    assert!(r.cycle().await.is_empty(), "one good check proves nothing");
    r.answer(&[503]);
    for _ in 0..2 {
        assert_eq!(r.names().await, ["switch_reachable stage_id"]);
    }
    assert!(r.cycle().await.is_empty());
}

#[tokio::test]
async fn unreachable_at_startup_is_in_the_summary_then_reminded() {
    let mut r = Rig::new(&["foh1", "stage"]).await;
    r.set("stage", |d| d.up = false);
    let mut fired = vec![];
    for n in 0..=61 {
        if !r.cycle().await.is_empty() {
            fired.push(n);
        }
    }
    assert_eq!(fired, [60]);
}

#[tokio::test]
async fn all_switches_lost_is_one_message_naming_them() {
    let mut r = Rig::new(&["router", "foh1", "stage"]).await;
    r.cycle().await;
    // The outage starts in the middle of a cycle: the router was still polled fine.
    r.set("foh1", |d| d.up = false);
    r.set("stage", |d| d.up = false);
    assert!(r.cycle().await.is_empty());
    r.set("router", |d| d.up = false);
    assert!(r.cycle().await.is_empty(), "waits one cycle for the router");
    r.answer(&[503]);
    for _ in 0..2 {
        let p = r.cycle().await;
        assert_eq!(
            names(&p),
            ["switch_unreachable router_id, foh1_id, stage_id"]
        );
        let text = p[0]["text"].as_str().unwrap();
        assert!(
            text.starts_with(
                "⚠️ ALL 3 switches unreachable — NONE of them is being watched \
                 (DNS or the monitor's own network?): router_id, foh1_id, stage_id"
            ),
            "{}",
            text
        );
        for host in ["router.lan", "foh1.lan", "stage.lan"] {
            assert!(p[0]["error"].as_str().unwrap().contains(host));
        }
        assert!(!p[0].to_string().contains("hunter2"));
    }
    // One combined reminder an hour later.
    let mut reminders = vec![];
    for _ in 0..61 {
        reminders.extend(r.cycle().await);
    }
    assert_eq!(reminders.len(), 1);
    r.set_all(true);
    assert!(r.cycle().await.is_empty(), "one good check proves nothing");
    let p = r.cycle().await;
    assert_eq!(names(&p), ["switch_reachable router_id, foh1_id, stage_id"]);
    assert!(r.cycle().await.is_empty());
}

#[tokio::test]
async fn faults_that_happened_during_the_outage_are_reported_after_it() {
    let mut r = Rig::new(&["foh1", "stage"]).await;
    r.cycle().await;
    r.set("stage", |d| d.up = false);
    for _ in 0..5 {
        r.cycle().await;
    }
    r.set("stage", |d| {
        d.up = true;
        d.role = "alternate-port";
        d.ports = vec![
            port("sfp1", 0, false, ""),
            port("ether1", 7, true, "100Mbps"),
        ];
    });
    let mut got = r.names().await;
    got.sort();
    assert_eq!(
        got,
        [
            "fcs_error_grew stage_id",
            "port_blocked stage_id",
            "port_disconnected stage_id",
            "port_speed_low stage_id",
        ]
    );
    assert_eq!(r.names().await, ["switch_reachable stage_id"]);
}

#[tokio::test]
async fn failing_stp_fetch_alerts_repeats_and_recovers() {
    let mut r = Rig::new(&["foh1", "stage"]).await;
    r.cycle().await;
    r.set("foh1", |d| d.stp_ok = false);
    assert!(r.cycle().await.is_empty());
    r.answer(&[503]);
    r.cycle().await;
    let p = r.cycle().await;
    assert_eq!(names(&p), ["stp_unreachable foh1_id"]);
    assert_eq!(
        p[0]["text"],
        "⚠️ STP roles unreadable — blocked ports on foh1_id (foh1.lan) are NOT being watched: \
         bridge monitor trap"
    );
    assert_eq!(p[0]["error"], "bridge monitor trap");
    let mut reminders = vec![];
    for _ in 0..60 {
        reminders.extend(r.names().await);
    }
    assert_eq!(reminders, ["stp_unreachable foh1_id"]);
    r.set("foh1", |d| d.stp_ok = true);
    assert!(r.cycle().await.is_empty(), "one good check proves nothing");
    let p = r.cycle().await;
    assert_eq!(names(&p), ["stp_reachable foh1_id"]);
    assert!(p[0]["text"]
        .as_str()
        .unwrap()
        .starts_with("✅ STP roles readable again — foh1_id (not watched for 1 h"));
    assert!(r.cycle().await.is_empty());
}

#[tokio::test]
async fn stp_failures_around_a_switch_outage_are_not_in_a_row() {
    let mut r = Rig::new(&["foh1", "stage"]).await;
    r.cycle().await;
    r.set("foh1", |d| d.stp_ok = false); // died between the poll and the STP fetch
    r.cycle().await;
    r.set("foh1", |d| d.up = false);
    r.cycle().await;
    assert_eq!(r.names().await, ["switch_unreachable foh1_id"]);
    r.set("foh1", |d| d.up = true);
    assert!(r.cycle().await.is_empty());
    assert_eq!(
        r.names().await,
        ["switch_reachable foh1_id", "stp_unreachable foh1_id"]
    );
}

#[tokio::test]
async fn two_names_answering_as_one_switch_alert() {
    let mut r = Rig::new(&["foh1", "stage", "router"]).await;
    r.cycle().await;
    r.set("stage", |d| d.identity = Some("foh1_id".into())); // wrong DNS record
    assert!(r.cycle().await.is_empty());
    let p = r.cycle().await;
    assert_eq!(names(&p), ["switch_duplicate foh1, stage"]);
    assert_eq!(
        p[0]["error"],
        "foh1 (foh1.lan), stage (stage.lan) all answer as \"foh1_id\""
    );
    assert_eq!(
        p[0]["text"],
        "⚠️ Same switch twice — foh1 (foh1.lan), stage (stage.lan) all answer as \"foh1_id\": \
         a DNS name probably points to the wrong switch and another switch is NOT being watched"
    );
    // Unknown identity proves nothing: no false recovery.
    r.set("stage", |d| d.identity = None);
    assert!(r.cycle().await.is_empty());
    r.set("stage", |d| d.identity = Some("stage_id".into()));
    assert!(r.cycle().await.is_empty(), "one good check proves nothing");
    let p = r.cycle().await;
    assert_eq!(names(&p), ["switch_duplicate_resolved foh1, stage"]);
    assert!(r.cycle().await.is_empty());
}

#[tokio::test]
async fn port_blocked_is_retried_after_503_and_404() {
    let mut r = Rig::new(&["foh1"]).await;
    r.cycle().await;
    r.set("foh1", |d| d.role = "alternate-port");
    r.answer(&[503, 404]);
    for _ in 0..3 {
        assert_eq!(r.names().await, ["port_blocked foh1_id"]);
    }
    assert!(r.cycle().await.is_empty());
}

#[tokio::test]
async fn copper_fcs_growth_is_retried_after_503_and_429() {
    let mut r = Rig::new(&["foh1"]).await;
    r.cycle().await;
    r.set("foh1", |d| d.ports[1].fcs_error = 9);
    r.answer(&[503, 429]);
    for _ in 0..3 {
        let p = r.cycle().await;
        assert_eq!(names(&p), ["fcs_error_grew foh1_id"]);
        assert_eq!((&p[0]["prev_fcs"], &p[0]["delta"]), (&0.into(), &9.into()));
    }
    assert!(r.cycle().await.is_empty());
}

#[tokio::test]
async fn sfp_fcs_growth_across_a_link_change_is_reported() {
    let mut r = Rig::new(&["foh1"]).await;
    r.cycle().await;
    for (running, fcs, link) in [
        (false, 5, Some("port_disconnected foh1_id")),
        (false, 6, None), // still down
        (true, 8, Some("port_connected foh1_id")),
    ] {
        r.set("foh1", |d| {
            d.ports[0] = port("sfp1", fcs, running, "10Gbps")
        });
        let p = r.cycle().await;
        let mut want: Vec<&str> = link.into_iter().collect();
        want.push("fcs_error_grew foh1_id");
        assert_eq!(names(&p), want);
        assert_eq!(p.last().unwrap()["new_fcs"], fcs);
        assert!(r.cycle().await.is_empty());
    }
    // Errors from the plug-in itself do not cancel the healthy message.
    let mut later = vec![];
    for _ in 0..16 {
        later.extend(r.names().await);
    }
    assert_eq!(later, ["port_healthy_after_reconnect foh1_id"]);
}

#[tokio::test]
async fn sfp_link_and_fcs_survive_failed_posts() {
    let mut r = Rig::new(&["foh1"]).await;
    r.cycle().await;
    r.set("foh1", |d| d.ports[0] = port("sfp1", 5, false, ""));
    r.answer(&[503, 200, 503]);
    assert_eq!(r.names().await, ["port_disconnected foh1_id"]);
    assert_eq!(
        r.names().await,
        ["port_disconnected foh1_id", "fcs_error_grew foh1_id"]
    );
    assert_eq!(r.names().await, ["fcs_error_grew foh1_id"]);
    assert!(r.cycle().await.is_empty());
}

#[tokio::test]
async fn stp_recovery_and_duplicate_events_are_retried_after_503() {
    let mut r = Rig::new(&["foh1", "stage"]).await;
    r.cycle().await;
    r.set("foh1", |d| d.stp_ok = false);
    r.cycle().await;
    assert_eq!(r.names().await, ["stp_unreachable foh1_id"]);
    r.set("foh1", |d| d.stp_ok = true);
    assert!(r.cycle().await.is_empty(), "one good check proves nothing");
    r.answer(&[503]);
    for _ in 0..2 {
        assert_eq!(r.names().await, ["stp_reachable foh1_id"]);
    }
    assert!(r.cycle().await.is_empty());

    r.set("stage", |d| d.identity = Some("foh1_id".into()));
    r.cycle().await;
    r.answer(&[503]);
    for _ in 0..2 {
        assert_eq!(r.names().await, ["switch_duplicate foh1, stage"]);
    }
    assert!(r.cycle().await.is_empty());
    r.set("stage", |d| d.identity = Some("stage_id".into()));
    assert!(r.cycle().await.is_empty(), "one good check proves nothing");
    r.answer(&[503]);
    for _ in 0..2 {
        assert_eq!(r.names().await, ["switch_duplicate_resolved foh1, stage"]);
    }
    assert!(r.cycle().await.is_empty());
}

#[tokio::test]
async fn fault_that_ended_while_the_webhook_was_down_is_told_by_its_recovery() {
    let mut r = Rig::new(&["foh1"]).await;
    r.cycle().await;
    r.set("foh1", |d| {
        d.role = "alternate-port";
        d.ports[0] = port("sfp1", 0, false, "");
        d.ports[1].rate = Some("100Mbps".into());
    });
    r.answer(&[503; 8]); // two cycles of three faults, one of two recoveries
    r.cycle().await;
    assert_eq!(
        r.names().await,
        [
            "port_blocked foh1_id",
            "port_disconnected foh1_id",
            "port_speed_low foh1_id"
        ]
    );
    r.set("foh1", |d| {
        d.role = "root-port";
        d.ports[0] = port("sfp1", 0, true, "10Gbps");
        d.ports[1].rate = Some("1Gbps".into());
    });
    for _ in 0..2 {
        assert_eq!(
            r.names().await,
            ["port_unblocked foh1_id", "port_connected foh1_id"]
        );
    }
    assert!(r.cycle().await.is_empty());
}

#[tokio::test]
async fn undelivered_block_stays_open_while_the_role_is_unknown() {
    let mut r = Rig::new(&["foh1"]).await;
    r.cycle().await;
    r.set("foh1", |d| d.role = "alternate-port");
    r.answer(&[503]);
    r.cycle().await;
    r.set("foh1", |d| d.role = "disabled-port");
    assert!(r.cycle().await.is_empty());
    r.set("foh1", |d| d.role = "alternate-port");
    assert_eq!(r.names().await, ["port_blocked foh1_id"]);
    r.set("foh1", |d| d.role = "root-port");
    assert_eq!(r.names().await, ["port_unblocked foh1_id"]);
    assert!(r.cycle().await.is_empty());
}

#[tokio::test]
async fn faults_on_a_switch_first_seen_after_startup_are_told() {
    let mut r = Rig::new(&["foh1", "stage"]).await;
    r.set("stage", |d| {
        d.up = false;
        d.role = "alternate-port";
        d.ports = vec![
            port("sfp1", 0, false, ""),
            port("sfp2", 0, true, "10Gbps"),
            port("sfp3", 0, false, ""),
            port("ether1", 0, true, "100Mbps"),
        ];
    });
    r.cycle().await;
    r.cycle().await;
    r.set("stage", |d| d.up = true);
    assert_eq!(
        r.names().await,
        ["port_blocked stage_id", "port_speed_low stage_id"]
    );
    r.answer(&[503]);
    for _ in 0..2 {
        assert_eq!(
            r.cycle().await[0]["text"],
            "✅ Switch reachable again — stage_id (not watched for 2 min). \
             SFP ports down on stage_id: sfp1, sfp3"
        );
    }
    // A later outage: these ports are known, only changes are news.
    r.set("stage", |d| d.up = false);
    for _ in 0..20 {
        r.cycle().await;
    }
    r.set("stage", |d| d.up = true);
    r.cycle().await;
    let p = r.cycle().await;
    assert_eq!(names(&p), ["switch_reachable stage_id"]);
    assert!(!p[0]["text"].as_str().unwrap().contains("SFP"));
}

#[tokio::test]
async fn failing_rate_read_alerts_and_recovers_but_one_unknown_rate_does_not() {
    let mut r = Rig::new(&["foh1", "stage"]).await;
    r.set("stage", |d| d.ports[1].rate = None);
    r.cycle().await;
    r.set("foh1", |d| d.rates_ok = false);
    assert!(r.cycle().await.is_empty());
    r.answer(&[503]);
    r.cycle().await;
    let p = r.cycle().await;
    assert_eq!(names(&p), ["rate_unreachable foh1_id"]);
    assert_eq!(p[0]["error"], "ethernet trap");
    assert_eq!(
        p[0]["text"],
        "⚠️ Link speeds unreadable — slow links on foh1_id (foh1.lan) are NOT being watched: \
         ethernet trap"
    );
    // The switch itself goes away: only that is told.
    r.set("foh1", |d| d.up = false);
    r.cycle().await;
    assert_eq!(r.names().await, ["switch_unreachable foh1_id"]);
    r.set("foh1", |d| {
        d.up = true;
        d.rates_ok = true;
    });
    assert!(r.cycle().await.is_empty());
    let p = r.cycle().await;
    assert_eq!(
        names(&p),
        ["switch_reachable foh1_id", "rate_reachable foh1_id"]
    );
    assert!(p[1]["text"]
        .as_str()
        .unwrap()
        .starts_with("✅ Link speeds readable again — foh1_id (not watched for "));
    assert!(r.cycle().await.is_empty());
}

#[tokio::test]
async fn switch_answering_without_any_port_is_not_being_watched() {
    let mut r = Rig::new(&["foh1", "stage"]).await;
    r.cycle().await;
    r.set("foh1", |d| d.ports.clear());
    r.cycle().await;
    let p = r.cycle().await;
    assert_eq!(names(&p), ["switch_unreachable foh1_id"]);
    assert_eq!(p[0]["error"], "the switch reported no ethernet ports");
}

#[tokio::test]
async fn failed_identity_lookup_keeps_the_known_name_in_port_alerts() {
    let mut r = Rig::new(&["foh1"]).await;
    r.cycle().await;
    r.set("foh1", |d| {
        d.identity = None;
        d.ports[0] = port("sfp1", 0, false, "");
    });
    assert_eq!(r.names().await, ["port_disconnected foh1_id"]);
}

#[tokio::test]
async fn duplicate_reminder_names_only_the_switches_still_affected() {
    let mut r = Rig::new(&["a", "b", "c"]).await;
    r.cycle().await;
    for n in ["b", "c"] {
        r.set(n, |d| d.identity = Some("a_id".into()));
    }
    r.cycle().await;
    assert_eq!(r.names().await, ["switch_duplicate a, b, c"]);
    r.set("b", |d| d.identity = None); // lookup failed: still counted
    r.cycle().await;
    r.set("b", |d| d.identity = Some("a_id".into()));
    r.set("c", |d| d.identity = Some("c_id".into()));
    for _ in 0..10 {
        assert!(r.cycle().await.is_empty(), "b coming back is not news");
    }
    let mut later = vec![];
    for _ in 0..51 {
        later.extend(r.names().await);
    }
    assert_eq!(later, ["switch_duplicate a, b"]);
}

#[tokio::test]
async fn old_startup_summary_arrives_before_newer_alerts() {
    let mut r = Rig::new(&["foh1", "stage"]).await;
    let hang = Arc::new(Mutex::new(true));
    let wh = MockServer::start().await;
    let h = hang.clone();
    Mock::given(method("POST"))
        .respond_with(move |_: &Request| {
            let delay = if *h.lock().unwrap() { 5 } else { 0 };
            ResponseTemplate::new(200).set_delay(Duration::from_secs(delay))
        })
        .mount(&wh)
        .await;
    let ms = Duration::from_millis;
    r.webhook = WebhookClient::with_limits(wh.uri(), ms(100), ms(150)).unwrap();
    r.wh = wh;
    r.cycle().await;
    r.state.unsent_summary = Some("started".into());
    for n in ["foh1", "stage"] {
        r.set(n, |d| d.role = "alternate-port");
    }
    r.cycle().await; // uses up the time failed posts may cost
    *hang.lock().unwrap() = false;
    let got: Vec<_> = r
        .cycle()
        .await
        .iter()
        .map(|p| p["event"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(got, ["nlsfpmon_started", "port_blocked", "port_blocked"]);
    assert!(r.state.unsent_summary.is_none());
}

#[tokio::test]
async fn switch_flapping_in_and_out_of_a_duplicate_group_does_not_flood() {
    let mut r = Rig::new(&["a", "b", "c"]).await;
    r.cycle().await;
    r.set("b", |d| d.identity = Some("a_id".into()));
    let mut told = 0;
    for n in 0..180 {
        let id = if n % 2 == 0 { "a_id" } else { "c_id" };
        r.set("c", |d| d.identity = Some(id.into()));
        told += r.names().await.len();
    }
    assert!((1..=12).contains(&told), "{} messages in 3 hours", told);
}

// ---- #26: a lasting problem is told 3 times, then only a lasting change ----

/// Run `cycles` one-minute cycles; every post as `(cycle, "event switch")`.
async fn run_for(r: &mut Rig, cycles: u32) -> Vec<(u32, String)> {
    let mut out = vec![];
    for n in 1..=cycles {
        out.extend(r.names().await.into_iter().map(|e| (n, e)));
    }
    out
}

fn minutes(posts: &[(u32, String)]) -> Vec<u32> {
    posts.iter().map(|(n, _)| *n).collect()
}

#[tokio::test]
async fn switch_that_stays_away_is_told_three_times_and_its_return_once() {
    let mut r = Rig::new(&["foh1", "stage"]).await;
    r.cycle().await;
    r.set("stage", |d| d.up = false);
    let mut posts = vec![];
    for n in 1..=3 * 24 * 60 {
        posts.extend(r.cycle().await.into_iter().map(|p| (n, p)));
    }
    let at: Vec<u32> = posts.iter().map(|(n, _)| *n).collect();
    assert_eq!(at, [2, 62, 122]);
    assert!(posts[1].1["note"].is_null());
    let note = posts[2].1["note"].as_str().unwrap();
    assert!(note.contains("Last message"), "{}", note);
    r.set("stage", |d| d.up = true);
    assert_eq!(
        run_for(&mut r, 100).await,
        [(2, "switch_reachable stage_id".to_string())]
    );
    // The next outage is a new one.
    r.set("stage", |d| d.up = false);
    assert_eq!(minutes(&run_for(&mut r, 600).await), [2, 62, 122]);
}

#[tokio::test]
async fn switch_missing_at_startup_is_told_twice_more_after_the_summary() {
    let mut r = Rig::new(&["foh1", "stage"]).await;
    r.set("stage", |d| d.up = false);
    r.cycle().await;
    assert_eq!(minutes(&run_for(&mut r, 24 * 60).await), [60, 120]);
}

#[tokio::test]
async fn switch_that_did_not_start_with_the_others_is_told_again() {
    let mut r = Rig::new(&["router", "foh1", "stage", "away"]).await;
    r.cycle().await;
    r.set("away", |d| d.up = false);
    run_for(&mut r, 24 * 60).await;
    // Power off overnight, all told 3 times; in the morning `stage` does not start.
    r.set("foh1", |d| d.up = false);
    r.set("stage", |d| d.up = false);
    run_for(&mut r, 12 * 60).await;
    r.set("foh1", |d| d.up = true);
    let posts = run_for(&mut r, 24 * 60).await;
    assert_eq!(
        posts,
        [
            (2, "switch_reachable foh1_id".to_string()),
            (17, "switch_unreachable stage_id".to_string()),
            (77, "switch_unreachable stage_id".to_string()),
            (137, "switch_unreachable stage_id".to_string()),
        ],
        "`away` has been missing for longer and stays silent"
    );
}

#[tokio::test]
async fn flapping_switch_goes_quiet_but_a_lasting_outage_is_still_told() {
    let mut r = Rig::new(&["foh1", "stage"]).await;
    r.cycle().await;
    let mut told = 0;
    for n in 0..12 * 60 {
        r.set("stage", |d| d.up = n % 20 < 10);
        told += r.cycle().await.len();
    }
    assert!((4..=8).contains(&told), "{} messages in 12 hours", told);
    r.set("stage", |d| d.up = true);
    run_for(&mut r, 5).await;
    r.set("stage", |d| d.up = false);
    let posts = run_for(&mut r, 300).await;
    assert_eq!(posts.len(), 3, "{:?}", posts);
    assert!((60..=62).contains(&posts[0].0), "{:?}", posts);
}

#[tokio::test]
async fn fcs_errors_growing_all_day_are_told_three_times() {
    let mut r = Rig::new(&["foh1", "stage"]).await;
    r.cycle().await;
    let mut posts = vec![];
    for _ in 0..24 * 60 {
        r.set("stage", |d| d.ports[1].fcs_error += 5);
        posts.extend(r.cycle().await);
    }
    assert_eq!(names(&posts), ["fcs_error_grew stage_id"; 3]);
    assert!(posts[2]["note"].as_str().unwrap().contains("Last message"));
    // Clean for a day, then it starts again: news.
    run_for(&mut r, 24 * 60 + 1).await;
    r.set("stage", |d| d.ports[1].fcs_error += 5);
    assert_eq!(r.names().await, ["fcs_error_grew stage_id"]);
}

#[tokio::test]
async fn flapping_link_goes_quiet_and_the_final_state_is_told() {
    let mut r = Rig::new(&["foh1", "stage"]).await;
    r.cycle().await;
    let mut told = vec![];
    for n in 0..181 {
        let up = n % 2 == 1;
        r.set("stage", |d| {
            d.ports[0] = port("sfp1", 0, up, "10Gbps");
        });
        told.extend(r.cycle().await);
    }
    let kinds = names(&told);
    assert_eq!(kinds.len(), 6, "3x down, 3x up: {:?}", kinds);
    assert_eq!(kinds[5], "port_connected stage_id");
    // It ended down and stays down: told once, an hour later.
    let mut posts = vec![];
    for n in 1..=600 {
        posts.extend(r.cycle().await.into_iter().map(|p| (n, p)));
    }
    assert_eq!(posts.len(), 1, "{:?}", posts);
    assert_eq!(posts[0].0, 60);
    assert_eq!(posts[0].1["event"], "port_disconnected");
    assert!(posts[0].1["note"].as_str().unwrap().contains("held back"));
}

#[tokio::test]
async fn held_state_is_retried_until_delivered() {
    let mut r = Rig::new(&["foh1", "stage"]).await;
    r.cycle().await;
    for n in 0..7 {
        r.set("stage", |d| {
            d.ports[0] = port("sfp1", 0, n % 2 == 1, "10Gbps")
        });
        r.cycle().await;
    }
    r.answer(&[]);
    assert!(run_for(&mut r, 59).await.is_empty());
    r.answer(&[503, 503]);
    let posts = run_for(&mut r, 10).await;
    assert_eq!(minutes(&posts), [1, 2, 3], "{:?}", posts);
}

#[tokio::test]
async fn slow_link_repeated_after_every_replug_is_told_three_times() {
    let mut r = Rig::new(&["foh1", "stage"]).await;
    r.cycle().await;
    let mut posts = vec![];
    for n in 0..200 {
        r.set("stage", |d| {
            d.ports[1] = port("ether1", 0, n % 5 != 0, "100Mbps");
            d.ports[1].macs = vec!["AA:AA:AA:AA:AA:01".into()];
        });
        posts.extend(r.cycle().await);
    }
    assert_eq!(names(&posts), ["port_speed_low stage_id"; 3]);
    // Another speed is news, and so is the end.
    r.set("stage", |d| d.ports[1].rate = Some("10Mbps".into()));
    run_for(&mut r, 2).await;
    r.set("stage", |d| d.ports[1].rate = Some("1Gbps".into()));
    assert_eq!(r.names().await, ["port_speed_ok stage_id"]);
}

#[tokio::test]
async fn held_slow_link_is_dropped_when_the_device_is_unplugged() {
    let mut r = Rig::new(&["foh1", "stage"]).await;
    r.cycle().await;
    for n in 0..7 {
        let rate = if n % 2 == 0 { "100Mbps" } else { "1Gbps" };
        r.set("stage", |d| d.ports[1].rate = Some(rate.into()));
        r.cycle().await;
    }
    r.set("stage", |d| d.ports[1] = port("ether1", 0, false, ""));
    assert!(run_for(&mut r, 200).await.is_empty());
}

#[tokio::test]
async fn booting_pc_with_a_standby_link_is_not_a_slow_link() {
    let mut r = Rig::new(&["foh1", "stage"]).await;
    r.cfg.expected_speeds = serde_yaml::from_str(
        "devices: { \"AA:AA:AA:AA:AA:25\": { mbps: 2500, name: ableton-foh } }",
    )
    .unwrap();
    let pc = |rate: &str, mac: bool| {
        let mut p = port("ether1", 0, true, rate);
        if mac {
            p.macs = vec!["AA:AA:AA:AA:AA:25".into()];
        }
        p
    };
    r.set("stage", |d| d.ports[1] = pc("2.5Gbps", true));
    r.cycle().await;
    for _ in 0..3 {
        // Seen live: 10Mbps without any traffic for up to 3 polls, no link-down in between.
        r.set("stage", |d| d.ports[1] = pc("10Mbps", false));
        assert!(run_for(&mut r, 4).await.is_empty());
        r.set("stage", |d| d.ports[1] = pc("2.5Gbps", true));
        assert!(run_for(&mut r, 5).await.is_empty());
    }
    // The device is awake and slow: told at once.
    r.set("stage", |d| d.ports[1] = pc("10Mbps", true));
    assert_eq!(r.names().await, ["port_speed_low stage_id"]);
}

// ---- Review of PR #27: a message held back must be true when it is told ----

/// Use up the limit of stage/sfp1: 3x down, 3x up told; the link is up and told as up.
async fn use_up_link_limit(r: &mut Rig) {
    r.cycle().await;
    for n in 0..6 {
        r.set("stage", |d| {
            d.ports[0] = port("sfp1", 0, n % 2 == 1, "10Gbps")
        });
        assert_eq!(r.cycle().await.len(), 1);
    }
}

#[tokio::test]
async fn held_link_state_is_not_told_while_the_switch_is_not_watched() {
    let mut r = Rig::new(&["foh1", "stage"]).await;
    use_up_link_limit(&mut r).await;
    r.set("stage", |d| d.ports[0] = port("sfp1", 0, false, ""));
    assert!(r.cycle().await.is_empty());
    r.set("stage", |d| {
        d.up = false;
        d.ports[0] = port("sfp1", 0, true, "10Gbps");
    });
    let posts = run_for(&mut r, 100).await;
    assert!(
        posts
            .iter()
            .all(|(_, e)| e.starts_with("switch_unreachable")),
        "{:?}",
        posts
    );
    r.set("stage", |d| d.up = true);
    // The link is up, as last told: no link message.
    let posts = run_for(&mut r, 200).await;
    assert!(
        !posts.iter().any(|(_, e)| e.contains("connected")),
        "{:?}",
        posts
    );
}

#[tokio::test]
async fn fcs_errors_are_checked_while_a_link_change_is_held() {
    let mut r = Rig::new(&["foh1", "stage"]).await;
    use_up_link_limit(&mut r).await;
    r.set("stage", |d| d.ports[0] = port("sfp1", 7, false, ""));
    assert_eq!(r.names().await, ["fcs_error_grew stage_id"]);
}

#[tokio::test]
async fn link_that_is_nearly_always_down_is_told_once_a_day() {
    let mut r = Rig::new(&["foh1", "stage"]).await;
    use_up_link_limit(&mut r).await;
    let mut posts = vec![];
    for n in 0..4 * 24 * 60 {
        let up = n % 50 == 49;
        r.set("stage", |d| d.ports[0] = port("sfp1", 0, up, "10Gbps"));
        posts.extend(r.names().await);
    }
    assert!((3..=8).contains(&posts.len()), "{:?}", posts);
    assert!(posts.contains(&"port_disconnected stage_id".to_string()));
}

#[tokio::test]
async fn switch_that_answers_only_now_and_then_is_told() {
    let mut r = Rig::new(&["foh1", "stage"]).await;
    r.cycle().await;
    for _ in 0..3 {
        r.set("stage", |d| d.up = false);
        run_for(&mut r, 20).await;
        r.set("stage", |d| d.up = true);
        run_for(&mut r, 5).await;
    }
    let mut at = vec![];
    for n in 1..=200 {
        r.set("stage", |d| d.up = n % 50 == 0);
        if !r.cycle().await.is_empty() {
            at.push(n);
        }
    }
    assert_eq!(at.first(), Some(&61), "{:?}", at);
}

#[tokio::test]
async fn nightly_power_off_does_not_hide_a_daytime_outage() {
    let mut r = Rig::new(&["foh1", "stage"]).await;
    r.cycle().await;
    for _ in 0..6 {
        r.set("stage", |d| d.up = false);
        assert_eq!(minutes(&run_for(&mut r, 600).await), [2, 62, 122]);
        r.set("stage", |d| d.up = true);
        run_for(&mut r, 840).await;
    }
    r.set("stage", |d| d.up = false);
    assert_eq!(minutes(&run_for(&mut r, 50).await), [2]);
}

#[tokio::test]
async fn switches_returning_one_by_one_are_one_outage_each() {
    let mut r = Rig::new(&["router", "a", "b", "c"]).await;
    r.cycle().await;
    for n in ["a", "b", "c"] {
        r.set(n, |d| d.up = false);
    }
    run_for(&mut r, 30).await;
    for n in ["a", "b", "c"] {
        r.set(n, |d| d.up = true);
        run_for(&mut r, 30).await;
    }
    r.set("c", |d| d.up = false);
    assert_eq!(
        run_for(&mut r, 50).await,
        [(2, "switch_unreachable c_id".to_string())]
    );
}

#[tokio::test]
async fn same_port_of_two_switches_with_one_identity_is_limited_apart() {
    let mut r = Rig::new(&["foh1", "stage"]).await;
    r.set("foh1", |d| d.identity = Some("stage_id".into()));
    use_up_link_limit(&mut r).await;
    r.set("foh1", |d| d.ports[0] = port("sfp1", 0, false, ""));
    assert_eq!(r.names().await, ["port_disconnected stage_id"]);
}

#[tokio::test]
async fn speed_ok_held_back_is_told_after_a_replug() {
    let mut r = Rig::new(&["foh1", "stage"]).await;
    r.cycle().await;
    let set = |r: &Rig, up: bool, rate: &str| {
        r.set("stage", |d| d.ports[1] = port("ether1", 0, up, rate));
    };
    for _ in 0..3 {
        set(&r, true, "100Mbps");
        assert_eq!(r.names().await, ["port_speed_low stage_id"]);
        set(&r, true, "1Gbps");
        assert_eq!(r.names().await, ["port_speed_ok stage_id"]);
    }
    set(&r, true, "10Mbps");
    assert_eq!(r.names().await, ["port_speed_low stage_id"]);
    set(&r, true, "1Gbps");
    assert!(r.cycle().await.is_empty());
    set(&r, false, "");
    run_for(&mut r, 5).await;
    set(&r, true, "1Gbps");
    let posts = run_for(&mut r, 200).await;
    assert_eq!(posts, [(61, "port_speed_ok stage_id".to_string())]);
}

#[tokio::test]
async fn combined_alert_is_the_last_one_only_when_it_is_for_all() {
    let mut r = Rig::new(&["foh1", "stage"]).await;
    r.cycle().await;
    r.set("foh1", |d| d.up = false);
    run_for(&mut r, 120).await; // told twice, the third is due in 2 minutes
    r.set("stage", |d| d.up = false);
    let mut notes = vec![];
    for _ in 0..300 {
        for p in r.cycle().await {
            notes.push(p["note"].is_string());
        }
    }
    assert_eq!(notes.last(), Some(&true), "{:?}", notes);
    assert_eq!(notes.iter().filter(|n| **n).count(), 1, "{:?}", notes);
}

// ---- Second review of PR #27 ----

#[tokio::test]
async fn worse_slow_link_is_told_while_speed_ok_is_held() {
    let mut r = Rig::new(&["foh1", "stage"]).await;
    r.cycle().await;
    let rate = |r: &Rig, rate: &str| {
        r.set("stage", |d| d.ports[1] = port("ether1", 0, true, rate));
    };
    for _ in 0..3 {
        rate(&r, "100Mbps");
        r.cycle().await;
        rate(&r, "1Gbps");
        r.cycle().await;
    }
    rate(&r, "10Mbps");
    assert_eq!(r.names().await, ["port_speed_low stage_id"]);
    rate(&r, "1Gbps");
    assert!(run_for(&mut r, 50).await.is_empty(), "OK is held");
    rate(&r, "100Mbps"); // known limit used up: waits, then told
    let posts = run_for(&mut r, 100).await;
    assert_eq!(posts, [(61, "port_speed_low stage_id".to_string())]);
    rate(&r, "1Gbps");
    run_for(&mut r, 50).await;
    let mut p = port("ether1", 0, true, "10Mbps");
    p.macs = vec!["AA:AA:AA:AA:AA:01".into()];
    r.set("stage", |d| d.ports[1] = p.clone());
    assert_eq!(r.names().await, ["port_speed_low stage_id"]);
}

#[tokio::test]
async fn lasting_link_loss_that_could_not_be_delivered_is_told_by_its_end() {
    let mut r = Rig::new(&["foh1", "stage"]).await;
    use_up_link_limit(&mut r).await;
    r.set("stage", |d| d.ports[0] = port("sfp1", 0, false, ""));
    r.answer(&[503; 500]);
    run_for(&mut r, 180).await;
    r.answer(&[]);
    r.set("stage", |d| d.ports[0] = port("sfp1", 0, true, "10Gbps"));
    assert_eq!(r.names().await, ["port_connected stage_id"]);
}

#[tokio::test]
async fn one_failed_poll_does_not_restart_the_hour() {
    let mut r = Rig::new(&["foh1", "stage"]).await;
    use_up_link_limit(&mut r).await;
    r.set("stage", |d| d.ports[0] = port("sfp1", 0, false, ""));
    let mut posts = vec![];
    for n in 1..=100 {
        r.set("stage", |d| d.up = n % 45 != 0);
        posts.extend(r.names().await.into_iter().map(|e| (n, e)));
    }
    assert_eq!(posts, [(61, "port_disconnected stage_id".to_string())]);
}

#[tokio::test]
async fn return_of_another_switch_does_not_delay_an_undelivered_alert() {
    let mut r = Rig::new(&["router", "a", "b"]).await;
    r.cycle().await;
    r.set("a", |d| d.up = false);
    r.cycle().await;
    r.set("b", |d| d.up = false);
    assert_eq!(r.names().await, ["switch_unreachable a_id"]);
    r.set("a", |d| d.up = true);
    r.answer(&[503]);
    assert_eq!(r.names().await, ["switch_unreachable b_id"]);
    r.answer(&[503]);
    assert_eq!(
        r.names().await,
        ["switch_unreachable b_id", "switch_reachable a_id"]
    );
    assert_eq!(r.names().await, ["switch_unreachable b_id"]);
}

#[tokio::test]
async fn worse_slow_link_is_told_when_speed_ok_could_not_be_posted() {
    let mut r = Rig::new(&["foh1", "stage"]).await;
    r.cycle().await;
    let rate = |r: &Rig, rate: &str| {
        r.set("stage", |d| d.ports[1] = port("ether1", 0, true, rate));
    };
    rate(&r, "100Mbps");
    r.cycle().await;
    rate(&r, "1Gbps");
    r.answer(&[503, 503]);
    for _ in 0..2 {
        assert_eq!(r.names().await, ["port_speed_ok stage_id"]);
    }
    rate(&r, "10Mbps");
    assert_eq!(r.names().await, ["port_speed_low stage_id"]);
}

#[tokio::test]
async fn one_failed_stp_or_rate_read_does_not_restart_the_hour() {
    let mut r = Rig::new(&["foh1", "stage"]).await;
    r.cycle().await;
    for n in 0..6 {
        r.set("stage", |d| {
            d.role = ["alternate-port", "root-port"][n % 2];
            d.ports[1].rate = Some(["100Mbps", "1Gbps"][n % 2].into());
        });
        assert_eq!(r.cycle().await.len(), 2);
    }
    r.set("stage", |d| {
        d.role = "alternate-port";
        d.ports[1].rate = Some("100Mbps".into());
    });
    let mut posts = vec![];
    for n in 1..=100 {
        r.set("stage", |d| {
            d.stp_ok = n != 45;
            d.rates_ok = n != 40;
        });
        posts.extend(r.names().await.into_iter().map(|e| (n, e)));
    }
    assert_eq!(
        posts,
        [
            (61, "port_blocked stage_id".to_string()),
            (61, "port_speed_low stage_id".to_string())
        ]
    );
}
