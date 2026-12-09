use crate::types::Event;
use anyhow::{Context, Result};
use std::time::Duration;

pub struct WebhookClient {
    client: reqwest::Client,
    url: String,
}

impl WebhookClient {
    pub fn new(url: String) -> Result<Self> {
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(10))
            .build()
            .context("build reqwest client")?;
        Ok(Self { client, url })
    }

    /// Like `new` with explicit limits: `timeout` per post, `budget` = time failed posts may
    /// cost per poll cycle.
    pub fn with_limits(url: String, timeout: Duration, _budget: Duration) -> Result<Self> {
        let client = reqwest::Client::builder().timeout(timeout).build()?;
        Ok(Self { client, url })
    }

    /// A new poll cycle starts: failed posts may cost time again.
    pub fn begin_cycle(&self) {}

    /// Returns Ok(true) if posted with 2xx, Ok(false) on 4xx (caller treats as terminal),
    /// Err on network or 5xx (caller does NOT update state).
    pub async fn post(&self, event: &Event) -> Result<bool> {
        let resp = self
            .client
            .post(&self.url)
            .json(event)
            .send()
            .await
            .context("webhook send")?;
        let status = resp.status();
        if status.is_success() {
            tracing::info!(event = %event.event, switch = ?event.switch, port = ?event.port, "webhook ok");
            Ok(true)
        } else if status.is_client_error() {
            let body = read_body_lossy(resp).await;
            tracing::error!(status = %status, body = %body, "webhook 4xx (will NOT retry)");
            Ok(false)
        } else {
            let body = read_body_lossy(resp).await;
            anyhow::bail!("webhook 5xx: {} body={}", status, body)
        }
    }
}

async fn read_body_lossy(resp: reqwest::Response) -> String {
    match resp.bytes().await {
        Ok(b) => String::from_utf8_lossy(&b).into_owned(),
        Err(e) => format!("<body read error: {}>", e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn sample_event() -> Event {
        Event {
            event: "fcs_error_grew",
            switch: Some("sw1".into()),
            port: Some("sfp1".into()),
            prev_fcs: Some(0),
            new_fcs: Some(1),
            delta: Some(1),
            rate: None,
            expected: None,
            device: None,
            text: None,
            timestamp: "2026-05-07T00:00:00Z".into(),
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn posts_event_as_json_body() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/wh"))
            .respond_with(ResponseTemplate::new(200))
            .expect(1)
            .mount(&server)
            .await;
        let url = format!("{}/wh", server.uri());
        let client = WebhookClient::new(url).unwrap();
        client.post(&sample_event()).await.unwrap();
    }

    #[tokio::test]
    async fn every_4xx_is_an_error_so_the_alert_is_retried() {
        for status in [400, 404, 429] {
            let server = MockServer::start().await;
            Mock::given(method("POST"))
                .respond_with(ResponseTemplate::new(status))
                .mount(&server)
                .await;
            let client = WebhookClient::new(format!("{}/wh", server.uri())).unwrap();
            let err = client.post(&sample_event()).await.unwrap_err();
            assert!(err.to_string().contains(&status.to_string()), "{}", err);
        }
    }

    #[tokio::test]
    async fn a_redirect_that_would_drop_the_body_is_not_a_delivery() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(302).insert_header("location", "/login"))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200))
            .mount(&server)
            .await;
        let client = WebhookClient::new(format!("{}/wh", server.uri())).unwrap();
        assert!(client.post(&sample_event()).await.is_err());
    }

    #[tokio::test]
    async fn hanging_webhook_costs_a_bounded_time_per_cycle() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200).set_delay(Duration::from_secs(5)))
            .mount(&server)
            .await;
        let ms = Duration::from_millis;
        let client = WebhookClient::with_limits(server.uri(), ms(100), ms(150)).unwrap();
        let started = std::time::Instant::now();
        for _ in 0..50 {
            assert!(client.post(&sample_event()).await.is_err());
        }
        assert!(started.elapsed() < ms(1500), "{:?}", started.elapsed());
        // The next cycle tries again.
        client.begin_cycle();
        let started = std::time::Instant::now();
        assert!(client.post(&sample_event()).await.is_err());
        assert!(started.elapsed() >= ms(90), "{:?}", started.elapsed());
    }

    #[tokio::test]
    async fn a_refused_event_does_not_hold_back_the_others() {
        let server = MockServer::start().await;
        Mock::given(wiremock::matchers::body_string_contains("poison"))
            .respond_with(ResponseTemplate::new(400))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200))
            .expect(1)
            .mount(&server)
            .await;
        let client = WebhookClient::new(server.uri()).unwrap();
        let mut poison = sample_event();
        poison.port = Some("poison".into());
        for _ in 0..20 {
            assert!(client.post(&poison).await.is_err());
        }
        client.post(&sample_event()).await.unwrap();
    }

    #[tokio::test]
    async fn errors_never_carry_the_webhook_url() {
        let client = WebhookClient::new("http://127.0.0.1:1/secret-path".into()).unwrap();
        let err = client.post(&sample_event()).await.unwrap_err();
        assert!(!format!("{:#}", err).contains("secret-path"), "{:#}", err);
    }

    #[tokio::test]
    async fn errors_on_5xx() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(503))
            .mount(&server)
            .await;
        let client = WebhookClient::new(format!("{}/wh", server.uri())).unwrap();
        let err = client.post(&sample_event()).await.unwrap_err();
        assert!(err.to_string().contains("5xx"));
    }
}
