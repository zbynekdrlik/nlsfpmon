use async_trait::async_trait;
use nlsfpmon::config::{Config, SwitchConfig};
use nlsfpmon::monitor::{run_cycle, State};
use nlsfpmon::types::{PortStats, PortStatsSource};
use nlsfpmon::webhook::WebhookClient;
use std::sync::{Arc, Mutex};
use wiremock::matchers::{body_partial_json, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

/// Mock source that returns predetermined sequences of stats.
struct MockSource {
    cycles: Mutex<Vec<Vec<PortStats>>>,
}

impl MockSource {
    fn new(cycles: Vec<Vec<PortStats>>) -> Self {
        Self {
            cycles: Mutex::new(cycles),
        }
    }
}

#[async_trait]
impl PortStatsSource for MockSource {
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

fn cfg(url: String) -> Config {
    Config {
        webhook_url: url,
        poll_interval_secs: 1,
        sfp_name_prefix: "sfp".into(),
        switches: vec![SwitchConfig {
            name: "sw1".into(),
            host: "10.0.0.1".into(),
            username: "admin".into(),
            password: "pw".into(),
            port: 8728,
        }],
    }
}

#[tokio::test]
async fn fires_once_when_fcs_grows_after_baseline() {
    let server = MockServer::start().await;
    let expected_body = serde_json::json!({
        "event": "fcs_error_grew",
        "switch": "sw1",
        "port": "sfp1",
        "prev_fcs": 10,
        "new_fcs": 15,
        "delta": 5,
    });
    Mock::given(method("POST"))
        .and(path("/wh"))
        .and(body_partial_json(&expected_body))
        .respond_with(ResponseTemplate::new(200))
        .expect(1)
        .mount(&server)
        .await;

    let url = format!("{}/wh", server.uri());
    let cfg = cfg(url.clone());
    let webhook = WebhookClient::new(url).unwrap();

    let source = Arc::new(MockSource::new(vec![
        vec![PortStats {
            name: "sfp1".into(),
            fcs_error: 10,
        }], // baseline
        vec![PortStats {
            name: "sfp1".into(),
            fcs_error: 10,
        }], // no change
        vec![PortStats {
            name: "sfp1".into(),
            fcs_error: 15,
        }], // grew → fire
        vec![PortStats {
            name: "sfp1".into(),
            fcs_error: 15,
        }], // no change
    ]));

    let mut state = State::new();
    let mut total_fires = 0;
    for _ in 0..4 {
        total_fires += run_cycle(&cfg, &mut state, source.clone(), &webhook).await;
    }
    assert_eq!(total_fires, 1);
    server.verify().await;
}

#[tokio::test]
async fn does_not_fire_on_decrease_or_equal() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200))
        .expect(0)
        .mount(&server)
        .await;
    let url = format!("{}/wh", server.uri());
    let cfg = cfg(url.clone());
    let webhook = WebhookClient::new(url).unwrap();

    let source = Arc::new(MockSource::new(vec![
        vec![PortStats {
            name: "sfp1".into(),
            fcs_error: 10,
        }],
        vec![PortStats {
            name: "sfp1".into(),
            fcs_error: 10,
        }],
        vec![PortStats {
            name: "sfp1".into(),
            fcs_error: 3,
        }], // decrease → no fire
    ]));

    let mut state = State::new();
    for _ in 0..3 {
        run_cycle(&cfg, &mut state, source.clone(), &webhook).await;
    }
    server.verify().await;
}
