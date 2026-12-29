//! Mesh check against a fake Cudy LuCI (wiremock) and a fake webhook (wiremock).

use nlsfpmon::config::{MeshConfig, MeshNodeConfig, MeshRole};
use nlsfpmon::cudy::{CudyClient, BROWSER_USER_AGENT};
use nlsfpmon::mesh::{MeshCheck, NodeStatus};
use nlsfpmon::mesh_monitor::{run_mesh_check, run_mesh_check_within, MeshState};
use nlsfpmon::types::{Clock, SystemClock};
use nlsfpmon::webhook::WebhookClient;
use std::collections::VecDeque;
use std::sync::Mutex;
use wiremock::matchers::{body_partial_json, body_string_contains, header, method, path};
use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate};

const SAMPLE: &str = include_str!("fixtures/cudy_mesh_clients.json");
const LOGIN_PAGE: &str = r#"<html><body><form method="post" action="/cgi-bin/luci/">
<input type="hidden" name="_csrf" value="csrf-1">
<input type="hidden" name="token" class="form-control" value="page-token">
<input type="hidden" name="salt" class="form-control" value="S4LT">
<input type="text" name="luci_username"><input type="password" name="luci_password">
</form></body></html>"#;
/// sha256hex(sha256hex("secret" + "S4LT") + "tok123"), computed with Python hashlib.
const EXPECTED_HASH: &str = "eb84d45223444c77f085f9435a7784209806a7a9a24fd0dfa75cbc163cdeff1e";
const CLIENTS: &str = "/cgi-bin/luci/admin/network/mesh/clients";

struct TestClock(Mutex<std::time::Instant>);

impl TestClock {
    fn new() -> Self {
        Self(Mutex::new(std::time::Instant::now()))
    }

    fn advance(&self, secs: u64) {
        *self.0.lock().unwrap() += std::time::Duration::from_secs(secs);
    }
}

impl Clock for TestClock {
    fn now(&self) -> std::time::Instant {
        *self.0.lock().unwrap()
    }
}

/// Responds with the queued templates in order, repeating the last one.
struct Seq(Mutex<VecDeque<ResponseTemplate>>);

impl Seq {
    fn new(items: Vec<ResponseTemplate>) -> Self {
        Self(Mutex::new(items.into()))
    }
}

impl Respond for Seq {
    fn respond(&self, _req: &Request) -> ResponseTemplate {
        let mut q = self.0.lock().unwrap();
        if q.len() > 1 {
            q.pop_front().unwrap()
        } else {
            q.front().cloned().unwrap()
        }
    }
}

/// The exact browser User-Agent (wiremock's `header()` splits values on commas, and the
/// UA contains one).
fn browser_ua(req: &Request) -> bool {
    req.headers
        .get("user-agent")
        .is_some_and(|v| v.as_bytes() == BROWSER_USER_AGENT.as_bytes())
}

fn json(body: String) -> ResponseTemplate {
    ResponseTemplate::new(200).set_body_raw(body, "application/json")
}

/// The real firmware sample with one node's sysreport/state edited.
fn sample_with(f: impl Fn(&mut Vec<serde_json::Value>)) -> String {
    let mut v: Vec<serde_json::Value> = serde_json::from_str(SAMPLE).unwrap();
    f(&mut v);
    serde_json::to_string(&v).unwrap()
}

fn stage_on_wlan(v: &mut [serde_json::Value]) {
    v[1]["sysreport"]["backhaul"] = "wlan0".into();
}

fn foh2_missing(v: &mut Vec<serde_json::Value>) {
    v.remove(2);
}

fn mesh_cfg(url: String) -> MeshConfig {
    MeshConfig {
        url,
        username: "admin".into(),
        password: "secret".into(),
        poll_interval_secs: 300,
        nodes: vec![
            MeshNodeConfig {
                name: "FOH1".into(),
                mac: "D4:0D:AB:03:6C:78".into(),
                role: MeshRole::Root,
            },
            MeshNodeConfig {
                name: "STAGE".into(),
                mac: "D4:0D:AB:03:67:04".into(),
                role: MeshRole::Wired,
            },
            MeshNodeConfig {
                name: "FOH2".into(),
                mac: "D4:0D:AB:03:6F:AC".into(),
                role: MeshRole::Wired,
            },
        ],
    }
}

/// Fake antenna: login page, token, login (only with the right hash, user, csrf, UA), and
/// the clients endpoint (only with the session cookie + UA) serving `clients` in order.
/// Returns the number of logins expected to be checked by the caller via `expect`.
async fn fake_cudy(clients: Vec<ResponseTemplate>, logins: u64) -> MockServer {
    let cudy = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/cgi-bin/luci"))
        .and(browser_ua)
        .respond_with(ResponseTemplate::new(403).set_body_string(LOGIN_PAGE))
        .expect(logins)
        .mount(&cudy)
        .await;
    Mock::given(method("POST"))
        .and(path("/cgi-bin/luci/admin/get_token"))
        .and(browser_ua)
        .respond_with(ResponseTemplate::new(200).set_body_string("tok123"))
        .expect(logins)
        .mount(&cudy)
        .await;
    Mock::given(method("POST"))
        .and(path("/cgi-bin/luci/"))
        .and(browser_ua)
        .and(body_string_contains(format!(
            "luci_password={}",
            EXPECTED_HASH
        )))
        .and(body_string_contains("luci_username=admin"))
        .and(body_string_contains("salt=S4LT"))
        .and(body_string_contains("token=tok123"))
        .and(body_string_contains("_csrf=csrf-1"))
        .and(body_string_contains("timeclock="))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("set-cookie", "sysauth=sess1; path=/; HttpOnly")
                .set_body_string("<html>ok</html>"),
        )
        .expect(logins)
        .mount(&cudy)
        .await;
    Mock::given(method("GET"))
        .and(path(CLIENTS))
        .and(browser_ua)
        .and(header("cookie", "sysauth=sess1"))
        .respond_with(Seq::new(clients))
        .mount(&cudy)
        .await;
    // Without the cookie the antenna refuses — must never be hit.
    Mock::given(method("GET"))
        .and(path(CLIENTS))
        .respond_with(ResponseTemplate::new(403))
        .with_priority(10)
        .expect(0)
        .mount(&cudy)
        .await;
    cudy
}

async fn webhook_expect(server: &MockServer, body: serde_json::Value, times: u64) {
    Mock::given(method("POST"))
        .and(path("/wh"))
        .and(body_partial_json(body))
        .respond_with(ResponseTemplate::new(200))
        .expect(times)
        .mount(server)
        .await;
}

#[tokio::test]
async fn login_sends_hash_ua_and_uses_session_cookie() {
    let cudy = fake_cudy(vec![json(SAMPLE.to_string())], 1).await;
    let wh = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200))
        .expect(0)
        .mount(&wh)
        .await;
    let cfg = mesh_cfg(cudy.uri());
    let client = CudyClient::new(&cfg).unwrap();
    let webhook = WebhookClient::new(format!("{}/wh", wh.uri())).unwrap();
    let mut state = MeshState::new();
    // Two checks: the second reuses the session (one login only).
    for _ in 0..2 {
        let r = run_mesh_check(&cfg, &client, &mut state, &webhook, &SystemClock).await;
        assert_eq!(r.fires, 0);
        match r.check {
            MeshCheck::Checked(nodes) => {
                assert_eq!(nodes.len(), 3);
                assert!(nodes.iter().all(|n| n.is_ok()), "{:?}", nodes);
            }
            other => panic!("expected Checked, got {:?}", other),
        }
    }
    cudy.verify().await;
    wh.verify().await;
}

#[tokio::test]
async fn mesh_fault_and_recovery_fire_on_transitions_only() {
    let cudy = fake_cudy(
        vec![
            json(SAMPLE.to_string()),                // baseline: all OK
            json(sample_with(|v| stage_on_wlan(v))), // STAGE fault
            json(sample_with(|v| stage_on_wlan(v))), // still faulty: no repeat
            json(sample_with(foh2_missing)),         // STAGE recovered, FOH2 missing
            json(SAMPLE.to_string()),                // FOH2 recovered
        ],
        1,
    )
    .await;
    let wh = MockServer::start().await;
    webhook_expect(
        &wh,
        serde_json::json!({
            "event": "mesh_fault",
            "node": "STAGE",
            "observed": "backhaul wlan0",
            "expected": "meshtype wired, backhaul eth",
            "meshtype": "wired",
            "backhaul": "wlan0",
            "text": "📡 Mesh — STAGE: backhaul wlan0 (expected eth)"
        }),
        1,
    )
    .await;
    webhook_expect(
        &wh,
        serde_json::json!({
            "event": "mesh_recovered",
            "node": "STAGE",
            "observed": "ok",
            "backhaul": "eth",
            "text": "✅ Mesh — STAGE: OK (meshtype wired, backhaul eth)"
        }),
        1,
    )
    .await;
    webhook_expect(
        &wh,
        serde_json::json!({
            "event": "mesh_fault",
            "node": "FOH2",
            "observed": "missing",
            "text": "📡 Mesh — FOH2: missing"
        }),
        1,
    )
    .await;
    webhook_expect(
        &wh,
        serde_json::json!({ "event": "mesh_recovered", "node": "FOH2" }),
        1,
    )
    .await;
    let cfg = mesh_cfg(cudy.uri());
    let client = CudyClient::new(&cfg).unwrap();
    let webhook = WebhookClient::new(format!("{}/wh", wh.uri())).unwrap();
    let mut state = MeshState::new();
    let mut fires = 0;
    for _ in 0..5 {
        fires += run_mesh_check(&cfg, &client, &mut state, &webhook, &SystemClock)
            .await
            .fires;
    }
    assert_eq!(fires, 4);
    // Every posted event carries a timestamp.
    for req in wh.received_requests().await.unwrap() {
        let v: serde_json::Value = serde_json::from_slice(&req.body).unwrap();
        assert!(
            v["timestamp"].as_str().is_some_and(|t| !t.is_empty()),
            "{}",
            v
        );
    }
    wh.verify().await;
    cudy.verify().await;
}

#[tokio::test]
async fn fault_at_startup_is_baseline_without_alert() {
    let cudy = fake_cudy(vec![json(sample_with(|v| stage_on_wlan(v)))], 1).await;
    let wh = MockServer::start().await;
    webhook_expect(&wh, serde_json::json!({ "event": "mesh_fault" }), 0).await;
    let cfg = mesh_cfg(cudy.uri());
    let client = CudyClient::new(&cfg).unwrap();
    let webhook = WebhookClient::new(format!("{}/wh", wh.uri())).unwrap();
    let mut state = MeshState::new();
    let r = run_mesh_check(&cfg, &client, &mut state, &webhook, &SystemClock).await;
    let MeshCheck::Checked(nodes) = &r.check else {
        panic!("{:?}", r.check)
    };
    assert_eq!(nodes[1].status, NodeStatus::Fault("backhaul wlan0".into()));
    let text = nlsfpmon::startup::build_summary_text(&[], Some(&r.check), &{
        let mut c: nlsfpmon::config::Config =
            serde_yaml::from_str("webhook_url: http://x\nswitches: []\n").unwrap();
        c.mesh = Some(cfg.clone());
        c
    });
    assert!(
        text.contains("❌ STAGE: backhaul wlan0 (expected eth)"),
        "{}",
        text
    );
    run_mesh_check(&cfg, &client, &mut state, &webhook, &SystemClock).await;
    wh.verify().await;
}

#[tokio::test]
async fn expired_session_logs_in_again_once_and_retries() {
    let cudy = fake_cudy(
        vec![
            json(SAMPLE.to_string()),
            ResponseTemplate::new(403).set_body_string(LOGIN_PAGE), // session expired
            json(SAMPLE.to_string()),
        ],
        2,
    )
    .await;
    let wh = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200))
        .expect(0)
        .mount(&wh)
        .await;
    let cfg = mesh_cfg(cudy.uri());
    let client = CudyClient::new(&cfg).unwrap();
    let webhook = WebhookClient::new(format!("{}/wh", wh.uri())).unwrap();
    let mut state = MeshState::new();
    for _ in 0..2 {
        let r = run_mesh_check(&cfg, &client, &mut state, &webhook, &SystemClock).await;
        assert!(matches!(r.check, MeshCheck::Checked(_)), "{:?}", r.check);
    }
    cudy.verify().await;
    wh.verify().await;
}

#[tokio::test]
async fn unreachable_alerts_once_and_recovers() {
    let cudy = fake_cudy(
        vec![
            json(SAMPLE.to_string()),
            ResponseTemplate::new(500).set_body_string("boom"),
            ResponseTemplate::new(500).set_body_string("boom"),
            json(SAMPLE.to_string()),
        ],
        3, // every failed clients fetch forces a fresh login on the next check
    )
    .await;
    let wh = MockServer::start().await;
    webhook_expect(&wh, serde_json::json!({ "event": "mesh_unreachable" }), 1).await;
    webhook_expect(&wh, serde_json::json!({ "event": "mesh_reachable" }), 1).await;
    let cfg = mesh_cfg(cudy.uri());
    let client = CudyClient::new(&cfg).unwrap();
    let webhook = WebhookClient::new(format!("{}/wh", wh.uri())).unwrap();
    let mut state = MeshState::new();
    let mut checks = Vec::new();
    for _ in 0..5 {
        checks.push(run_mesh_check(&cfg, &client, &mut state, &webhook, &SystemClock).await);
    }
    let MeshCheck::Unreachable(err) = &checks[1].check else {
        panic!("{:?}", checks[1].check)
    };
    assert!(err.contains("500"), "{}", err);
    let posted: Vec<serde_json::Value> = wh
        .received_requests()
        .await
        .unwrap()
        .iter()
        .map(|r| serde_json::from_slice(&r.body).unwrap())
        .collect();
    let down = posted
        .iter()
        .find(|v| v["event"] == "mesh_unreachable")
        .unwrap();
    assert!(down["error"].as_str().unwrap().contains("500"), "{}", down);
    assert!(
        down["text"]
            .as_str()
            .unwrap()
            .starts_with("⚠️ Mesh unreachable"),
        "{}",
        down
    );
    wh.verify().await;
}

#[tokio::test]
async fn login_without_session_cookie_is_rejected() {
    let cudy = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/cgi-bin/luci"))
        .respond_with(ResponseTemplate::new(403).set_body_string(LOGIN_PAGE))
        .mount(&cudy)
        .await;
    Mock::given(method("POST"))
        .and(path("/cgi-bin/luci/admin/get_token"))
        .respond_with(ResponseTemplate::new(200).set_body_string("tok123"))
        .mount(&cudy)
        .await;
    // Wrong password: the firmware answers with the login page again and no cookie.
    Mock::given(method("POST"))
        .and(path("/cgi-bin/luci/"))
        .respond_with(ResponseTemplate::new(403).set_body_string(LOGIN_PAGE))
        .mount(&cudy)
        .await;
    Mock::given(method("GET"))
        .and(path(CLIENTS))
        .respond_with(ResponseTemplate::new(403))
        .expect(0)
        .mount(&cudy)
        .await;
    let wh = MockServer::start().await;
    webhook_expect(&wh, serde_json::json!({ "event": "mesh_unreachable" }), 0).await;
    let cfg = mesh_cfg(cudy.uri());
    let client = CudyClient::new(&cfg).unwrap();
    let webhook = WebhookClient::new(format!("{}/wh", wh.uri())).unwrap();
    let mut state = MeshState::new();
    // First check: baseline (startup summary), no alert.
    let r = run_mesh_check(&cfg, &client, &mut state, &webhook, &SystemClock).await;
    let MeshCheck::Unreachable(err) = &r.check else {
        panic!("{:?}", r.check)
    };
    assert!(err.contains("login rejected"), "{}", err);
    cudy.verify().await;
    wh.verify().await;
}

#[tokio::test]
async fn single_failed_fetch_does_not_alert() {
    // One blip (timeout, antenna busy) between good checks must not send
    // mesh_unreachable + mesh_reachable; two consecutive failures do (see above).
    let cudy = fake_cudy(
        vec![
            json(SAMPLE.to_string()),
            ResponseTemplate::new(500).set_body_string("boom"),
            json(SAMPLE.to_string()),
        ],
        2, // the failed fetch forces a fresh login
    )
    .await;
    let wh = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200))
        .expect(0)
        .mount(&wh)
        .await;
    let cfg = mesh_cfg(cudy.uri());
    let client = CudyClient::new(&cfg).unwrap();
    let webhook = WebhookClient::new(format!("{}/wh", wh.uri())).unwrap();
    let mut state = MeshState::new();
    let mut checks = Vec::new();
    for _ in 0..3 {
        checks.push(run_mesh_check(&cfg, &client, &mut state, &webhook, &SystemClock).await);
    }
    assert!(
        matches!(checks[1].check, MeshCheck::Unreachable(_)),
        "{:?}",
        checks[1].check
    );
    wh.verify().await;
}

#[tokio::test]
async fn slow_antenna_is_bounded_by_the_check_limit() {
    // The mesh check runs inside the MikroTik poll loop: a hanging antenna must not
    // stall it beyond the overall check limit.
    let cudy = fake_cudy(
        vec![json(SAMPLE.to_string()).set_delay(std::time::Duration::from_secs(5))],
        1,
    )
    .await;
    let wh = MockServer::start().await;
    let cfg = mesh_cfg(cudy.uri());
    let client = CudyClient::new(&cfg).unwrap();
    let webhook = WebhookClient::new(format!("{}/wh", wh.uri())).unwrap();
    let mut state = MeshState::new();
    let started = std::time::Instant::now();
    let r = run_mesh_check_within(
        &cfg,
        &client,
        &mut state,
        &webhook,
        &SystemClock,
        std::time::Duration::from_millis(300),
    )
    .await;
    assert!(
        started.elapsed() < std::time::Duration::from_secs(2),
        "{:?}",
        started.elapsed()
    );
    let MeshCheck::Unreachable(err) = &r.check else {
        panic!("{:?}", r.check)
    };
    assert!(err.contains("no answer within"), "{}", err);
}

#[tokio::test]
async fn url_by_dns_name_sends_the_antennas_own_host_name() {
    // The firmware redirects (307 to http://cudyap.net) any request whose Host is neither
    // its IP nor `cudyap.net`, so a DNS-name url must not leak that name into Host.
    let cudy = fake_cudy(vec![json(SAMPLE.to_string())], 1).await;
    Mock::given(|r: &Request| {
        r.headers.get("host").and_then(|h| h.to_str().ok()) != Some("cudyap.net")
    })
    .respond_with(
        ResponseTemplate::new(307).insert_header("location", "http://cudyap.net/cgi-bin/luci"),
    )
    .with_priority(1)
    .mount(&cudy)
    .await;
    let wh = MockServer::start().await;
    let cfg = mesh_cfg(format!("http://localhost:{}", cudy.address().port()));
    let client = CudyClient::new(&cfg).unwrap();
    let webhook = WebhookClient::new(format!("{}/wh", wh.uri())).unwrap();
    let r = run_mesh_check(&cfg, &client, &mut MeshState::new(), &webhook, &SystemClock).await;
    assert!(matches!(r.check, MeshCheck::Checked(_)), "{:?}", r.check);
}

#[tokio::test]
async fn unreachable_says_nobody_watches_and_repeats_hourly() {
    // 5 min interval: alert on the 2nd failed check, reminders 12 and 24 checks later.
    let cudy = MockServer::start().await; // answers 404 to everything
    let wh = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200))
        .mount(&wh)
        .await;
    let cfg = mesh_cfg(cudy.uri());
    let good = fake_cudy(vec![json(SAMPLE.to_string())], 1).await;
    let good_client = CudyClient::new(&mesh_cfg(good.uri())).unwrap();
    let client = CudyClient::new(&cfg).unwrap();
    let webhook = WebhookClient::new(format!("{}/wh", wh.uri())).unwrap();
    let clock = TestClock::new();
    let mut state = MeshState::new();
    run_mesh_check(&cfg, &good_client, &mut state, &webhook, &clock).await;
    let mut fired_at = Vec::new();
    for n in 1..=27 {
        clock.advance(300);
        if run_mesh_check(&cfg, &client, &mut state, &webhook, &clock)
            .await
            .fires
            > 0
        {
            fired_at.push(n);
        }
    }
    assert_eq!(fired_at, vec![2, 14, 26]);
    for r in wh.received_requests().await.unwrap() {
        let v: serde_json::Value = serde_json::from_slice(&r.body).unwrap();
        assert_eq!(v["event"], "mesh_unreachable");
        let text = v["text"].as_str().unwrap();
        assert!(text.contains("antennas are NOT being watched"), "{}", text);
    }
}

#[tokio::test]
async fn unreachable_since_startup_is_reminded_too() {
    // Check 1 is only in the startup summary; the reminder follows an hour later.
    let cudy = MockServer::start().await;
    let wh = MockServer::start().await;
    webhook_expect(&wh, serde_json::json!({ "event": "mesh_unreachable" }), 1).await;
    let cfg = mesh_cfg(cudy.uri());
    let client = CudyClient::new(&cfg).unwrap();
    let webhook = WebhookClient::new(format!("{}/wh", wh.uri())).unwrap();
    let clock = TestClock::new();
    let mut state = MeshState::new();
    let mut fired_at = Vec::new();
    for n in 1..=14 {
        clock.advance(300);
        if run_mesh_check(&cfg, &client, &mut state, &webhook, &clock)
            .await
            .fires
            > 0
        {
            fired_at.push(n);
        }
    }
    assert_eq!(fired_at, vec![13]);
    wh.verify().await;
}

/// Run one check per clients answer (300 s apart) against a webhook that answers `codes` in
/// order (then 200). Returns every posted event with the code it got.
async fn posts(
    clients: Vec<ResponseTemplate>,
    logins: u64,
    codes: Vec<u16>,
) -> Vec<serde_json::Value> {
    let checks = clients.len();
    let cudy = fake_cudy(clients, logins).await;
    let wh = MockServer::start().await;
    let mut answers: Vec<_> = codes.into_iter().map(ResponseTemplate::new).collect();
    answers.push(ResponseTemplate::new(200));
    Mock::given(method("POST"))
        .respond_with(Seq::new(answers))
        .mount(&wh)
        .await;
    let cfg = mesh_cfg(cudy.uri());
    let client = CudyClient::new(&cfg).unwrap();
    let webhook = WebhookClient::new(wh.uri()).unwrap();
    let clock = TestClock::new();
    let mut state = MeshState::new();
    for _ in 0..checks {
        run_mesh_check(&cfg, &client, &mut state, &webhook, &clock).await;
        clock.advance(300);
    }
    wh.received_requests()
        .await
        .unwrap()
        .iter()
        .map(|r| serde_json::from_slice(&r.body).unwrap())
        .collect()
}

fn events(posts: &[serde_json::Value]) -> Vec<&str> {
    posts.iter().map(|p| p["event"].as_str().unwrap()).collect()
}

fn good() -> ResponseTemplate {
    json(SAMPLE.to_string())
}

fn boom() -> ResponseTemplate {
    ResponseTemplate::new(500).set_body_string("boom")
}

#[tokio::test]
async fn mesh_fault_is_retried_after_503_and_404() {
    let bad = || json(sample_with(|v| stage_on_wlan(v)));
    let p = posts(vec![good(), bad(), bad(), bad(), bad()], 1, vec![503, 404]).await;
    assert_eq!(events(&p), ["mesh_fault"; 3]);
}

#[tokio::test]
async fn mesh_unreachable_and_reachable_are_retried_after_503() {
    let p = posts(
        vec![
            good(),
            boom(),
            boom(),
            boom(),
            boom(),
            good(),
            good(),
            good(),
        ],
        5,
        vec![503, 200, 503],
    )
    .await;
    assert_eq!(
        events(&p),
        [
            "mesh_unreachable", // 503
            "mesh_unreachable",
            "mesh_reachable", // 503
            "mesh_reachable"
        ]
    );
    let text = p[3]["text"].as_str().unwrap();
    assert!(text.contains("not watched for 20 min"), "{}", text);
}

#[tokio::test]
async fn faulty_node_that_gets_worse_alerts_again() {
    let auto = |backhaul: &'static str| {
        json(sample_with(move |v| {
            v[1]["sysreport"]["meshtype"] = "auto".into();
            v[1]["sysreport"]["backhaul"] = backhaul.into();
        }))
    };
    let p = posts(
        vec![
            good(),
            auto("eth"),
            auto("eth"),       // unchanged: quiet
            auto("5G WiFi"),   // off the cable
            auto("2.4G WiFi"), // only the band changed: quiet
            json(sample_with(|v| {
                v.remove(1);
            })),
            good(),
        ],
        1,
        vec![],
    )
    .await;
    let texts: Vec<_> = p.iter().map(|e| e["text"].as_str().unwrap()).collect();
    assert_eq!(
        texts,
        [
            "📡 Mesh — STAGE: meshtype auto (expected wired)",
            "📡 Mesh — STAGE: meshtype auto, backhaul 5G WiFi (expected wired, eth)",
            "📡 Mesh — STAGE: missing",
            "✅ Mesh — STAGE: OK (meshtype wired, backhaul eth)",
        ]
    );
}

#[tokio::test]
async fn answer_without_the_root_is_a_failed_check_not_missing_nodes() {
    let rootless = || {
        json(sample_with(|v| {
            v.remove(0);
        }))
    };
    let p = posts(vec![good(), json("[]".into()), good()], 2, vec![]).await;
    assert!(p.is_empty(), "{:?}", p);
    let p = posts(vec![good(), json("[]".into()), rootless()], 2, vec![]).await;
    assert_eq!(events(&p), ["mesh_unreachable"]);
    assert!(
        p[0]["error"].as_str().unwrap().contains("FOH1"),
        "{:?}",
        p[0]
    );
}

#[tokio::test]
async fn session_answering_something_else_is_healed_by_a_fresh_login() {
    // Not a 403 or login page, so it is not recognised as an expired session.
    let p = posts(vec![good(), json("{}".into()), good()], 2, vec![]).await;
    assert!(p.is_empty(), "{:?}", p);
}

#[tokio::test]
async fn mesh_fault_that_ended_before_it_could_be_delivered_is_told_as_recovered() {
    let bad = || json(sample_with(|v| stage_on_wlan(v)));
    let p = posts(
        vec![good(), bad(), bad(), good(), good(), good()],
        1,
        vec![503, 503, 503],
    )
    .await;
    assert_eq!(
        events(&p),
        [
            "mesh_fault",     // 503
            "mesh_fault",     // 503
            "mesh_recovered", // 503
            "mesh_recovered"
        ]
    );
}

// #26: the mesh check has its own, longer interval; a held fault must still be told in the end.
#[tokio::test]
async fn flapping_node_is_told_three_times_and_a_lasting_fault_after_an_hour() {
    let bad = || json(sample_with(|v| stage_on_wlan(v)));
    let mut answers = vec![good()];
    for _ in 0..5 {
        answers.extend([bad(), good()]);
    }
    let p = posts(answers.clone(), 1, vec![]).await;
    assert_eq!(events(&p), ["mesh_fault", "mesh_recovered"].repeat(3));
    // Ends faulty: held for 60 minutes = 12 checks.
    answers.extend((0..12).map(|_| bad()));
    let p = posts(answers.clone(), 1, vec![]).await;
    assert_eq!(p.len(), 6);
    answers.extend([bad(), bad()]);
    let p = posts(answers, 1, vec![]).await;
    assert_eq!(p.len(), 7);
    assert_eq!(p[6]["event"], "mesh_fault");
}

// Second review of PR #27: the WiFi band changes by itself and is not another fault.
#[tokio::test]
async fn lasting_fault_with_a_changing_band_is_told_after_an_hour() {
    let band = |b: &str| {
        let b = b.to_string();
        json(sample_with(move |v| {
            v[1]["sysreport"]["backhaul"] = b.clone().into()
        }))
    };
    let mut answers = vec![good()];
    for b in ["wlan0", "wlan1"].repeat(3) {
        answers.extend([band(b), good()]);
    }
    let before = posts(answers.clone(), 1, vec![]).await.len();
    for _ in 0..8 {
        answers.extend([band("wlan0"), band("wlan1")]);
    }
    let p = posts(answers, 1, vec![]).await;
    assert_eq!(p.len(), before + 1, "{:?}", events(&p));
    assert_eq!(p[before]["event"], "mesh_fault");
}

#[tokio::test]
async fn one_failed_mesh_read_does_not_restart_the_hour() {
    let bad = || json(sample_with(|v| stage_on_wlan(v)));
    let mut answers = vec![good()];
    for _ in 0..3 {
        answers.extend([bad(), good()]);
    }
    answers.extend((0..5).map(|_| bad()));
    answers.push(boom());
    answers.extend((0..7).map(|_| bad()));
    let p = posts(answers, 2, vec![]).await;
    assert_eq!(p.len(), 7, "{:?}", events(&p));
}
