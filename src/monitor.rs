use crate::config::Config;
use crate::types::{Event, PortStatsSource};
use crate::webhook::WebhookClient;
use chrono::Utc;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

/// Pure decision: given previous and new FCS counter, should we fire?
#[derive(Debug, PartialEq, Eq)]
pub enum Decision {
    Fire { prev: u64, new: u64, delta: u64 },
    Baseline,
    NoChange,
    Decreased,
}

pub fn evaluate(prev: Option<u64>, new: u64) -> Decision {
    match prev {
        None => Decision::Baseline,
        Some(p) if new > p => Decision::Fire {
            prev: p,
            new,
            delta: new - p,
        },
        Some(p) if new == p => Decision::NoChange,
        Some(_) => Decision::Decreased,
    }
}

pub struct State {
    inner: HashMap<(String, String), u64>,
}

impl State {
    pub fn new() -> Self {
        Self {
            inner: HashMap::new(),
        }
    }

    pub fn get(&self, switch: &str, port: &str) -> Option<u64> {
        self.inner
            .get(&(switch.to_string(), port.to_string()))
            .copied()
    }

    pub fn insert(&mut self, switch: &str, port: &str, value: u64) {
        self.inner
            .insert((switch.to_string(), port.to_string()), value);
    }
}

impl Default for State {
    fn default() -> Self {
        Self::new()
    }
}

/// Run one cycle of the monitor against the given source. Returns number of webhook fires.
/// Public so the integration test can drive cycles without running the loop.
pub async fn run_cycle(
    cfg: &Config,
    state: &mut State,
    source: Arc<dyn PortStatsSource>,
    webhook: &WebhookClient,
) -> usize {
    let mut fires = 0;
    for sw in &cfg.switches {
        let stats = match source
            .poll(
                &sw.name,
                &sw.host,
                sw.port,
                &sw.username,
                &sw.password,
                &cfg.sfp_name_prefix,
            )
            .await
        {
            Ok(s) => s,
            Err(e) => {
                tracing::warn!(switch = %sw.name, error = %e, "poll failed, skipping switch this cycle");
                continue;
            }
        };
        for ps in stats {
            let prev = state.get(&sw.name, &ps.name);
            match evaluate(prev, ps.fcs_error) {
                Decision::Fire { prev, new, delta } => {
                    let event = Event {
                        event: "fcs_error_grew",
                        switch: sw.name.clone(),
                        port: ps.name.clone(),
                        prev_fcs: prev,
                        new_fcs: new,
                        delta,
                        timestamp: Utc::now().to_rfc3339(),
                    };
                    match webhook.post(&event).await {
                        Ok(true) => {
                            fires += 1;
                            state.insert(&sw.name, &ps.name, ps.fcs_error);
                        }
                        Ok(false) => {
                            // 4xx: terminal, update state to avoid spam
                            state.insert(&sw.name, &ps.name, ps.fcs_error);
                        }
                        Err(e) => {
                            // 5xx / network: do NOT update state, retry next cycle
                            tracing::warn!(error = %e, switch = %sw.name, port = %ps.name, "webhook failed; will retry next cycle");
                        }
                    }
                }
                Decision::Baseline | Decision::NoChange | Decision::Decreased => {
                    state.insert(&sw.name, &ps.name, ps.fcs_error);
                }
            }
        }
    }
    fires
}

/// Long-running loop. Used by main.
pub async fn run(cfg: Config) -> anyhow::Result<()> {
    let webhook = WebhookClient::new(cfg.webhook_url.clone())?;
    let source: Arc<dyn PortStatsSource> = Arc::new(crate::mikrotik::MikrotikSource::new());
    let mut state = State::new();
    let interval = Duration::from_secs(cfg.poll_interval_secs);
    tracing::info!(
        switches = cfg.switches.len(),
        interval_secs = cfg.poll_interval_secs,
        "starting monitor"
    );
    loop {
        let fires = run_cycle(&cfg, &mut state, source.clone(), &webhook).await;
        tracing::debug!(fires = fires, "cycle complete");
        tokio::time::sleep(interval).await;
    }
}

#[cfg(test)]
mod evaluate_tests {
    use super::*;

    #[test]
    fn first_sample_is_baseline() {
        assert_eq!(evaluate(None, 5), Decision::Baseline);
    }

    #[test]
    fn growth_fires_with_delta() {
        assert_eq!(
            evaluate(Some(10), 17),
            Decision::Fire {
                prev: 10,
                new: 17,
                delta: 7
            }
        );
    }

    #[test]
    fn equal_does_not_fire() {
        assert_eq!(evaluate(Some(10), 10), Decision::NoChange);
    }

    #[test]
    fn decrease_does_not_fire() {
        assert_eq!(evaluate(Some(10), 3), Decision::Decreased);
    }
}
