# nlsfpmon — Design Spec

**Date:** 2026-05-07
**Status:** Approved
**Owner:** zbynekdrlik

## Goal

Single-purpose Rust service that polls SFP ports on MikroTik switches every 60 seconds, detects FCS error counter growth, and POSTs a webhook event for each growth. No UI, no DB, no extra features.

## Scope

**In scope:**
- Connect to a list of MikroTik switches via RouterOS binary API (port 8728).
- Enumerate ethernet interfaces whose name starts with `sfp` (covers `sfp1`, `sfp-sfpplus1`, `sfp28-1`, etc.).
- Read each port's FCS error counter once per poll cycle.
- On per-port growth (`new > previous`), POST a JSON event to the configured webhook URL.
- Run as a systemd service on companion.lan.

**Out of scope (NOT building):**
- Web dashboard / UI.
- Database / persistence.
- Multiple counter types (only FCS for now).
- Alerting / deduplication beyond "fire once per poll cycle when grew".
- Switch auto-discovery.
- Per-switch retry queues.
- HTTPS REST API mode (RouterOS 7.1+) — binary API is universal.

## Architecture

Single async binary built on `tokio`. One main loop ticks every 60 seconds. For each tick, iterate the configured switch list sequentially (no need to parallelize for ~10 switches), connect via RouterOS binary API, query ethernet interface stats, filter by SFP name prefix, compare FCS counters against in-memory state, fire webhook on growth, update state.

```
┌───────────────────┐
│  main (tokio)     │
│  load config      │
│  signal handler   │
│  spawn monitor    │
└─────────┬─────────┘
          │
          ▼
┌───────────────────────────────────┐
│  monitor::run                     │
│  loop {                           │
│    for switch in cfg.switches {   │
│      stats = mikrotik::poll()     │
│      for port in stats {          │
│        prev = state.get(...)      │
│        if port.fcs > prev:        │
│          webhook::post(...)       │
│        state.insert(...)          │
│      }                            │
│    }                              │
│    sleep(poll_interval)           │
│  }                                │
└───────────────────────────────────┘
```

## Components

### `config` — `src/config.rs`

- Loads YAML from `--config <path>` (default `/etc/nlsfpmon/config.yaml`).
- Struct:
  ```rust
  pub struct Config {
      pub webhook_url: String,
      pub poll_interval_secs: u64,    // default 60
      pub sfp_name_prefix: String,    // default "sfp"
      pub switches: Vec<SwitchConfig>,
  }
  pub struct SwitchConfig {
      pub name: String,
      pub host: String,
      pub username: String,
      pub password: String,
      pub port: u16, // default 8728
  }
  ```
- Validation: webhook URL parses, switches non-empty, no duplicate switch names.

### `mikrotik` — `src/mikrotik.rs`

- Thin wrapper over a RouterOS binary API crate (research between `mikrotik`, `routeros_api`, `mikrotik-rs` during planning — pick the one with best maintenance + tokio support).
- Single function: `poll(switch: &SwitchConfig, sfp_prefix: &str) -> Result<Vec<PortStats>>`.
  - Connect → authenticate → run `/interface/ethernet/print stats-detail` (or equivalent that returns FCS).
  - Filter rows where interface `name` starts with `sfp_prefix`.
  - Return `Vec<PortStats { name, fcs_error }>`.
  - Disconnect.
- Errors propagate as `anyhow::Error`. Caller logs and continues to next switch (one bad switch must not stop the loop).
- Connection per cycle (no pooling). Switch reboots don't trip us.

### `monitor` — `src/monitor.rs`

- `pub async fn run(cfg: Config)`.
- Holds `state: HashMap<(String, String), u64>` keyed by `(switch_name, port_name)`.
- Loop:
  ```
  loop:
    for switch in cfg.switches:
      match mikrotik::poll(switch, &cfg.sfp_name_prefix):
        Ok(ports) =>
          for port in ports:
            key = (switch.name, port.name)
            match state.get(&key):
              Some(prev) if port.fcs > *prev:
                webhook::post(&cfg.webhook_url, event(switch, port, *prev, port.fcs)).await
              _ => {}
            state.insert(key, port.fcs)
        Err(e) =>
          log error, continue
    sleep(cfg.poll_interval_secs)
  ```
- First sample for a (switch, port) is baseline only — no webhook fires.
- Decrease (counter reset / port flap) is silently absorbed — `prev` overwritten, no webhook.

### `webhook` — `src/webhook.rs`

- `pub async fn post(url: &str, event: &Event) -> Result<()>`.
- `reqwest::Client` (single shared client, 10s timeout).
- POST JSON. Log status code + body on non-2xx.
- No retries. Next poll cycle catches missed growth (counter delta still visible).

### `main` — `src/main.rs`

- `clap` for `--config`.
- `tracing-subscriber` JSON output to stdout (journald captures).
- Build tokio runtime, run `monitor::run(cfg).await`.
- SIGTERM/SIGINT → graceful shutdown.

## Data Shapes

### Config YAML

```yaml
webhook_url: "https://n8n-wh.newlevel.media/webhook/6fbb57fd-7347-4e35-8f18-d3648b5e3275"
poll_interval_secs: 60
sfp_name_prefix: "sfp"
switches:
  - name: switch-1
    host: 10.77.8.1
    username: admin
    password: secret
    port: 8728
```

### Webhook payload (POST body)

```json
{
  "event": "fcs_error_grew",
  "switch": "switch-1",
  "port": "sfp-sfpplus1",
  "prev_fcs": 12,
  "new_fcs": 17,
  "delta": 5,
  "timestamp": "2026-05-07T11:30:00Z"
}
```

`timestamp` is RFC 3339 UTC, generated at fire time.

## Error Handling

| Failure | Behavior |
|---|---|
| Cannot connect to switch | Log `WARN`, skip this switch this cycle, continue loop |
| Auth fails on switch | Log `ERROR` with switch name, skip this cycle |
| Webhook returns 5xx / network error | Log `WARN`, do NOT update state for that port (so next cycle's growth is still relative to last reported value — prevents losing a real growth event) |
| Webhook returns 4xx | Log `ERROR`, treat as terminal config bug, still update state (don't spam) |
| Config file missing / invalid | Exit non-zero with clear message — service won't start |

**Important:** on webhook send failure (5xx/network), state is NOT updated for that (switch, port) key, so the next successful poll re-evaluates `new_fcs > prev_fcs` against the last reported value and re-fires.

## Logging

- `tracing` with JSON formatter.
- Log level default `INFO`, override via `RUST_LOG`.
- Log every: poll cycle start/end, switch connect success/failure, port FCS observation (DEBUG), webhook fire (INFO), webhook failure (WARN/ERROR).
- Log payload of every webhook POST at DEBUG.

## Testing

### Unit tests

- **Config parsing** — happy path, missing fields, empty switches list, duplicate switch names, malformed URL.
- **Delta logic** (`monitor` core, factored into a pure function `evaluate(prev, new) -> Decision`) — covers:
  - First sample: no fire, baseline stored.
  - Growth: fires.
  - Equal: no fire.
  - Decrease: no fire, state updated.
- **Webhook payload shape** — given inputs, asserts exact JSON.

### Integration test

- Spin up a mock HTTP server (e.g. `wiremock`) as the webhook.
- Inject a fake `PortStats` source (trait with mock impl) yielding sequence: `[fcs=10, fcs=10, fcs=15, fcs=15]`.
- Run monitor for 4 cycles with poll_interval=0 (test config).
- Assert: exactly 1 POST to mock, with `prev_fcs=10, new_fcs=15, delta=5`.

### No live MikroTik in CI

`mikrotik` module is behind a trait `PortStatsSource`. CI uses mock impl. Live MikroTik is exercised only at deploy verification on companion.lan.

## Deployment

### CI (GitHub Actions, `dev` branch → `main` on PR merge)

1. Lint — `cargo fmt --check`, `cargo clippy -- -D warnings`.
2. Test — `cargo test`.
3. Coverage — `cargo llvm-cov nextest --fail-under-lines 60`.
4. Build — `cargo build --release --target x86_64-unknown-linux-gnu` (companion.lan is x86_64 Linux).
5. Deploy job (on push to `main`):
   - SSH to companion.lan as `newlevel`.
   - `systemctl --user stop nlsfpmon` (or system-wide `sudo systemctl stop nlsfpmon`, decide at planning time based on companion.lan policy).
   - SCP binary to `/usr/local/bin/nlsfpmon`.
   - `systemctl restart nlsfpmon`.
   - Wait 5 s, `systemctl is-active nlsfpmon` must return `active`.
   - Smoke check: `journalctl -u nlsfpmon -n 20` shows "loaded N switches" line.

### Systemd unit (`/etc/systemd/system/nlsfpmon.service`)

```ini
[Unit]
Description=NL SFP port FCS monitor
After=network-online.target
Wants=network-online.target

[Service]
Type=simple
ExecStart=/usr/local/bin/nlsfpmon --config /etc/nlsfpmon/config.yaml
Restart=on-failure
RestartSec=10
User=nlsfpmon
Group=nlsfpmon
StandardOutput=journal
StandardError=journal

[Install]
WantedBy=multi-user.target
```

### Config file location

`/etc/nlsfpmon/config.yaml` — owner `nlsfpmon:nlsfpmon`, mode `0600` (contains MikroTik passwords).

## Git / branch policy

- Two-branch workflow per global rules: `dev` (default) and `main`.
- Repo: `zbynekdrlik/nlsfpmon` (will create at planning step).
- Cargo version starts at `0.1.0-dev.1` on `dev`. Bump before each commit on `dev` per `version-bumping.md`.

## Open items deferred to plan stage

- Pick exact RouterOS Rust crate (research during writing-plans).
- Decide whether to run `nlsfpmon` as system service or `--user` service on companion.lan.
- CI build → deploy SSH credentials wiring (GitHub Secrets).

## Non-Goals (explicit anti-features)

- No retry queue. No persistence. No UI. No metrics endpoint. No multi-counter alerts. No deduplication windows. No on-call rotation. No frontend. No Docker. No HTTP server. **One job: detect FCS growth, fire webhook.**
