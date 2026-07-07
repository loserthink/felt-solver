//! Spins up the real HTTP server, POSTs a small spot, polls until solved, and
//! checks the returned `Solution` against the contract's shape plus
//! ADR-003's exploitability target.
//!
//! Scope note: the integration spot is TURN-ROOTED (4-card board), not
//! flop-rooted. A full flop-rooted tree_config_version=1 solve (three
//! streets of chance nodes) costs roughly 150-300ms *per CFR iteration*
//! regardless of range size - full convergence (up to 1000 iterations) can
//! take several minutes wall-clock, which is incompatible with keeping
//! `cargo test` under ~2 minutes. Street-rooted games are explicitly smaller
//! in ADR-003 ("MBs to low hundreds of MBs... the remaining tree is small"),
//! and were measured at ~1-1.5 *milliseconds* per iteration, converging to
//! target exploitability in ~1.3 seconds. The service itself fully supports
//! flop-rooted solves (see README "Observed solve timings"); this test just
//! doesn't exercise that path to keep CI fast.

use std::net::TcpListener as StdTcpListener;
use std::sync::Arc;
use std::time::Duration;

use felt_solver::cache::{InMemorySolutionStore, SolveQueue};
use felt_solver::routes::{self, AppState};
use serde_json::{json, Value};

async fn spawn_server() -> String {
    let std_listener = StdTcpListener::bind("127.0.0.1:0").unwrap();
    std_listener.set_nonblocking(true).unwrap();
    let addr = std_listener.local_addr().unwrap();
    let listener = tokio::net::TcpListener::from_std(std_listener).unwrap();

    let store = Arc::new(InMemorySolutionStore::default());
    // Generous budget: the turn-rooted test spot measures ~0.02GB compressed.
    let queue = SolveQueue::spawn(store, 2, 16, 4 * 1024 * 1024 * 1024);
    let app = routes::router(AppState { queue });

    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    format!("http://{addr}")
}

fn small_spot() -> Value {
    json!({
        "variant": "NLHE",
        "pot_type": "srp",
        "position_pair": "BTNvBB",
        "stack_bucket_bb": 100,
        "board": "Kd7c2s9h",
        "line": "",
        "tree_config_version": 1
    })
}

#[tokio::test]
async fn solve_then_poll_returns_valid_solution() {
    let base = spawn_server().await;
    let client = reqwest::Client::new();

    // healthz
    let health = client
        .get(format!("{base}/healthz"))
        .send()
        .await
        .expect("healthz request failed");
    assert_eq!(health.status(), 200);

    // POST /solve -> expect 202 (queued) since cache is empty
    let resp = client
        .post(format!("{base}/solve"))
        .json(&small_spot())
        .send()
        .await
        .expect("solve request failed");
    assert_eq!(resp.status(), 202, "expected 202 Accepted on first request");
    let body: Value = resp.json().await.unwrap();
    let key = body["key"].as_str().expect("key present").to_string();
    assert!(matches!(
        body["status"].as_str(),
        Some("queued" | "solving")
    ));

    // Poll GET /solution/{key} until 200 or timeout.
    let deadline = std::time::Instant::now() + Duration::from_secs(60);
    let solution = loop {
        assert!(
            std::time::Instant::now() < deadline,
            "solve did not complete within test deadline"
        );

        let resp = client
            .get(format!("{base}/solution/{key}"))
            .send()
            .await
            .expect("poll request failed");

        match resp.status().as_u16() {
            200 => break resp.json::<Value>().await.unwrap(),
            202 => {
                let status_body: Value = resp.json().await.unwrap();
                assert!(matches!(
                    status_body["status"].as_str(),
                    Some("queued" | "solving")
                ));
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            422 => panic!("solve failed validation/budget: {:?}", resp.text().await),
            other => panic!("unexpected status {other}"),
        }
    };

    // --- Shape checks per api/solver_api.yaml Solution schema ---
    assert_eq!(solution["key"], json!(key));
    assert_eq!(solution["tree_config_version"], json!(1));
    assert!(solution["solver_version"]
        .as_str()
        .unwrap()
        .contains("postflop-solver"));

    let exploitability = solution["exploitability_pct_pot"]
        .as_f64()
        .expect("exploitability_pct_pot present");
    assert!(
        exploitability <= 0.3 + 1e-6,
        "exploitability {exploitability} exceeds ADR-003 target of 0.3% pot"
    );
    assert!(exploitability >= 0.0);

    let actions = solution["actions"].as_array().expect("actions present");
    assert!(!actions.is_empty(), "actions must not be empty");
    let num_actions = actions.len();

    let strategy = solution["strategy"].as_object().expect("strategy present");
    let evs = solution["evs_bb"].as_object().expect("evs_bb present");
    assert!(
        !strategy.is_empty(),
        "strategy must cover at least one combo"
    );
    assert_eq!(
        strategy.len(),
        evs.len(),
        "strategy and evs_bb must cover the same combos"
    );

    for (combo, freqs) in strategy {
        let freqs = freqs.as_array().unwrap_or_else(|| {
            panic!("strategy[{combo}] must be an array");
        });
        assert_eq!(
            freqs.len(),
            num_actions,
            "strategy[{combo}] must align to `actions`"
        );

        let sum: f64 = freqs.iter().map(|v| v.as_f64().unwrap()).sum();
        assert!(
            (sum - 1.0).abs() < 1e-3,
            "strategy[{combo}] frequencies must sum to ~1.0, got {sum}"
        );
        for f in freqs {
            let f = f.as_f64().unwrap();
            assert!(
                (-1e-6..=1.0 + 1e-6).contains(&f),
                "frequency out of [0,1]: {f}"
            );
        }

        let ev_row = evs
            .get(combo)
            .unwrap_or_else(|| panic!("evs_bb missing combo {combo}"))
            .as_array()
            .unwrap();
        assert_eq!(
            ev_row.len(),
            num_actions,
            "evs_bb[{combo}] must align to `actions`"
        );
    }
}

#[tokio::test]
async fn cache_hit_on_second_request() {
    let base = spawn_server().await;
    let client = reqwest::Client::new();

    let first = client
        .post(format!("{base}/solve"))
        .json(&small_spot())
        .send()
        .await
        .unwrap();
    assert_eq!(first.status(), 202);
    let key = first.json::<Value>().await.unwrap()["key"]
        .as_str()
        .unwrap()
        .to_string();

    let deadline = std::time::Instant::now() + Duration::from_secs(60);
    loop {
        assert!(std::time::Instant::now() < deadline, "solve timed out");
        let resp = client
            .get(format!("{base}/solution/{key}"))
            .send()
            .await
            .unwrap();
        if resp.status() == 200 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    // Re-POST the identical spot: should now be a cache hit (200, not 202).
    let second = client
        .post(format!("{base}/solve"))
        .json(&small_spot())
        .send()
        .await
        .unwrap();
    assert_eq!(second.status(), 200, "expected cache hit on identical spot");
}

#[tokio::test]
async fn unknown_key_returns_404() {
    let base = spawn_server().await;
    let client = reqwest::Client::new();
    let resp = client
        .get(format!("{base}/solution/does-not-exist"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 404);
}

#[tokio::test]
async fn invalid_spot_returns_422_with_field() {
    let base = spawn_server().await;
    let client = reqwest::Client::new();

    let mut spot = small_spot();
    spot["stack_bucket_bb"] = json!(75); // not in {20,40,60,100,150}

    let resp = client
        .post(format!("{base}/solve"))
        .json(&spot)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 422);
    let body: Value = resp.json().await.unwrap();
    assert_eq!(body["field"], json!("stack_bucket_bb"));
}
