use async_trait::async_trait;
use nlsfpmon::config::{Config, SwitchConfig};
use nlsfpmon::monitor::{run_cycle, State};
use nlsfpmon::types::{Clock, PortStats, PortStatsSource};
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
    ) -> anyhow::Result<Vec<PortStats>> {
        let mut g = self.cycles.lock().unwrap();
        if g.is_empty() {
            return Ok(vec![]);
        }
        Ok(g.remove(0))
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
        switches: vec![SwitchConfig {
            name: "config-name-fallback".into(),
            host: "10.0.0.1".into(),
            username: "admin".into(),
            password: "pw".into(),
            port: 8728,
        }],
    }
}

fn ps(name: &str, fcs: u64, running: bool) -> PortStats {
    PortStats {
        name: name.into(),
        fcs_error: fcs,
        running,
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
            let text = nlsfpmon::startup::build_summary_text(&result.switches);
            let event = nlsfpmon::types::Event {
                event: "nlsfpmon_started",
                switch: None,
                port: None,
                prev_fcs: None,
                new_fcs: None,
                delta: None,
                text: Some(text),
                timestamp: chrono::Utc::now().to_rfc3339(),
            };
            if webhook.post(&event).await.is_ok() {
                started = true;
            }
        }
    }

    server.verify().await;
}
