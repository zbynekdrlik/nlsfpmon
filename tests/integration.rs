use async_trait::async_trait;
use nlsfpmon::config::{Config, SwitchConfig};
use nlsfpmon::monitor::{run_cycle, State};
use nlsfpmon::types::{BridgePortRole, Clock, Polled, PortStats, PortStatsSource};
use nlsfpmon::webhook::WebhookClient;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use wiremock::matchers::{body_partial_json, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

/// Mock source: returns a fixed identity and a queue of stats per cycle.
struct MockSource {
    identity: String,
    cycles: Mutex<Vec<Vec<PortStats>>>,
}

impl MockSource {
    fn new(identity: &str, cycles: Vec<Vec<PortStats>>) -> Self {
        Self {
            identity: identity.to_string(),
            cycles: Mutex::new(cycles),
        }
    }
}

#[async_trait]
impl PortStatsSource for MockSource {
    async fn fetch_identity(
        &self,
        _host: &str,
        _port: u16,
        _username: &str,
        _password: &str,
    ) -> anyhow::Result<String> {
        Ok(self.identity.clone())
    }

    async fn poll(
        &self,
        _switch_name: &str,
        _host: &str,
        _port: u16,
        _username: &str,
        _password: &str,
        _sfp_prefix: &str,
    ) -> anyhow::Result<Polled> {
        let mut g = self.cycles.lock().unwrap();
        if g.is_empty() {
            return Ok(vec![].into());
        }
        Ok(g.remove(0).into())
    }

    async fn bridge_port_roles(
        &self,
        _switch_name: &str,
        _host: &str,
        _port: u16,
        _username: &str,
        _password: &str,
    ) -> anyhow::Result<Vec<BridgePortRole>> {
        Ok(vec![])
    }
}

/// Mock clock: starts at a fixed Instant; `advance` moves it forward.
struct MockClock {
    current: Mutex<Instant>,
}

impl MockClock {
    fn new(start: Instant) -> Self {
        Self {
            current: Mutex::new(start),
        }
    }

    fn advance(&self, d: Duration) {
        let mut g = self.current.lock().unwrap();
        *g += d;
    }
}

impl Clock for MockClock {
    fn now(&self) -> Instant {
        *self.current.lock().unwrap()
    }
}

fn cfg(url: String) -> Config {
    Config {
        webhook_url: url,
        poll_interval_secs: 1,
        sfp_name_prefix: "sfp".into(),
        healthy_after_reconnect_secs: 900,
        min_link_speed_mbps: 1000,
        expected_speeds: Default::default(),
        fcs_ignore_devices: Default::default(),
        switches: vec![SwitchConfig {
            name: "config-name-fallback".into(),
            host: "10.0.0.1".into(),
            username: "admin".into(),
            password: "pw".into(),
            port: 8728,
        }],
        mesh: None,
    }
}

fn ps(name: &str, fcs: u64, running: bool) -> PortStats {
    PortStats {
        name: name.into(),
        fcs_error: fcs,
        fcs_known: true,
        running,
        sfp: name.starts_with("sfp"),
        rate: None,
        macs: Vec::new(),
    }
}

/// Copper (non-SFP) port with a negotiated rate.
fn eth(name: &str, running: bool, rate: Option<&str>) -> PortStats {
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

#[tokio::test]
async fn fcs_error_grew_still_works_with_v0_2_event_struct() {
    // Regression test for v0.1 behavior: growth still fires once.
    let server = MockServer::start().await;
    let expected = serde_json::json!({
        "event": "fcs_error_grew",
        "switch": "snv-fast-rack",
        "port": "sfp1",
        "prev_fcs": 10,
        "new_fcs": 15,
        "delta": 5,
    });
    Mock::given(method("POST"))
        .and(path("/wh"))
        .and(body_partial_json(&expected))
        .respond_with(ResponseTemplate::new(200))
        .expect(1)
        .mount(&server)
        .await;

    let url = format!("{}/wh", server.uri());
    let cfg = cfg(url.clone());
    let webhook = WebhookClient::new(url).unwrap();
    let source = Arc::new(MockSource::new(
        "snv-fast-rack",
        vec![
            vec![ps("sfp1", 10, true)],
            vec![ps("sfp1", 10, true)],
            vec![ps("sfp1", 15, true)],
            vec![ps("sfp1", 15, true)],
        ],
    ));
    let clock = MockClock::new(Instant::now());
    let mut state = State::new();
    let mut total = 0;
    for _ in 0..4 {
        total += run_cycle(&cfg, &mut state, source.clone(), &webhook, &clock)
            .await
            .fires;
    }
    assert_eq!(total, 1);
    server.verify().await;
}

#[tokio::test]
async fn full_lifecycle_disconnect_reconnect_healthy() {
    let server = MockServer::start().await;

    Mock::given(method("POST"))
        .and(path("/wh"))
        .and(body_partial_json(serde_json::json!({
            "event": "port_disconnected",
            "switch": "snv-fast-rack",
            "port": "sfp1"
        })))
        .respond_with(ResponseTemplate::new(200))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/wh"))
        .and(body_partial_json(serde_json::json!({
            "event": "port_connected",
            "switch": "snv-fast-rack",
            "port": "sfp1"
        })))
        .respond_with(ResponseTemplate::new(200))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/wh"))
        .and(body_partial_json(serde_json::json!({
            "event": "port_healthy_after_reconnect",
            "switch": "snv-fast-rack",
            "port": "sfp1"
        })))
        .respond_with(ResponseTemplate::new(200))
        .expect(1)
        .mount(&server)
        .await;

    let url = format!("{}/wh", server.uri());
    let cfg = cfg(url.clone());
    let webhook = WebhookClient::new(url).unwrap();

    // Cycle 1: up,        baseline
    // Cycle 2: down,      fires disconnected
    // Cycle 3: up,        fires connected, link_up_at = now
    // Advance clock 900s.
    // Cycle 4: up, fcs=0, fires healthy
    let source = Arc::new(MockSource::new(
        "snv-fast-rack",
        vec![
            vec![ps("sfp1", 0, true)],
            vec![ps("sfp1", 0, false)],
            vec![ps("sfp1", 0, true)],
            vec![ps("sfp1", 0, true)],
        ],
    ));
    let clock = MockClock::new(Instant::now());
    let mut state = State::new();

    run_cycle(&cfg, &mut state, source.clone(), &webhook, &clock).await; // baseline
    run_cycle(&cfg, &mut state, source.clone(), &webhook, &clock).await; // disconnected
    run_cycle(&cfg, &mut state, source.clone(), &webhook, &clock).await; // connected
    clock.advance(Duration::from_secs(900));
    run_cycle(&cfg, &mut state, source.clone(), &webhook, &clock).await; // healthy

    server.verify().await;
}

#[tokio::test]
async fn growth_during_post_reconnect_window_suppresses_healthy() {
    let server = MockServer::start().await;

    Mock::given(method("POST"))
        .and(path("/wh"))
        .and(body_partial_json(serde_json::json!({
            "event": "port_disconnected"
        })))
        .respond_with(ResponseTemplate::new(200))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/wh"))
        .and(body_partial_json(serde_json::json!({
            "event": "port_connected"
        })))
        .respond_with(ResponseTemplate::new(200))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/wh"))
        .and(body_partial_json(serde_json::json!({
            "event": "fcs_error_grew",
            "delta": 5
        })))
        .respond_with(ResponseTemplate::new(200))
        .expect(1)
        .mount(&server)
        .await;
    // Healthy MUST NOT fire — wiremock asserts via expect(0) here.
    Mock::given(method("POST"))
        .and(path("/wh"))
        .and(body_partial_json(serde_json::json!({
            "event": "port_healthy_after_reconnect"
        })))
        .respond_with(ResponseTemplate::new(200))
        .expect(0)
        .mount(&server)
        .await;

    let url = format!("{}/wh", server.uri());
    let cfg = cfg(url.clone());
    let webhook = WebhookClient::new(url).unwrap();

    let source = Arc::new(MockSource::new(
        "snv-fast-rack",
        vec![
            vec![ps("sfp1", 0, true)],
            vec![ps("sfp1", 0, false)],
            vec![ps("sfp1", 0, true)],
            vec![ps("sfp1", 5, true)], // growth at cycle 4
            vec![ps("sfp1", 5, true)],
            vec![ps("sfp1", 5, true)],
        ],
    ));
    let clock = MockClock::new(Instant::now());
    let mut state = State::new();

    run_cycle(&cfg, &mut state, source.clone(), &webhook, &clock).await; // baseline
    run_cycle(&cfg, &mut state, source.clone(), &webhook, &clock).await; // disconnected
    run_cycle(&cfg, &mut state, source.clone(), &webhook, &clock).await; // connected
    run_cycle(&cfg, &mut state, source.clone(), &webhook, &clock).await; // growth
    clock.advance(Duration::from_secs(1000));
    run_cycle(&cfg, &mut state, source.clone(), &webhook, &clock).await; // would-be healthy: suppressed
    run_cycle(&cfg, &mut state, source.clone(), &webhook, &clock).await; // still suppressed

    server.verify().await;
}

// Mirrors monitor::run's startup-summary logic without the infinite loop.
// Verifies the summary fires exactly once across 3 cycles.
#[tokio::test]
async fn startup_summary_fires_once_after_first_cycle() {
    let server = MockServer::start().await;

    Mock::given(method("POST"))
        .and(path("/wh"))
        .and(body_partial_json(serde_json::json!({
            "event": "nlsfpmon_started"
        })))
        .respond_with(ResponseTemplate::new(200))
        .expect(1)
        .mount(&server)
        .await;

    let url = format!("{}/wh", server.uri());
    let cfg = cfg(url.clone());
    let webhook = WebhookClient::new(url).unwrap();
    let source = Arc::new(MockSource::new(
        "foh1",
        vec![
            vec![ps("sfp1", 0, true)],
            vec![ps("sfp1", 0, true)],
            vec![ps("sfp1", 0, true)],
        ],
    ));
    let clock = MockClock::new(Instant::now());
    let mut state = State::new();
    let mut started = false;

    for _ in 0..3 {
        let result =
            nlsfpmon::monitor::run_cycle(&cfg, &mut state, source.clone(), &webhook, &clock).await;
        if !started {
            let text = nlsfpmon::startup::build_summary_text(&result.switches, None, &cfg);
            let event = nlsfpmon::types::Event {
                event: "nlsfpmon_started",
                switch: None,
                port: None,
                prev_fcs: None,
                new_fcs: None,
                delta: None,
                rate: None,
                expected: None,
                device: None,
                text: Some(text),
                timestamp: chrono::Utc::now().to_rfc3339(),
                ..Default::default()
            };
            if webhook.post(&event).await.is_ok() {
                started = true;
            }
        }
    }

    server.verify().await;
}

#[tokio::test]
async fn copper_port_linking_up_slow_fires_speed_low_once_and_no_link_events() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/wh"))
        .and(body_partial_json(serde_json::json!({
            "event": "port_speed_low",
            "switch": "router",
            "port": "ether1",
            "rate": "100Mbps",
            "text": "🐢 Slow link — router / ether1: 100Mbps, expected 1Gbps",
            "expected": "1Gbps"
        })))
        .respond_with(ResponseTemplate::new(200))
        .expect(1)
        .mount(&server)
        .await;
    // Copper ports never produce SFP link/FCS events.
    Mock::given(method("POST"))
        .and(path("/wh"))
        .and(body_partial_json(
            serde_json::json!({ "event": "port_connected" }),
        ))
        .respond_with(ResponseTemplate::new(200))
        .expect(0)
        .mount(&server)
        .await;

    let url = format!("{}/wh", server.uri());
    let cfg = cfg(url.clone());
    let webhook = WebhookClient::new(url).unwrap();
    let source = Arc::new(MockSource::new(
        "router",
        vec![
            vec![eth("ether1", false, None)],
            vec![eth("ether1", true, Some("100Mbps"))], // fires
            vec![eth("ether1", true, Some("100Mbps"))], // already reported
        ],
    ));
    let clock = MockClock::new(Instant::now());
    let mut state = State::new();
    let mut total = 0;
    for _ in 0..3 {
        total += run_cycle(&cfg, &mut state, source.clone(), &webhook, &clock)
            .await
            .fires;
    }
    assert_eq!(total, 1);
    server.verify().await;
}

#[tokio::test]
async fn slow_at_startup_is_baseline_then_relink_slow_fires() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/wh"))
        .and(body_partial_json(serde_json::json!({
            "event": "port_speed_low",
            "port": "ether1",
            "rate": "10Mbps"
        })))
        .respond_with(ResponseTemplate::new(200))
        .expect(1)
        .mount(&server)
        .await;

    let url = format!("{}/wh", server.uri());
    let cfg = cfg(url.clone());
    let webhook = WebhookClient::new(url).unwrap();
    let source = Arc::new(MockSource::new(
        "router",
        vec![
            vec![eth("ether1", true, Some("100Mbps"))], // baseline: no alert
            vec![eth("ether1", true, Some("100Mbps"))],
            vec![eth("ether1", false, None)],          // re-arm
            vec![eth("ether1", true, Some("10Mbps"))], // fires
        ],
    ));
    let clock = MockClock::new(Instant::now());
    let mut state = State::new();
    for _ in 0..4 {
        run_cycle(&cfg, &mut state, source.clone(), &webhook, &clock).await;
    }
    server.verify().await;
}

#[tokio::test]
async fn fast_link_never_fires_and_rate_drop_fires() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/wh"))
        .and(body_partial_json(serde_json::json!({
            "event": "port_speed_low",
            "port": "sfp-sfpplus1",
            "rate": "100Mbps"
        })))
        .respond_with(ResponseTemplate::new(200))
        .expect(1)
        .mount(&server)
        .await;

    let url = format!("{}/wh", server.uri());
    let cfg = cfg(url.clone());
    let webhook = WebhookClient::new(url).unwrap();
    let sfp = |rate: &str| PortStats {
        name: "sfp-sfpplus1".into(),
        fcs_error: 0,
        fcs_known: true,
        running: true,
        sfp: true,
        rate: Some(rate.into()),
        macs: Vec::new(),
    };
    let source = Arc::new(MockSource::new(
        "sw",
        vec![
            vec![sfp("10Gbps"), eth("ether2", true, Some("1Gbps"))],
            vec![sfp("10Gbps"), eth("ether2", true, Some("2.5Gbps"))],
            vec![sfp("100Mbps"), eth("ether2", true, Some("1Gbps"))], // SFP drops: fires
        ],
    ));
    let clock = MockClock::new(Instant::now());
    let mut state = State::new();
    for _ in 0..3 {
        run_cycle(&cfg, &mut state, source.clone(), &webhook, &clock).await;
    }
    server.verify().await;
}

#[tokio::test]
async fn speed_alert_retried_after_webhook_5xx() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/wh"))
        .and(body_partial_json(
            serde_json::json!({ "event": "port_speed_low" }),
        ))
        .respond_with(ResponseTemplate::new(503))
        .up_to_n_times(1)
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/wh"))
        .and(body_partial_json(
            serde_json::json!({ "event": "port_speed_low" }),
        ))
        .respond_with(ResponseTemplate::new(200))
        .expect(1)
        .mount(&server)
        .await;

    let url = format!("{}/wh", server.uri());
    let cfg = cfg(url.clone());
    let webhook = WebhookClient::new(url).unwrap();
    let source = Arc::new(MockSource::new(
        "router",
        vec![
            vec![eth("ether1", false, None)],
            vec![eth("ether1", true, Some("100Mbps"))], // 503: not committed
            vec![eth("ether1", true, Some("100Mbps"))], // retried: 200
            vec![eth("ether1", true, Some("100Mbps"))], // nothing more
        ],
    ));
    let clock = MockClock::new(Instant::now());
    let mut state = State::new();
    let mut total = 0;
    for _ in 0..4 {
        total += run_cycle(&cfg, &mut state, source.clone(), &webhook, &clock)
            .await
            .fires;
    }
    assert_eq!(total, 1);
    server.verify().await;
}

#[tokio::test]
async fn slow_port_with_unknown_rate_on_first_cycle_still_alerts_later() {
    // Rate fetch failed on the very first cycle (port not in startup summary).
    // When the rate shows up later as slow, the alert must fire — no silent baseline.
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/wh"))
        .and(body_partial_json(serde_json::json!({
            "event": "port_speed_low",
            "port": "ether1",
            "rate": "100Mbps"
        })))
        .respond_with(ResponseTemplate::new(200))
        .expect(1)
        .mount(&server)
        .await;

    let url = format!("{}/wh", server.uri());
    let cfg = cfg(url.clone());
    let webhook = WebhookClient::new(url).unwrap();
    let source = Arc::new(MockSource::new(
        "router",
        vec![
            vec![eth("ether1", true, None)],            // rate unknown at startup
            vec![eth("ether1", true, Some("100Mbps"))], // must fire
            vec![eth("ether1", true, Some("100Mbps"))],
        ],
    ));
    let clock = MockClock::new(Instant::now());
    let mut state = State::new();
    for _ in 0..3 {
        run_cycle(&cfg, &mut state, source.clone(), &webhook, &clock).await;
    }
    server.verify().await;
}

/// Source scripted per cycle: identity result and poll result (None = poll error).
struct ScriptedSource {
    identities: Mutex<Vec<Option<String>>>,
    polls: Mutex<Vec<Option<Vec<PortStats>>>>,
}

impl ScriptedSource {
    fn new(identities: Vec<Option<&str>>, polls: Vec<Option<Vec<PortStats>>>) -> Self {
        Self {
            identities: Mutex::new(
                identities
                    .into_iter()
                    .map(|i| i.map(String::from))
                    .collect(),
            ),
            polls: Mutex::new(polls),
        }
    }
}

#[async_trait]
impl PortStatsSource for ScriptedSource {
    async fn fetch_identity(
        &self,
        _host: &str,
        _port: u16,
        _username: &str,
        _password: &str,
    ) -> anyhow::Result<String> {
        match self.identities.lock().unwrap().remove(0) {
            Some(id) => Ok(id),
            None => Err(anyhow::anyhow!("identity timeout")),
        }
    }

    async fn poll(
        &self,
        _switch_name: &str,
        _host: &str,
        _port: u16,
        _username: &str,
        _password: &str,
        _sfp_prefix: &str,
    ) -> anyhow::Result<Polled> {
        match self.polls.lock().unwrap().remove(0) {
            Some(p) => Ok(p.into()),
            None => Err(anyhow::anyhow!("connect timeout")),
        }
    }

    async fn bridge_port_roles(
        &self,
        _switch_name: &str,
        _host: &str,
        _port: u16,
        _username: &str,
        _password: &str,
    ) -> anyhow::Result<Vec<BridgePortRole>> {
        Ok(vec![])
    }
}

#[tokio::test]
async fn identity_lookup_failure_does_not_cause_spurious_speed_alert() {
    // Port slow since startup (baselined). One identity failure must not make it look new.
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/wh"))
        .and(body_partial_json(
            serde_json::json!({ "event": "port_speed_low" }),
        ))
        .respond_with(ResponseTemplate::new(200))
        .expect(0)
        .mount(&server)
        .await;

    let url = format!("{}/wh", server.uri());
    let cfg = cfg(url.clone());
    let webhook = WebhookClient::new(url).unwrap();
    let slow = || Some(vec![eth("ether1", true, Some("100Mbps"))]);
    let source = Arc::new(ScriptedSource::new(
        vec![Some("router"), None, Some("router")],
        vec![slow(), slow(), slow()],
    ));
    let clock = MockClock::new(Instant::now());
    let mut state = State::new();
    for _ in 0..3 {
        run_cycle(&cfg, &mut state, source.clone(), &webhook, &clock).await;
    }
    server.verify().await;
}

#[tokio::test]
async fn switch_unreachable_at_startup_then_slow_port_alerts() {
    // Not in the startup summary (unreachable), so the slow port must alert once reachable.
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/wh"))
        .and(body_partial_json(serde_json::json!({
            "event": "port_speed_low",
            "port": "ether1"
        })))
        .respond_with(ResponseTemplate::new(200))
        .expect(1)
        .mount(&server)
        .await;

    let url = format!("{}/wh", server.uri());
    let cfg = cfg(url.clone());
    let webhook = WebhookClient::new(url).unwrap();
    let source = Arc::new(ScriptedSource::new(
        vec![Some("router"), Some("router"), Some("router")],
        vec![
            None,
            Some(vec![eth("ether1", true, Some("100Mbps"))]),
            Some(vec![eth("ether1", true, Some("100Mbps"))]),
        ],
    ));
    let clock = MockClock::new(Instant::now());
    let mut state = State::new();
    for _ in 0..3 {
        run_cycle(&cfg, &mut state, source.clone(), &webhook, &clock).await;
    }
    server.verify().await;
}

#[tokio::test]
async fn sfp_slow_link_up_fires_connected_and_speed_low_same_cycle() {
    let server = MockServer::start().await;
    for event in ["port_connected", "port_speed_low"] {
        Mock::given(method("POST"))
            .and(path("/wh"))
            .and(body_partial_json(serde_json::json!({
                "event": event,
                "port": "sfp1"
            })))
            .respond_with(ResponseTemplate::new(200))
            .expect(1)
            .mount(&server)
            .await;
    }

    let url = format!("{}/wh", server.uri());
    let cfg = cfg(url.clone());
    let webhook = WebhookClient::new(url).unwrap();
    let mut up = ps("sfp1", 0, true);
    up.rate = Some("100Mbps".into());
    let source = Arc::new(MockSource::new(
        "sw",
        vec![vec![ps("sfp1", 0, false)], vec![up.clone()], vec![up]],
    ));
    let clock = MockClock::new(Instant::now());
    let mut state = State::new();
    let mut total = 0;
    for _ in 0..3 {
        total += run_cycle(&cfg, &mut state, source.clone(), &webhook, &clock)
            .await
            .fires;
    }
    assert_eq!(total, 2);
    server.verify().await;
}

#[tokio::test]
async fn identity_lookup_failure_does_not_cause_spurious_sfp_events() {
    let server = MockServer::start().await;
    for event in ["port_connected", "port_disconnected", "port_speed_low"] {
        Mock::given(method("POST"))
            .and(path("/wh"))
            .and(body_partial_json(serde_json::json!({ "event": event })))
            .respond_with(ResponseTemplate::new(200))
            .expect(0)
            .mount(&server)
            .await;
    }

    let url = format!("{}/wh", server.uri());
    let cfg = cfg(url.clone());
    let webhook = WebhookClient::new(url).unwrap();
    let up = || {
        let mut p = ps("sfp1", 0, true);
        p.rate = Some("100Mbps".into());
        Some(vec![p])
    };
    let source = Arc::new(ScriptedSource::new(
        vec![Some("sw"), None, Some("sw")],
        vec![up(), up(), up()],
    ));
    let clock = MockClock::new(Instant::now());
    let mut state = State::new();
    for _ in 0..3 {
        run_cycle(&cfg, &mut state, source.clone(), &webhook, &clock).await;
    }
    server.verify().await;
}

fn cfg_with_expectations(url: String) -> Config {
    let mut c = cfg(url);
    let yaml = r#"
devices:
  "AA:AA:AA:AA:AA:25": { mbps: 2500, name: stream-snv }
  "AA:AA:AA:AA:AA:10": { mbps: 100, name: dante-card }
ports:
  - { switch: config-name-fallback, port: sfp-sfpplus1, mbps: 10000, name: trunk }
"#;
    c.expected_speeds = serde_yaml::from_str(yaml).unwrap();
    c
}

fn dev(name: &str, running: bool, rate: Option<&str>, macs: &[&str]) -> PortStats {
    let mut p = eth(name, running, rate);
    p.macs = macs.iter().map(|m| m.to_string()).collect();
    p
}

#[tokio::test]
async fn device_expected_2_5g_linking_at_1g_fires_with_expectation() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/wh"))
        .and(body_partial_json(serde_json::json!({
            "event": "port_speed_low",
            "port": "ether4",
            "rate": "1Gbps",
            "expected": "2.5Gbps",
            "device": "stream-snv",
            "text": "🐢 Slow link — sw / ether4 (stream-snv): 1Gbps, expected 2.5Gbps"
        })))
        .respond_with(ResponseTemplate::new(200))
        .expect(1)
        .mount(&server)
        .await;

    let url = format!("{}/wh", server.uri());
    let cfg = cfg_with_expectations(url.clone());
    let webhook = WebhookClient::new(url).unwrap();
    let m = ["AA:AA:AA:AA:AA:25"];
    let source = Arc::new(MockSource::new(
        "sw",
        vec![
            vec![dev("ether4", true, Some("2.5Gbps"), &m)], // fine
            vec![dev("ether4", false, None, &[])],
            vec![dev("ether4", true, Some("1Gbps"), &m)], // fires
            vec![dev("ether4", true, Some("1Gbps"), &m)],
        ],
    ));
    let clock = MockClock::new(Instant::now());
    let mut state = State::new();
    for _ in 0..4 {
        run_cycle(&cfg, &mut state, source.clone(), &webhook, &clock).await;
    }
    server.verify().await;
}

#[tokio::test]
async fn allowed_100m_device_never_fires_even_when_mac_ages_out() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/wh"))
        .and(body_partial_json(
            serde_json::json!({ "event": "port_speed_low" }),
        ))
        .respond_with(ResponseTemplate::new(200))
        .expect(0)
        .mount(&server)
        .await;

    let url = format!("{}/wh", server.uri());
    let cfg = cfg_with_expectations(url.clone());
    let webhook = WebhookClient::new(url).unwrap();
    let m = ["AA:AA:AA:AA:AA:10"];
    let source = Arc::new(MockSource::new(
        "router",
        vec![
            vec![dev("ether5", false, None, &[])],
            vec![dev("ether5", true, Some("100Mbps"), &m)], // allowed
            vec![dev("ether5", true, Some("100Mbps"), &[])], // MAC aged out: keep 100M expectation
            vec![dev("ether5", true, Some("100Mbps"), &m)],
            vec![dev("ether5", false, None, &[])],
            vec![dev("ether5", true, Some("100Mbps"), &m)], // moved/replugged: still allowed
        ],
    ));
    let clock = MockClock::new(Instant::now());
    let mut state = State::new();
    for _ in 0..6 {
        run_cycle(&cfg, &mut state, source.clone(), &webhook, &clock).await;
    }
    server.verify().await;
}

#[tokio::test]
async fn slow_device_alert_not_repeated_when_mac_ages_out_and_returns() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/wh"))
        .and(body_partial_json(
            serde_json::json!({ "event": "port_speed_low" }),
        ))
        .respond_with(ResponseTemplate::new(200))
        .expect(1)
        .mount(&server)
        .await;

    let url = format!("{}/wh", server.uri());
    let cfg = cfg_with_expectations(url.clone());
    let webhook = WebhookClient::new(url).unwrap();
    let m = ["AA:AA:AA:AA:AA:25"];
    let source = Arc::new(MockSource::new(
        "sw",
        vec![
            vec![dev("ether1", false, None, &[])],
            vec![dev("ether1", true, Some("1Gbps"), &m)], // fires (expected 2.5G)
            vec![dev("ether1", true, Some("1Gbps"), &[])], // aged out: stays slow, no flap
            vec![dev("ether1", true, Some("1Gbps"), &m)], // back: no second alert
        ],
    ));
    let clock = MockClock::new(Instant::now());
    let mut state = State::new();
    for _ in 0..4 {
        run_cycle(&cfg, &mut state, source.clone(), &webhook, &clock).await;
    }
    server.verify().await;
}

#[tokio::test]
async fn trunk_port_rule_10g_linking_at_1g_fires() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/wh"))
        .and(body_partial_json(serde_json::json!({
            "event": "port_speed_low",
            "port": "sfp-sfpplus1",
            "expected": "10Gbps",
            "device": "trunk"
        })))
        .respond_with(ResponseTemplate::new(200))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/wh"))
        .and(body_partial_json(
            serde_json::json!({ "event": "port_connected" }),
        ))
        .respond_with(ResponseTemplate::new(200))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/wh"))
        .and(body_partial_json(
            serde_json::json!({ "event": "port_disconnected" }),
        ))
        .respond_with(ResponseTemplate::new(200))
        .mount(&server)
        .await;

    let url = format!("{}/wh", server.uri());
    let cfg = cfg_with_expectations(url.clone());
    let webhook = WebhookClient::new(url).unwrap();
    let trunk = |running: bool, rate: Option<&str>| PortStats {
        name: "sfp-sfpplus1".into(),
        fcs_error: 0,
        fcs_known: true,
        running,
        sfp: true,
        rate: rate.map(String::from),
        macs: vec!["01:01:01:01:01:01".into(), "02:02:02:02:02:02".into()],
    };
    let source = Arc::new(MockSource::new(
        "sw",
        vec![
            vec![trunk(true, Some("10Gbps"))],
            vec![trunk(false, None)],
            vec![trunk(true, Some("1Gbps"))], // fires
        ],
    ));
    let clock = MockClock::new(Instant::now());
    let mut state = State::new();
    for _ in 0..3 {
        run_cycle(&cfg, &mut state, source.clone(), &webhook, &clock).await;
    }
    server.verify().await;
}

// Review of PR #11: a listed 100M device replugged is polled before its MAC is learned.
#[tokio::test]
async fn allowed_100m_device_replugged_before_mac_learned_does_not_fire() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/wh"))
        .and(body_partial_json(
            serde_json::json!({ "event": "port_speed_low" }),
        ))
        .respond_with(ResponseTemplate::new(200))
        .expect(0)
        .mount(&server)
        .await;

    let url = format!("{}/wh", server.uri());
    let cfg = cfg_with_expectations(url.clone());
    let webhook = WebhookClient::new(url).unwrap();
    let m = ["AA:AA:AA:AA:AA:10"];
    let source = Arc::new(MockSource::new(
        "router",
        vec![
            vec![dev("ether3", false, None, &[])],
            vec![dev("ether3", true, Some("100Mbps"), &[])], // link up, MAC not yet learned
            vec![dev("ether3", true, Some("100Mbps"), &m)],
            vec![dev("ether3", true, Some("100Mbps"), &m)],
        ],
    ));
    let clock = MockClock::new(Instant::now());
    let mut state = State::new();
    for _ in 0..4 {
        run_cycle(&cfg, &mut state, source.clone(), &webhook, &clock).await;
    }
    server.verify().await;
}

// The replug grace is bounded: a slow device whose MAC never shows up still alerts.
#[tokio::test]
async fn slow_link_without_any_mac_still_fires_after_grace() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/wh"))
        .and(body_partial_json(
            serde_json::json!({ "event": "port_speed_low", "port": "ether3" }),
        ))
        .respond_with(ResponseTemplate::new(200))
        .expect(1)
        .mount(&server)
        .await;

    let url = format!("{}/wh", server.uri());
    let cfg = cfg_with_expectations(url.clone());
    let webhook = WebhookClient::new(url).unwrap();
    let source = Arc::new(MockSource::new(
        "router",
        vec![
            vec![dev("ether3", false, None, &[])],
            vec![dev("ether3", true, Some("100Mbps"), &[])],
            vec![dev("ether3", true, Some("100Mbps"), &[])],
            vec![dev("ether3", true, Some("100Mbps"), &[])],
            vec![dev("ether3", true, Some("100Mbps"), &[])],
            vec![dev("ether3", true, Some("100Mbps"), &[])],
            vec![dev("ether3", true, Some("100Mbps"), &[])],
            vec![dev("ether3", true, Some("100Mbps"), &[])],
        ],
    ));
    let clock = MockClock::new(Instant::now());
    let mut state = State::new();
    for _ in 0..8 {
        run_cycle(&cfg, &mut state, source.clone(), &webhook, &clock).await;
    }
    server.verify().await;
}

// Review of PR #11: a failed post must not forget the device expectation.
#[tokio::test]
async fn device_expectation_survives_failed_post_and_retry_fires() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/wh"))
        .respond_with(ResponseTemplate::new(503))
        .up_to_n_times(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/wh"))
        .and(body_partial_json(serde_json::json!({
            "event": "port_speed_low",
            "expected": "2.5Gbps",
            "device": "stream-snv"
        })))
        .respond_with(ResponseTemplate::new(200))
        .expect(1)
        .mount(&server)
        .await;

    let url = format!("{}/wh", server.uri());
    let cfg = cfg_with_expectations(url.clone());
    let webhook = WebhookClient::new(url).unwrap();
    let m = ["AA:AA:AA:AA:AA:25"];
    let source = Arc::new(MockSource::new(
        "sw",
        vec![
            vec![dev("ether1", false, None, &[])],
            vec![dev("ether1", true, Some("1Gbps"), &m)], // fires, 503
            vec![dev("ether1", true, Some("1Gbps"), &[])], // MAC gone: retry with 2.5G
        ],
    ));
    let clock = MockClock::new(Instant::now());
    let mut state = State::new();
    for _ in 0..3 {
        run_cycle(&cfg, &mut state, source.clone(), &webhook, &clock).await;
    }
    server.verify().await;
}

// Review of PR #11: a second MAC appearing next to the device must not re-arm the alert.
#[tokio::test]
async fn second_mac_next_to_device_does_not_repeat_alert() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/wh"))
        .and(body_partial_json(
            serde_json::json!({ "event": "port_speed_low" }),
        ))
        .respond_with(ResponseTemplate::new(200))
        .expect(1)
        .mount(&server)
        .await;

    let url = format!("{}/wh", server.uri());
    let cfg = cfg_with_expectations(url.clone());
    let webhook = WebhookClient::new(url).unwrap();
    let m = ["AA:AA:AA:AA:AA:25"];
    let m2 = ["AA:AA:AA:AA:AA:25", "DD:DD:DD:DD:DD:DD"];
    let source = Arc::new(MockSource::new(
        "sw",
        vec![
            vec![dev("ether1", false, None, &[])],
            vec![dev("ether1", true, Some("1Gbps"), &m)], // fires
            vec![dev("ether1", true, Some("1Gbps"), &m2)],
            vec![dev("ether1", true, Some("1Gbps"), &m)],
            vec![dev("ether1", true, Some("1Gbps"), &m2)],
            vec![dev("ether1", true, Some("1Gbps"), &m)],
        ],
    ));
    let clock = MockClock::new(Instant::now());
    let mut state = State::new();
    for _ in 0..6 {
        run_cycle(&cfg, &mut state, source.clone(), &webhook, &clock).await;
    }
    server.verify().await;
}

// Re-review of PR #11: the MAC grace is per link-up — a link drop must reset it.
#[tokio::test]
async fn mac_grace_resets_after_link_down() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/wh"))
        .and(body_partial_json(
            serde_json::json!({ "event": "port_speed_low" }),
        ))
        .respond_with(ResponseTemplate::new(200))
        .expect(1)
        .mount(&server)
        .await;

    let url = format!("{}/wh", server.uri());
    let cfg = cfg_with_expectations(url.clone());
    let webhook = WebhookClient::new(url).unwrap();
    let dante = ["AA:AA:AA:AA:AA:10"];
    let source = Arc::new(MockSource::new(
        "router",
        vec![
            vec![dev("ether3", false, None, &[])],
            vec![dev("ether3", true, Some("100Mbps"), &[])], // deferred 1
            vec![dev("ether3", true, Some("100Mbps"), &[])], // deferred 2
            vec![dev("ether3", true, Some("100Mbps"), &[])], // deferred 3
            vec![dev("ether3", true, Some("100Mbps"), &[])], // deferred 4
            vec![dev("ether3", true, Some("100Mbps"), &[])], // deferred 5
            vec![dev("ether3", true, Some("100Mbps"), &[])], // fires (grace used up)
            vec![dev("ether3", false, None, &[])],           // unplugged: grace resets
            vec![dev("ether3", true, Some("100Mbps"), &[])], // allowed device, MAC not yet learned
            vec![dev("ether3", true, Some("100Mbps"), &dante)],
        ],
    ));
    let clock = MockClock::new(Instant::now());
    let mut state = State::new();
    for _ in 0..10 {
        run_cycle(&cfg, &mut state, source.clone(), &webhook, &clock).await;
    }
    server.verify().await;
}

/// Source with one idle ethernet port, scripted bridge port roles per cycle (None = fetch error).
struct StpSource {
    roles: Mutex<Vec<Option<Vec<BridgePortRole>>>>,
}

#[async_trait]
impl PortStatsSource for StpSource {
    async fn fetch_identity(
        &self,
        _host: &str,
        _port: u16,
        _username: &str,
        _password: &str,
    ) -> anyhow::Result<String> {
        Ok("router".into())
    }

    async fn poll(
        &self,
        _switch_name: &str,
        _host: &str,
        _port: u16,
        _username: &str,
        _password: &str,
        _sfp_prefix: &str,
    ) -> anyhow::Result<Polled> {
        Ok(vec![eth("ether99", false, None)].into())
    }

    async fn bridge_port_roles(
        &self,
        _switch_name: &str,
        _host: &str,
        _port: u16,
        _username: &str,
        _password: &str,
    ) -> anyhow::Result<Vec<BridgePortRole>> {
        match self.roles.lock().unwrap().remove(0) {
            Some(r) => Ok(r),
            None => Err(anyhow::anyhow!("bridge monitor trap")),
        }
    }
}

fn bp(interface: &str, role: Option<&str>) -> BridgePortRole {
    BridgePortRole {
        interface: interface.into(),
        role: role.map(String::from),
    }
}

#[tokio::test]
async fn stp_port_turning_alternate_fires_blocked_once_then_unblocked() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/wh"))
        .and(body_partial_json(serde_json::json!({
            "event": "port_blocked",
            "switch": "router",
            "port": "sfp-sfpplus1 FOH1 audio",
            "role": "alternate-port",
            "text": "⛔ Blocked port — router / sfp-sfpplus1 FOH1 audio: role alternate-port"
        })))
        .respond_with(ResponseTemplate::new(200))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/wh"))
        .and(body_partial_json(serde_json::json!({
            "event": "port_unblocked",
            "switch": "router",
            "port": "sfp-sfpplus1 FOH1 audio",
            "role": "designated-port"
        })))
        .respond_with(ResponseTemplate::new(200))
        .expect(1)
        .mount(&server)
        .await;

    let url = format!("{}/wh", server.uri());
    let cfg = cfg(url.clone());
    let webhook = WebhookClient::new(url).unwrap();
    let port = "sfp-sfpplus1 FOH1 audio";
    let source = Arc::new(StpSource {
        roles: Mutex::new(vec![
            Some(vec![
                bp(port, Some("designated-port")),
                bp("ether2", Some("alternate-port")),
            ]), // baseline
            Some(vec![
                bp(port, Some("alternate-port")),
                bp("ether2", Some("alternate-port")),
            ]), // blocked
            Some(vec![bp(port, Some("alternate-port")), bp("ether2", None)]), // still blocked
            None,                                                             // fetch error
            Some(vec![bp(port, None)]),                                       // inactive: unknown
            Some(vec![bp(port, Some("designated-port"))]),                    // unblocked
        ]),
    });
    let clock = MockClock::new(Instant::now());
    let mut state = State::new();
    let mut fires = 0;
    for _ in 0..6 {
        let r = run_cycle(&cfg, &mut state, source.clone(), &webhook, &clock).await;
        fires += r.fires;
    }
    assert_eq!(fires, 2);
    server.verify().await;
}

#[tokio::test]
async fn stp_port_blocked_at_startup_is_baseline_and_listed_in_summary() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/wh"))
        .respond_with(ResponseTemplate::new(200))
        .expect(0)
        .mount(&server)
        .await;
    let url = format!("{}/wh", server.uri());
    let cfg = cfg(url.clone());
    let webhook = WebhookClient::new(url).unwrap();
    let source = Arc::new(StpSource {
        roles: Mutex::new(vec![
            Some(vec![bp("ether7", Some("backup-port"))]),
            Some(vec![bp("ether7", Some("backup-port"))]),
        ]),
    });
    let clock = MockClock::new(Instant::now());
    let mut state = State::new();
    let first = run_cycle(&cfg, &mut state, source.clone(), &webhook, &clock).await;
    run_cycle(&cfg, &mut state, source.clone(), &webhook, &clock).await;
    let text = nlsfpmon::startup::build_summary_text(&first.switches, None, &cfg);
    assert!(text.contains("⛔ Blocked ports (STP)"), "{}", text);
    assert!(
        text.contains("router / ether7: role backup-port"),
        "{}",
        text
    );
    server.verify().await;
}

#[tokio::test]
async fn stp_port_first_seen_blocked_after_startup_fires() {
    // Fetch failed at startup (not in the summary), so a blocked port seen later must alert.
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/wh"))
        .and(body_partial_json(
            serde_json::json!({ "event": "port_blocked", "port": "ether3" }),
        ))
        .respond_with(ResponseTemplate::new(200))
        .expect(1)
        .mount(&server)
        .await;
    let url = format!("{}/wh", server.uri());
    let cfg = cfg(url.clone());
    let webhook = WebhookClient::new(url).unwrap();
    let source = Arc::new(StpSource {
        roles: Mutex::new(vec![None, Some(vec![bp("ether3", Some("alternate-port"))])]),
    });
    let clock = MockClock::new(Instant::now());
    let mut state = State::new();
    let first = run_cycle(&cfg, &mut state, source.clone(), &webhook, &clock).await;
    assert!(first.switches[0].bridge_error.is_some());
    run_cycle(&cfg, &mut state, source.clone(), &webhook, &clock).await;
    server.verify().await;
}

/// Copper port with an FCS counter.
fn eth_fcs(name: &str, fcs: u64, running: bool) -> PortStats {
    let mut p = eth(name, running, None);
    p.fcs_error = fcs;
    p
}

#[tokio::test]
async fn ethernet_fcs_growth_alerts_without_link_up_down_alerts() {
    // #15: FCS growth is checked on every port; link up/down + healthy alerts stay
    // SFP-only (laptops plug in and out of ethernet ports all day).
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/wh"))
        .and(body_partial_json(serde_json::json!({
            "event": "fcs_error_grew",
            "switch": "snv-fast-rack",
            "port": "ether7",
            "prev_fcs": 1571,
            "new_fcs": 1580,
            "delta": 9,
        })))
        .respond_with(ResponseTemplate::new(200))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/wh"))
        .respond_with(ResponseTemplate::new(200))
        .expect(0)
        .mount(&server)
        .await;

    let url = format!("{}/wh", server.uri());
    let cfg = cfg(url.clone());
    let webhook = WebhookClient::new(url).unwrap();
    let source = Arc::new(MockSource::new(
        "snv-fast-rack",
        vec![
            vec![eth_fcs("ether7", 1571, true)],  // baseline
            vec![eth_fcs("ether7", 1571, false)], // unplugged: no alert
            vec![eth_fcs("ether7", 1571, true)],  // plugged back: no alert
            vec![eth_fcs("ether7", 1580, true)],  // growth: alert
            vec![eth_fcs("ether7", 1580, true)],
            vec![eth_fcs("ether7", 3, true)], // counter reset: re-baseline, no alert
            vec![eth_fcs("ether7", 3, true)],
        ],
    ));
    let clock = MockClock::new(Instant::now());
    let mut state = State::new();
    let mut total = 0;
    for _ in 0..7 {
        clock.advance(Duration::from_secs(1000));
        total += run_cycle(&cfg, &mut state, source.clone(), &webhook, &clock)
            .await
            .fires;
    }
    assert_eq!(total, 1);
    server.verify().await;
}

#[tokio::test]
async fn ethernet_without_fcs_counter_never_alerts() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200))
        .expect(0)
        .mount(&server)
        .await;
    let url = format!("{}/wh", server.uri());
    let cfg = cfg(url.clone());
    let webhook = WebhookClient::new(url).unwrap();
    let mut unknown = eth_fcs("ether2", 0, true);
    unknown.fcs_known = false;
    let source = Arc::new(MockSource::new(
        "snv-fast-rack",
        vec![
            vec![unknown],
            vec![eth_fcs("ether2", 40, true)],
            vec![eth_fcs("ether2", 40, true)],
        ],
    ));
    let clock = MockClock::new(Instant::now());
    let mut state = State::new();
    for _ in 0..3 {
        run_cycle(&cfg, &mut state, source.clone(), &webhook, &clock).await;
    }
    server.verify().await;
}

/// Runs `cycles` against a webhook that answers `statuses` in order, then 200, and returns
/// the `event`/`text` pairs of every speed post it received (failed ones included).
async fn speed_posts(
    cfg_of: fn(String) -> Config,
    cycles: Vec<Vec<PortStats>>,
    statuses: &[u16],
) -> Vec<(String, String)> {
    let server = MockServer::start().await;
    let answers: Arc<Mutex<Vec<u16>>> = Arc::new(Mutex::new(statuses.to_vec()));
    Mock::given(method("POST"))
        .respond_with(move |_: &wiremock::Request| {
            let mut a = answers.lock().unwrap();
            let status = if a.is_empty() { 200 } else { a.remove(0) };
            ResponseTemplate::new(status)
        })
        .mount(&server)
        .await;
    let url = format!("{}/wh", server.uri());
    let cfg = cfg_of(url.clone());
    let webhook = WebhookClient::new(url).unwrap();
    let n = cycles.len();
    let source = Arc::new(MockSource::new("sw", cycles));
    let clock = MockClock::new(Instant::now());
    let mut state = State::new();
    for _ in 0..n {
        run_cycle(&cfg, &mut state, source.clone(), &webhook, &clock).await;
    }
    server
        .received_requests()
        .await
        .unwrap()
        .iter()
        .map(|r| serde_json::from_slice::<serde_json::Value>(&r.body).unwrap())
        .filter(|v| v["event"].as_str().unwrap_or("").starts_with("port_speed"))
        .map(|v| {
            (
                v["event"].as_str().unwrap().to_string(),
                v["text"].as_str().unwrap_or("").to_string(),
            )
        })
        .collect()
}

fn names(posts: &[(String, String)]) -> Vec<&str> {
    posts.iter().map(|(e, _)| e.as_str()).collect()
}

#[tokio::test]
async fn slow_link_back_at_expected_speed_tells_it_once() {
    let m = ["AA:AA:AA:AA:AA:25"];
    let posts = speed_posts(
        cfg_with_expectations,
        vec![
            vec![dev("ether3", true, Some("2.5Gbps"), &m)],
            vec![dev("ether3", true, Some("10Mbps"), &m)], // slow alert
            vec![dev("ether3", true, Some("2.5Gbps"), &m)], // back: told
            vec![dev("ether3", true, Some("2.5Gbps"), &m)],
        ],
        &[],
    )
    .await;
    assert_eq!(names(&posts), ["port_speed_low", "port_speed_ok"]);
    assert_eq!(
        posts[1].1,
        "✅ Link speed OK again — sw / ether3 (stream-snv): 2.5Gbps, expected 2.5Gbps"
    );
}

#[tokio::test]
async fn slow_link_replugged_at_expected_speed_tells_it() {
    let posts = speed_posts(
        cfg,
        vec![
            vec![eth("ether1", true, Some("1Gbps"))],
            vec![eth("ether1", true, Some("100Mbps"))], // slow alert
            vec![eth("ether1", false, None)],
            vec![eth("ether1", true, Some("1Gbps"))], // back: told
            vec![eth("ether1", false, None)],
            vec![eth("ether1", true, Some("1Gbps"))], // nothing new
        ],
        &[],
    )
    .await;
    assert_eq!(names(&posts), ["port_speed_low", "port_speed_ok"]);
}

#[tokio::test]
async fn slow_link_listed_at_startup_tells_when_back() {
    let posts = speed_posts(
        cfg,
        vec![
            vec![eth("ether1", true, Some("100Mbps"))], // baseline, in the summary
            vec![eth("ether1", true, Some("1Gbps"))],   // back: told
        ],
        &[],
    )
    .await;
    assert_eq!(names(&posts), ["port_speed_ok"]);
}

#[tokio::test]
async fn link_never_slow_never_tells_ok() {
    let posts = speed_posts(
        cfg,
        vec![
            vec![eth("ether1", true, Some("1Gbps"))],
            vec![eth("ether1", false, None)],
            vec![eth("ether1", true, Some("1Gbps"))],
            vec![eth("ether1", true, Some("2.5Gbps"))],
        ],
        &[],
    )
    .await;
    assert!(posts.is_empty(), "{:?}", posts);
}

#[tokio::test]
async fn no_ok_before_the_device_mac_is_learned_again() {
    let m = ["AA:AA:AA:AA:AA:25"];
    let posts = speed_posts(
        cfg_with_expectations,
        vec![
            vec![dev("ether4", true, Some("2.5Gbps"), &m)],
            vec![dev("ether4", true, Some("1Gbps"), &m)], // slow alert
            vec![dev("ether4", false, None, &[])],
            vec![dev("ether4", true, Some("1Gbps"), &[])], // no MAC yet: 1G may still be slow
        ],
        &[],
    )
    .await;
    assert_eq!(names(&posts), ["port_speed_low"]);
}

#[tokio::test]
async fn speed_ok_is_retried_after_webhook_503() {
    let posts = speed_posts(
        cfg,
        vec![
            vec![eth("ether1", true, Some("1Gbps"))],
            vec![eth("ether1", true, Some("100Mbps"))], // slow alert (200)
            vec![eth("ether1", true, Some("1Gbps"))],   // ok: 503
            vec![eth("ether1", true, Some("1Gbps"))],   // ok: retried, 200
            vec![eth("ether1", true, Some("1Gbps"))],   // nothing more
        ],
        &[200, 503], // slow alert, first ok
    )
    .await;
    assert_eq!(
        names(&posts),
        ["port_speed_low", "port_speed_ok", "port_speed_ok"]
    );
}

#[tokio::test]
async fn other_mac_at_the_same_slow_rate_is_not_reported_ok() {
    let m = ["AA:AA:AA:AA:AA:25"];
    let other = ["BB:BB:BB:BB:BB:01"];
    let posts = speed_posts(
        cfg_with_expectations,
        vec![
            vec![dev("ether4", true, Some("2.5Gbps"), &m)],
            vec![dev("ether4", true, Some("1Gbps"), &m)], // slow alert
            vec![dev("ether4", true, Some("1Gbps"), &other)], // unlisted MAC: still not OK
            vec![dev("ether4", true, Some("1Gbps"), &m)],
        ],
        &[],
    )
    .await;
    assert!(!names(&posts).contains(&"port_speed_ok"), "{:?}", posts);
}

#[tokio::test]
async fn device_back_at_full_speed_without_a_learned_mac_is_reported_ok() {
    let m = ["AA:AA:AA:AA:AA:25"];
    let posts = speed_posts(
        cfg_with_expectations,
        vec![
            vec![dev("ether4", true, Some("2.5Gbps"), &m)],
            vec![dev("ether4", true, Some("1Gbps"), &m)], // slow alert
            vec![dev("ether4", false, None, &[])],
            vec![dev("ether4", true, Some("2.5Gbps"), &[])], // quiet device, no MAC: 2.5G is OK
        ],
        &[],
    )
    .await;
    assert_eq!(names(&posts), ["port_speed_low", "port_speed_ok"]);
}

#[tokio::test]
async fn slower_device_after_a_replug_is_reported_ok_at_its_own_speed() {
    let m = ["AA:AA:AA:AA:AA:25"];
    let other = ["BB:BB:BB:BB:BB:01"];
    let posts = speed_posts(
        cfg_with_expectations,
        vec![
            vec![dev("ether4", true, Some("2.5Gbps"), &m)],
            vec![dev("ether4", true, Some("1Gbps"), &m)], // slow alert, expected 2.5G
            vec![dev("ether4", false, None, &[])],
            vec![dev("ether4", true, Some("1Gbps"), &other)], // another 1G device: OK at 1G
            vec![dev("ether4", true, Some("100Mbps"), &other)], // slow alert, expected 1G
            vec![dev("ether4", true, Some("1Gbps"), &other)], // OK again
        ],
        &[],
    )
    .await;
    assert_eq!(
        names(&posts),
        [
            "port_speed_low",
            "port_speed_ok",
            "port_speed_low",
            "port_speed_ok"
        ]
    );
    assert_eq!(
        posts[1].1,
        "✅ Link speed OK again — sw / ether4: 1Gbps, expected 1Gbps"
    );
}

#[tokio::test]
async fn startup_slow_without_mac_is_corrected_when_the_device_rule_applies() {
    let d = ["AA:AA:AA:AA:AA:10"];
    let posts = speed_posts(
        cfg_with_expectations,
        vec![
            vec![dev("ether5", true, Some("100Mbps"), &[])], // summary: slow vs 1G default
            vec![dev("ether5", true, Some("100Mbps"), &d)],  // dante-card 100M rule: OK
            vec![dev("ether5", true, Some("10Mbps"), &d)],   // slow alert, expected 100M
            vec![dev("ether5", true, Some("100Mbps"), &d)],  // OK again
        ],
        &[],
    )
    .await;
    assert_eq!(
        names(&posts),
        ["port_speed_ok", "port_speed_low", "port_speed_ok"]
    );
}

#[tokio::test]
async fn ok_after_a_replug_without_mac_names_the_alerted_device_and_speed() {
    let m = ["AA:AA:AA:AA:AA:25"];
    let posts = speed_posts(
        cfg_with_expectations,
        vec![
            vec![dev("ether4", true, Some("2.5Gbps"), &m)],
            vec![dev("ether4", true, Some("1Gbps"), &m)], // slow alert
            vec![dev("ether4", false, None, &[])],
            vec![dev("ether4", true, Some("2.5Gbps"), &[])], // OK, no MAC yet
        ],
        &[],
    )
    .await;
    assert_eq!(
        posts.last().unwrap().1,
        "✅ Link speed OK again — sw / ether4 (stream-snv): 2.5Gbps, expected 2.5Gbps"
    );
}

#[tokio::test]
async fn device_rule_taking_over_in_the_same_link_up_lowers_the_bar() {
    let other = ["BB:BB:BB:BB:BB:01"];
    let d = ["AA:AA:AA:AA:AA:10"];
    let posts = speed_posts(
        cfg_with_expectations,
        vec![
            vec![dev("ether5", true, Some("1Gbps"), &other)],
            vec![dev("ether5", true, Some("100Mbps"), &other)], // slow alert vs 1G
            vec![dev("ether5", true, Some("100Mbps"), &d)],     // dante-card 100M rule: OK
        ],
        &[],
    )
    .await;
    assert_eq!(names(&posts), ["port_speed_low", "port_speed_ok"]);
}

fn fcs_port(name: &str, fcs: u64, macs: &[&str]) -> PortStats {
    PortStats {
        name: name.into(),
        fcs_error: fcs,
        fcs_known: true,
        running: true,
        sfp: name.starts_with("sfp"),
        rate: Some("10Gbps".into()),
        macs: macs.iter().map(|m| m.to_string()).collect(),
    }
}

#[tokio::test]
async fn fcs_growth_on_an_antenna_copper_port_is_not_alerted() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200))
        .mount(&server)
        .await;
    let url = format!("{}/wh", server.uri());
    let mut cfg = cfg(url.clone());
    cfg.fcs_ignore_devices
        .insert("D4:0D:AB:03:6C:78".into(), "cudy-foh1".into());
    let webhook = WebhookClient::new(url).unwrap();
    let ant = ["D4:0D:AB:03:6C:78", "AA:BB:CC:00:00:01"]; // antenna + a wifi client
    let source = Arc::new(MockSource::new(
        "router",
        vec![
            vec![
                fcs_port("ether7", 4812, &ant),
                fcs_port("ether2", 5, &[]),
                fcs_port("sfp-sfpplus1", 0, &ant),
            ],
            vec![
                fcs_port("ether7", 4846, &ant),    // antenna port: quiet
                fcs_port("ether2", 9, &[]),        // other copper: alerts
                fcs_port("sfp-sfpplus1", 3, &ant), // uplink: alerts
            ],
            vec![
                fcs_port("ether7", 4846, &[]), // antenna gone, no new growth
                fcs_port("ether2", 9, &[]),
                fcs_port("sfp-sfpplus1", 3, &ant),
            ],
        ],
    ));
    let clock = MockClock::new(Instant::now());
    let mut state = State::new();
    for _ in 0..3 {
        run_cycle(&cfg, &mut state, source.clone(), &webhook, &clock).await;
    }
    let mut ports: Vec<String> = server
        .received_requests()
        .await
        .unwrap()
        .iter()
        .map(|r| serde_json::from_slice::<serde_json::Value>(&r.body).unwrap())
        .filter(|v| v["event"] == "fcs_error_grew")
        .map(|v| v["port"].as_str().unwrap().to_string())
        .collect();
    ports.sort();
    assert_eq!(ports, ["ether2", "sfp-sfpplus1"]);
}

#[test]
fn fcs_ignore_macs_are_normalised() {
    let dir = std::env::temp_dir().join(format!("nlsfpmon-fcs-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let p = dir.join("c.yaml");
    std::fs::write(
        &p,
        "webhook_url: http://x/wh\nfcs_ignore_devices:\n  \" d4:0d:ab:03:6c:78 \": cudy-foh1\nswitches:\n  - { name: r, host: h, username: u, password: p }\n",
    )
    .unwrap();
    let c = Config::load(&p).unwrap();
    assert_eq!(
        c.fcs_ignore_devices
            .get("D4:0D:AB:03:6C:78")
            .map(String::as_str),
        Some("cudy-foh1")
    );
}

#[tokio::test]
async fn copper_uplink_carrying_several_antennas_still_alerts() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200))
        .mount(&server)
        .await;
    let url = format!("{}/wh", server.uri());
    let mut cfg = cfg(url.clone());
    for (m, n) in [
        ("D4:0D:AB:03:6C:78", "foh1"),
        ("D4:0D:AB:03:67:04", "stage"),
    ] {
        cfg.fcs_ignore_devices.insert(m.into(), n.into());
    }
    let webhook = WebhookClient::new(url).unwrap();
    let both = [
        "D4:0D:AB:03:6C:78",
        "D4:0D:AB:03:67:04",
        "AA:BB:CC:00:00:01",
    ];
    let source = Arc::new(MockSource::new(
        "sw",
        vec![
            vec![fcs_port("ether1", 0, &both)],
            vec![fcs_port("ether1", 5, &both)], // copper uplink, not an antenna port
        ],
    ));
    let clock = MockClock::new(Instant::now());
    let mut state = State::new();
    for _ in 0..2 {
        run_cycle(&cfg, &mut state, source.clone(), &webhook, &clock).await;
    }
    let n = server
        .received_requests()
        .await
        .unwrap()
        .iter()
        .filter(|r| String::from_utf8_lossy(&r.body).contains("fcs_error_grew"))
        .count();
    assert_eq!(n, 1);
}

#[tokio::test]
async fn antenna_port_stays_quiet_while_its_mac_is_briefly_unlearned() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200))
        .mount(&server)
        .await;
    let url = format!("{}/wh", server.uri());
    let mut cfg = cfg(url.clone());
    cfg.fcs_ignore_devices
        .insert("D4:0D:AB:03:6C:78".into(), "cudy-foh1".into());
    let webhook = WebhookClient::new(url).unwrap();
    let ant = ["D4:0D:AB:03:6C:78"];
    let mut down = fcs_port("ether7", 30, &[]);
    down.running = false;
    let source = Arc::new(MockSource::new(
        "router",
        vec![
            vec![fcs_port("ether7", 10, &ant)],
            vec![fcs_port("ether7", 20, &[])], // MAC aged out / table read failed: still quiet
            vec![down],                        // link down: forgets the antenna
            vec![fcs_port("ether7", 40, &[])], // something else, no MAC: alerts
        ],
    ));
    let clock = MockClock::new(Instant::now());
    let mut state = State::new();
    for _ in 0..4 {
        run_cycle(&cfg, &mut state, source.clone(), &webhook, &clock).await;
    }
    let deltas: Vec<u64> = server
        .received_requests()
        .await
        .unwrap()
        .iter()
        .map(|r| serde_json::from_slice::<serde_json::Value>(&r.body).unwrap())
        .filter(|v| v["event"] == "fcs_error_grew")
        .map(|v| v["delta"].as_u64().unwrap())
        .collect();
    assert_eq!(deltas, [10]);
}

fn load_yaml(body: &str) -> anyhow::Result<Config> {
    let dir = std::env::temp_dir().join(format!(
        "nlsfpmon-fcsv-{}-{}",
        std::process::id(),
        body.len()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let p = dir.join("c.yaml");
    std::fs::write(
        &p,
        format!("webhook_url: http://x/wh\n{}switches:\n  - {{ name: r, host: h, username: u, password: p }}\n", body),
    )
    .unwrap();
    Config::load(&p)
}

#[test]
fn fcs_ignore_rejects_a_key_that_is_not_a_mac() {
    let e = load_yaml("fcs_ignore_devices:\n  \"D4-0D-AB-03-6C-78\": cudy\n").unwrap_err();
    assert!(format!("{:#}", e).contains("fcs_ignore_devices"), "{:#}", e);
}

#[test]
fn fcs_ignore_rejects_a_mac_listed_twice() {
    let e =
        load_yaml("fcs_ignore_devices:\n  \"D4:0D:AB:03:6C:78\": a\n  \"d4:0d:ab:03:6c:78\": b\n")
            .unwrap_err();
    assert!(format!("{:#}", e).contains("twice"), "{:#}", e);
}
