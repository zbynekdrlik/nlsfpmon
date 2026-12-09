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
