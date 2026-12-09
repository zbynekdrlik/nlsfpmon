//! Nobody may be left believing a switch is watched when it is not (#19).

use async_trait::async_trait;
use nlsfpmon::config::{Config, SwitchConfig};
use nlsfpmon::monitor::{run_cycle, State};
use nlsfpmon::types::{BridgePortRole, Clock, PortStats, PortStatsSource};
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
    ) -> anyhow::Result<Vec<PortStats>> {
        let d = self.dev(host);
        if !d.up {
            anyhow::bail!("connect {}: timeout (login {})", host, password);
        }
        Ok(d.ports)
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
            "switch_reachable stage_id",
        ]
    );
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
    assert_eq!(r.names().await, ["switch_reachable foh1_id"]);
    assert_eq!(r.names().await, ["stp_unreachable foh1_id"]);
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
    r.answer(&[503]);
    for _ in 0..2 {
        assert_eq!(r.names().await, ["switch_duplicate_resolved foh1, stage"]);
    }
    assert!(r.cycle().await.is_empty());
}
