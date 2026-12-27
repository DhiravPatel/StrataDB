//! The compaction write throttle over HTTP and in the server's control loop
//! (spec STRATA-SYS-04-022, ADR-0059): read and set it live (audited,
//! validated, cluster permissions), see it in `/metrics`, and the idle
//! boost follows foreground load.

#![allow(clippy::unwrap_used, clippy::expect_used)] // test code: panics are failures

use std::collections::BTreeSet;
use std::sync::Arc;

use serde_json::{json, Value};
use stratadb_common::TenantId;
use stratadb_server::auth::{Permission, TokenStore};
use stratadb_server::{foreground_idle, router, validate_merge_rate, AppState, ServerConfig};
use stratadb_storage::throttle::{DEFAULT_RATE, IDLE_BOOST};
use stratadb_storage::{Durability, Engine, EngineOptions};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

struct Srv {
    addr: std::net::SocketAddr,
    state: AppState,
    engine: Arc<Engine>,
    reader: String,
    admin: String,
    writer: String,
    dir: tempfile::TempDir,
}

async fn start() -> Srv {
    let dir = tempfile::tempdir().unwrap();
    let mut store = TokenStore::load(dir.path()).unwrap();
    let mut mk = |t: &str, p: &[Permission]| {
        store
            .create(
                TenantId::new(t).unwrap(),
                p.iter().copied().collect::<BTreeSet<_>>(),
                None,
                None,
            )
            .unwrap()
            .1
    };
    let reader = mk("ops", &[Permission::ClusterRead]);
    let admin = mk("ops", &[Permission::ClusterAdmin]);
    let writer = mk("tenant-a", &[Permission::Ingest, Permission::Query]);
    let mut o = EngineOptions::new(dir.path().join("data"));
    o.wal.durability = Durability::Sync;
    o.background = false;
    let engine = Arc::new(Engine::open(o).unwrap());
    let state = AppState::new(
        Arc::clone(&engine),
        TokenStore::load(dir.path()).unwrap(),
        ServerConfig::default(),
    )
    .with_audit(stratadb_server::audit::AuditLog::open(dir.path()).unwrap());
    let app = router(state.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    Srv {
        addr,
        state,
        engine,
        reader,
        admin,
        writer,
        dir,
    }
}

async fn http(s: &Srv, method: &str, path: &str, token: &str, body: &str) -> (u16, String) {
    let mut c = tokio::net::TcpStream::connect(s.addr).await.unwrap();
    let msg = format!(
        "{method} {path} HTTP/1.1\r\nHost: x\r\nConnection: close\r\nAuthorization: Bearer {token}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    );
    c.write_all(msg.as_bytes()).await.unwrap();
    let mut buf = Vec::new();
    c.read_to_end(&mut buf).await.unwrap();
    let text = String::from_utf8_lossy(&buf).into_owned();
    let body = text
        .split_once("\r\n\r\n")
        .map(|(_, b)| b.to_owned())
        .unwrap_or_default();
    (text[9..12].parse().unwrap(), body)
}

const PATH: &str = "/api/v1/admin/compaction/throttle";

#[tokio::test(flavor = "multi_thread")]
async fn the_throttle_is_visible_and_settable_live() {
    let s = start().await;
    // Read: cluster.read.
    let (st, b) = http(&s, "GET", PATH, &s.reader, "").await;
    assert_eq!(st, 200, "{b}");
    let v: Value = serde_json::from_str(&b).unwrap();
    assert_eq!(v["configured"], Value::Null, "automatic by default");
    assert_eq!(v["rate"], DEFAULT_RATE);
    let (st, _) = http(&s, "GET", PATH, &s.writer, "").await;
    assert_eq!(st, 403);

    // Set: cluster.admin only, validated, audited, effective at once.
    let body = json!({"max_write_bytes_per_sec": 50 << 20}).to_string();
    let (st, _) = http(&s, "PUT", PATH, &s.reader, &body).await;
    assert_eq!(st, 403);
    for bad in [
        json!({"max_write_bytes_per_sec": 1000}),
        json!({"max_write_bytes_per_sec": -1}),
        json!({"rate": 5}),
    ] {
        let (st, b) = http(&s, "PUT", PATH, &s.admin, &bad.to_string()).await;
        assert_eq!(st, 400, "{bad}: {b}");
    }
    let (st, b) = http(&s, "PUT", PATH, &s.admin, &body).await;
    assert_eq!(st, 200, "{b}");
    let v: Value = serde_json::from_str(&b).unwrap();
    assert_eq!(
        (v["configured"].clone(), v["rate"].clone()),
        (json!(50 << 20), json!(50 << 20))
    );
    assert_eq!(s.engine.stats().merge_throttle.rate, 50 << 20);
    let audit = std::fs::read_to_string(s.dir.path().join("audit").join("audit.log")).unwrap();
    assert!(audit.contains("admin_compaction_throttle"), "audited");

    // Metrics show the rate in force.
    let (st, text) = http(&s, "GET", "/api/v1/metrics", &s.reader, "").await;
    assert_eq!(st, 200);
    for series in [
        format!("stratadb_merge_write_rate_bytes {}", 50 << 20),
        "stratadb_merge_throttled_bytes_total 0".to_owned(),
        "stratadb_merge_throttle_wait_seconds_total 0".to_owned(),
        "stratadb_merge_throttle_bypass_foreground_total 0".to_owned(),
        "stratadb_merge_throttle_bypass_close_total 0".to_owned(),
        "stratadb_device_write_bandwidth_bytes 0".to_owned(),
        // Unlimited by default (ADR-0071).
        "stratadb_merge_read_rate_bytes 0".to_owned(),
        "stratadb_merge_cpu_limit_percent 0".to_owned(),
        "stratadb_maintenance_paused_total 0".to_owned(),
        "stratadb_retention_failures_total 0".to_owned(),
    ] {
        assert!(text.contains(&series), "missing {series}");
    }

    // Unlimited, then automatic again.
    let (st, b) = http(
        &s,
        "PUT",
        PATH,
        &s.admin,
        r#"{"max_write_bytes_per_sec": 0}"#,
    )
    .await;
    assert_eq!(st, 200, "{b}");
    assert_eq!(s.engine.stats().merge_throttle.rate, 0);
    let (st, _) = http(
        &s,
        "PUT",
        PATH,
        &s.admin,
        r#"{"max_write_bytes_per_sec": null}"#,
    )
    .await;
    assert_eq!(st, 200);
    assert_eq!(s.engine.stats().merge_throttle.configured, None);
}

#[tokio::test(flavor = "multi_thread")]
async fn the_rate_is_boosted_only_while_foreground_is_idle() {
    let s = start().await;
    let base = s.engine.stats().merge_throttle.rate;
    let mut last = 0;
    // Nothing running, nothing written: boosted.
    assert!(tokio::task::block_in_place(|| s
        .state
        .merge_boost_tick(&mut last)));
    assert_eq!(
        s.engine.stats().merge_throttle.rate,
        base * IDLE_BOOST as u64
    );
    // Ingest between ticks: back to the base rate.
    let (st, b) = http(
        &s,
        "POST",
        "/api/v1/ingest",
        &s.writer,
        &json!([{"service": "api", "body": "x"}]).to_string(),
    )
    .await;
    assert_eq!(st, 200, "{b}");
    assert!(!tokio::task::block_in_place(|| s
        .state
        .merge_boost_tick(&mut last)));
    assert_eq!(s.engine.stats().merge_throttle.rate, base);
    // Quiet again on the next tick.
    assert!(tokio::task::block_in_place(|| s
        .state
        .merge_boost_tick(&mut last)));
}

#[test]
fn idle_and_rate_rules() {
    assert!(foreground_idle(0, 0, 0));
    assert!(!foreground_idle(1, 0, 0));
    assert!(!foreground_idle(0, 1, 0));
    assert!(!foreground_idle(0, 0, 1));
    for ok in [None, Some(0), Some(1 << 20), Some(1 << 40)] {
        assert!(validate_merge_rate(ok).is_ok(), "{ok:?}");
    }
    for bad in [Some(1), Some((1 << 20) - 1), Some((1 << 40) + 1)] {
        assert!(validate_merge_rate(bad).is_err(), "{bad:?}");
    }
}
