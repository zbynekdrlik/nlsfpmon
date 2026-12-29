use crate::repeat_limit::{RepeatLimit, Verdict};
use crate::types::Event;
use anyhow::{anyhow, Context, Result};
use std::collections::HashMap;
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};

/// Upper bound for one post.
const POST_TIMEOUT: Duration = Duration::from_secs(10);
/// Time failed posts may cost per poll cycle. Once used up, the remaining posts of the cycle
/// fail at once (and are retried next cycle), so a hanging webhook cannot stall the polling.
/// A quick refusal costs next to nothing, so one refused event never holds back the others.
const FAILED_POST_BUDGET: Duration = Duration::from_secs(15);
/// An undelivered event is logged once, then again this often while it keeps failing.
const RELOG_AFTER: Duration = Duration::from_secs(3600);

pub struct WebhookClient {
    client: reqwest::Client,
    url: String,
    budget: Duration,
    /// Time lost to failed posts in this cycle.
    lost: Mutex<Duration>,
    /// Undelivered events (see `key`) → when last logged.
    undelivered: Mutex<HashMap<String, Instant>>,
    repeats: Mutex<RepeatLimit>,
    checks: Mutex<Checks>,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// Number of the current poll cycle and mesh check (they have different intervals) and the start
/// of the latest one by the monitor's clock.
struct Checks {
    poll: u64,
    mesh: u64,
    now: Instant,
}

/// Why an alert was not told. Either way the caller keeps its state and asks again.
#[derive(Debug, thiserror::Error)]
pub enum NotTold {
    /// Told often enough lately; it must last first (see `repeat_limit`).
    #[error("held back: told often enough lately")]
    Held,
    #[error("{0:#}")]
    Failed(anyhow::Error),
}

/// What an event is about; a retry of the same alert has the same key.
fn key(e: &Event) -> String {
    format!(
        "{}|{:?}|{:?}|{:?}|{:?}",
        e.event, e.source, e.switch, e.port, e.node
    )
}

impl WebhookClient {
    pub fn new(url: String) -> Result<Self> {
        Self::with_limits(url, POST_TIMEOUT, FAILED_POST_BUDGET)
    }

    /// Like `new` with explicit limits: `timeout` per post, `budget` = time failed posts may
    /// cost per poll cycle.
    pub fn with_limits(url: String, timeout: Duration, budget: Duration) -> Result<Self> {
        // Only 307 / 308 repeat the POST; following any other redirect would turn it into a
        // GET without the alert and count its 200 as delivered.
        let redirect = reqwest::redirect::Policy::custom(|attempt| {
            if matches!(attempt.status().as_u16(), 307 | 308) && attempt.previous().len() < 5 {
                attempt.follow()
            } else {
                attempt.stop()
            }
        });
        let client = reqwest::Client::builder()
            .timeout(timeout)
            .redirect(redirect)
            .build()
            .context("build reqwest client")?;
        Ok(Self {
            client,
            url,
            budget,
            lost: Mutex::default(),
            undelivered: Mutex::default(),
            repeats: Mutex::default(),
            checks: Mutex::new(Checks {
                poll: 0,
                mesh: 0,
                now: Instant::now(),
            }),
        })
    }

    /// A new poll cycle starts: failed posts may cost time again.
    pub fn begin_cycle(&self, now: Instant) {
        *lock(&self.lost) = Duration::ZERO;
        let mut c = lock(&self.checks);
        c.poll += 1;
        c.now = now;
    }

    /// One failed read: its states could not be asked for in this check (see `repeat_limit`).
    pub fn skip_check(&self, area: Option<&str>, switch: Option<&str>) {
        lock(&self.repeats).skip_check(area, switch);
    }

    /// A new mesh check starts.
    pub fn begin_mesh_check(&self, now: Instant) {
        let mut c = lock(&self.checks);
        c.mesh += 1;
        c.now = now;
    }

    /// Drop an undelivered event that is no longer wanted (e.g. the port became ignored, or the
    /// slow link is gone).
    pub fn forget(&self, event: &Event) {
        lock(&self.undelivered).remove(&key(event));
    }

    /// The same alert failed and was logged recently, or is being held back: the caller need not
    /// log it again.
    pub fn is_retry(&self, event: &Event) -> bool {
        lock(&self.undelivered)
            .get(&key(event))
            .is_some_and(|t| t.elapsed() < RELOG_AFTER)
            || lock(&self.repeats).is_waiting(event)
    }

    /// `Ok` only on 2xx. On any error the caller must NOT commit its state, so the alert is
    /// retried. Failures are logged here (once per alert, then hourly).
    /// Also `Ok` when the owner has heard the same often enough; `Held` when a changed state has
    /// to last first (see `repeat_limit`).
    pub async fn post(&self, event: &Event) -> std::result::Result<(), NotTold> {
        let (check, now) = {
            let c = lock(&self.checks);
            let mesh = event.node.is_some();
            (if mesh { c.mesh } else { c.poll }, c.now)
        };
        let verdict = lock(&self.repeats).ask(event, check, now);
        let note = match verdict {
            Verdict::Send(note) => note,
            Verdict::Known => {
                lock(&self.undelivered).remove(&key(event));
                tracing::info!(event = %event.event, switch = ?event.switch, port = ?event.port, node = ?event.node, text = ?event.text, "told often enough; not sent");
                return Ok(());
            }
            Verdict::Wait { first } => {
                if first {
                    tracing::info!(event = %event.event, switch = ?event.switch, port = ?event.port, node = ?event.node, text = ?event.text, "told often enough; held back until it lasts");
                }
                return Err(NotTold::Held);
            }
        };
        let sent = match note {
            Some(note) => {
                let mut event = event.clone();
                event.note = Some(note);
                self.send_logged(&event).await
            }
            None => self.send_logged(event).await,
        };
        sent.map_err(NotTold::Failed)?;
        lock(&self.repeats).delivered(event, now);
        Ok(())
    }

    async fn send_logged(&self, event: &Event) -> Result<()> {
        let started = Instant::now();
        let result = if *lock(&self.lost) >= self.budget {
            Err(anyhow!("webhook not answering; skipped until next cycle"))
        } else {
            self.send(event).await
        };
        match &result {
            Ok(()) => {
                lock(&self.undelivered).remove(&key(event));
                tracing::info!(event = %event.event, switch = ?event.switch, port = ?event.port, "webhook ok");
            }
            Err(e) => {
                *lock(&self.lost) += started.elapsed();
                let error = format!("{:#}", e);
                if self.is_retry(event) {
                    tracing::debug!(event = %event.event, switch = ?event.switch, port = ?event.port, node = ?event.node, error = %error, "webhook still failing");
                } else {
                    lock(&self.undelivered).insert(key(event), Instant::now());
                    tracing::warn!(event = %event.event, switch = ?event.switch, port = ?event.port, node = ?event.node, text = ?event.text, error = %error, "webhook failed; alert NOT delivered, will retry");
                }
            }
        }
        result
    }

    async fn send(&self, event: &Event) -> Result<()> {
        let resp = self
            .client
            .post(&self.url)
            .json(event)
            .send()
            .await
            .map_err(reqwest::Error::without_url)
            .context("webhook send")?;
        let status = resp.status();
        if status.is_success() {
            return Ok(());
        }
        let class = if status.is_server_error() {
            "5xx"
        } else {
            "refused"
        };
        // Without the answer body: n8n repeats the secret webhook path in it.
        Err(anyhow!("webhook {}: {}", class, status))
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
        client.begin_cycle(Instant::now());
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
        // n8n names the path in its answer.
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(
                ResponseTemplate::new(404)
                    .set_body_string("webhook \"POST secret-path\" is not registered"),
            )
            .mount(&server)
            .await;
        let client = WebhookClient::new(format!("{}/secret-path", server.uri())).unwrap();
        let err = client.post(&sample_event()).await.unwrap_err();
        assert!(!format!("{:#}", err).contains("secret-path"), "{:#}", err);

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
