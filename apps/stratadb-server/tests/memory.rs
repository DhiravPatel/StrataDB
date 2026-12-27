//! Server memory accounting over HTTP (spec VIII.5.2, STRATA-SYS-05-007/009,
//! ARCH-01-006): per-tenant query memory quotas fail queries with
//! `MEMORY_LIMIT_EXCEEDED` without naming other tenants, reservations return
//! to zero after every query, ingest memory is tracked in its own region,
//! and the tree, budget and RSS gap are visible to operators.

#![allow(clippy::unwrap_used, clippy::expect_used)] // test code: panics are failures

use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::Duration;

use serde_json::{json, Value};
use stratadb_common::TenantId;
use stratadb_server::auth::{Permission, TokenStore};
use stratadb_server::memory::{MemorySettings, ServerMemory};
use stratadb_server::{router, AppState, Quotas, ServerConfig, TenantQuota};
use stratadb_storage::{Durability, Engine, EngineOptions};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

struct Srv {
    addr: std::net::SocketAddr,
    small: String,
    big: String,
    ops: String,
    mem: Arc<ServerMemory>,
    engine: Arc<Engine>,
    _dir: tempfile::TempDir,
}

async fn start() -> Srv {
    start_with(|_, _, _| ()).await
}

async fn start_with(
    tweak: impl FnOnce(&mut MemorySettings, &mut EngineOptions, &mut ServerConfig),
) -> Srv {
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
    let small = mk("small", &[Permission::Ingest, Permission::Query]);
    let big = mk("big", &[Permission::Ingest, Permission::Query]);
    let ops = mk("ops", &[Permission::ClusterRead]);
    let mut quotas = Quotas::default();
    quotas.tenants.insert(
        "small".into(),
        TenantQuota {
            query_memory_bytes: Some(32 << 10),
            ..Default::default()
        },
    );
    let mut settings = MemorySettings {
        max_server_memory_bytes: Some(1 << 30),
        ..MemorySettings::default()
    };
    let mut o = EngineOptions::new(dir.path().join("data"));
    o.wal.durability = Durability::Sync;
    o.background = false;
    let mut cfg = ServerConfig {
        quotas: quotas.clone(),
        ..ServerConfig::default()
    };
    tweak(&mut settings, &mut o, &mut cfg);
    let plan = settings.plan(None).unwrap();
    let mem = ServerMemory::new(plan, quotas);
    o.memory = Some(Arc::clone(&mem.ingest));
    o.cache_memory = Some(Arc::clone(&mem.cache));
    o.background_memory = Some(Arc::clone(&mem.background));
    let engine = Arc::new(Engine::open(o).unwrap());
    let app = router(
        AppState::new(
            Arc::clone(&engine),
            TokenStore::load(dir.path()).unwrap(),
            cfg,
        )
        .with_memory(Arc::clone(&mem)),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    Srv {
        addr,
        small,
        big,
        ops,
        mem,
        engine,
        _dir: dir,
    }
}

async fn http(
    s: &Srv,
    method: &str,
    path: &str,
    token: &str,
    ctype: &str,
    body: &str,
) -> (u16, String) {
    let mut c = tokio::net::TcpStream::connect(s.addr).await.unwrap();
    let msg = format!(
        "{method} {path} HTTP/1.1\r\nHost: x\r\nConnection: close\r\nAuthorization: Bearer {token}\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\n\r\n{body}",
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

async fn query(s: &Srv, token: &str, sql: &str) -> (u16, Value) {
    let (st, b) = http(
        s,
        "POST",
        "/api/v1/query",
        token,
        "application/json",
        &json!({"query": sql}).to_string(),
    )
    .await;
    (
        st,
        serde_json::from_str(&b).unwrap_or_else(|e| panic!("{e}: {b}")),
    )
}

async fn ingest(s: &Srv, token: &str, n: usize) {
    let body: String = (0..n)
        .map(|i| json!({"service": "api", "trace_id": format!("{i:032x}"), "body": format!("request {i} handled with a fairly long message body")}).to_string() + "\n")
        .collect();
    let (st, b) = http(
        s,
        "POST",
        "/api/v1/ingest/batch",
        token,
        "application/x-ndjson",
        &body,
    )
    .await;
    assert_eq!(st, 200, "{b}");
}

/// A batch that can never fit the ingest region must be split: retrying it, as
/// for a region that is full now, would go on forever.
#[tokio::test(flavor = "multi_thread")]
async fn oversized_ingest_batch_is_not_retryable() {
    let s = start().await;
    s.mem.ingest.set_limit(64 << 10);
    let line = json!({"body": "x".repeat(100)}).to_string() + "\n";
    let path = "/api/v1/ingest/batch";
    let ndjson = "application/x-ndjson";
    let (st, b) = http(&s, "POST", path, &s.small, ndjson, &line.repeat(2000)).await;
    let v: Value = serde_json::from_str(&b).unwrap();
    assert_eq!((st, &v["retryable"]), (413, &json!(false)), "{v}");
    let msg = v["message"].as_str().unwrap();
    assert!(msg.contains("send smaller batches"), "{msg}");
    let (st, b) = http(&s, "POST", path, &s.small, ndjson, &line).await;
    assert_eq!(st, 200, "{b}");
}

/// Ingest requests that wait for memory (ADR-0073) and queries that wait for it
/// or continue on disk (ADR-0066) share one limit. Neither waits for the other
/// for good: each request ends, well or worth repeating, within what it may
/// wait, and everything is given back.
#[tokio::test(flavor = "multi_thread")]
async fn ingest_and_spilling_queries_do_not_block_each_other() {
    const STUCK: Duration = Duration::from_secs(60);
    let s = start_with(|m, o, c| {
        m.wait_timeout = Duration::from_secs(2);
        o.write_stall_timeout = Duration::from_secs(2);
        o.background = true;
        c.spill_max_bytes_per_query = 256 << 20;
        c.spill_max_bytes_total = 256 << 20;
    })
    .await;
    const ROWS: usize = 20_000;
    ingest(&s, &s.big, ROWS).await;
    s.engine.flush().unwrap();
    let sql = "SELECT trace_id, count(*) AS n FROM logs WHERE service = 'api' \
               GROUP BY trace_id ORDER BY trace_id LIMIT 3";
    // Far less than the queries need together, and than all requests need.
    s.mem.root.set_limit(s.mem.root.used() + (3 << 20));
    let s = Arc::new(s);
    let mut tasks = tokio::task::JoinSet::new();
    for n in 0..8 {
        let s = Arc::clone(&s);
        tasks.spawn(async move {
            let (mut done, mut refused, mut spilled) = (0, 0, 0);
            for _ in 0..4 {
                let (st, v) = if n % 2 == 0 {
                    query(&s, &s.big, sql).await
                } else {
                    let row = json!({"service": "other", "body": "x".repeat(300)}).to_string();
                    let body = (row + "\n").repeat(1000);
                    let path = "/api/v1/ingest/batch";
                    let kind = "application/x-ndjson";
                    let (st, b) = http(&s, "POST", path, &s.big, kind, &body).await;
                    (st, serde_json::from_str(&b).unwrap())
                };
                if st == 200 {
                    done += 1;
                    spilled += v["stats"]["spill_bytes"].as_u64().unwrap_or(0);
                    if n % 2 == 0 {
                        assert_eq!(v["rows"].as_array().unwrap().len(), 3);
                    }
                } else {
                    assert_eq!((st, &v["retryable"]), (429, &json!(true)), "{v}");
                    refused += 1;
                }
            }
            (n % 2 == 0, done, refused, spilled)
        });
    }
    let all = tokio::time::timeout(STUCK, tasks.join_all()).await;
    let all = all.expect("requests block each other");
    eprintln!("(query, done, refused, spilled): {all:?}");
    for queries in [true, false] {
        let done: usize = all.iter().filter(|t| t.0 == queries).map(|t| t.1).sum();
        assert!(
            done > 0,
            "no {} came through",
            ["ingest", "query"][usize::from(queries)]
        );
    }
    assert!(all.iter().any(|t| t.3 > 0), "nothing continued on disk");
    assert_eq!(s.mem.query.used(), 0);
    assert_eq!(s.engine.spill_area().stats().bytes_in_use, 0);
    s.engine.flush().unwrap();
    assert_eq!(s.mem.ingest.used(), 0);
    // Alone, each gets on.
    let (st, v) = query(
        &s,
        &s.big,
        "SELECT count(*) AS n FROM logs WHERE service = 'api'",
    )
    .await;
    assert_eq!((st, &v["rows"][0]["n"]), (200, &json!(ROWS)), "{v}");
    ingest(&s, &s.big, 100).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn tenant_quotas_regions_and_visibility() {
    let s = start().await;
    ingest(&s, &s.small, 2000).await;
    ingest(&s, &s.big, 2000).await;
    // Ingest memory is held in its own region until flushed.
    assert!(s.mem.ingest.used() > 0);
    assert_eq!(s.mem.query.used(), 0);

    // The big tenant's query fits; the small tenant's quota (32 KiB) does not
    // cover the trace ids of its rows, which a query copies.
    let copies = "SELECT count(*) FROM logs WHERE trace_id = 'x'";
    let (st, v) = query(&s, &s.big, copies).await;
    assert_eq!(st, 200, "{v}");
    let (st, v) = query(&s, &s.small, copies).await;
    assert_eq!(st, 429, "{v}");
    assert_eq!(v["error"], "resource_exhausted");
    let msg = v["message"].as_str().unwrap();
    assert!(
        msg.contains(
            "MEMORY_LIMIT_EXCEEDED: process/query/tenant:small would exceed its limit of 32.0 KiB"
        ),
        "{msg}"
    );
    // No other query holds memory: this one alone is over the quota.
    assert_eq!(v["retryable"], false, "{v}");
    assert!(!msg.contains("tenant:big"), "{msg}");
    // Every reservation was returned.
    assert_eq!(s.mem.query.used(), 0);
    // A query without that column fits the small quota, and so does one that
    // shares a column with the memtable instead of copying it (ADR-0033).
    for sql in [
        "SELECT count(*) FROM logs",
        "SELECT count(*) FROM logs WHERE body != 'x'",
    ] {
        let (st, v) = query(&s, &s.small, sql).await;
        assert_eq!(st, 200, "{v}");
        assert_eq!(v["rows"][0]["count(*)"], 2000);
    }

    // Operators see the budget and the tree (tenants included).
    let (st, b) = http(
        &s,
        "GET",
        "/api/v1/admin/memory",
        &s.ops,
        "application/json",
        "",
    )
    .await;
    assert_eq!(st, 200, "{b}");
    let m: Value = serde_json::from_str(&b).unwrap();
    assert_eq!(m["plan"]["budget"], 1u64 << 30);
    // The elastic cache pool and the pressure reading (ADR-0058).
    let cache_min = m["plan"]["cache_min"].as_u64().unwrap();
    assert_eq!(
        m["cache_pool"]["stats"]["min_bytes"].as_u64(),
        Some(cache_min)
    );
    assert_eq!(
        m["plan"]["query_elastic"].as_u64().unwrap(),
        m["plan"]["query"].as_u64().unwrap() + m["plan"]["cache"].as_u64().unwrap() - cache_min
    );
    assert!(m["cache_pool"]["caches"].is_array());
    assert_eq!(m["pressure"]["under_pressure"], false);
    let regions: Vec<&str> = m["tree"]["children"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["name"].as_str().unwrap())
        .collect();
    for r in ["control", "ingest", "cache", "background", "query"] {
        assert!(regions.contains(&r), "{regions:?}");
    }
    let pool = m["tree"]["children"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["name"] == "query")
        .unwrap();
    assert!(pool["peak"].as_u64().unwrap() > 0);
    let tenants: Vec<&str> = pool["children"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["name"].as_str().unwrap())
        .collect();
    assert!(
        tenants.contains(&"tenant:small") && tenants.contains(&"tenant:big"),
        "{tenants:?}"
    );
    // Tenants cannot read it.
    let (st, _) = http(
        &s,
        "GET",
        "/api/v1/admin/memory",
        &s.small,
        "application/json",
        "",
    )
    .await;
    assert_eq!(st, 403);

    // Metrics.
    s.mem.sample();
    let (st, text) = http(&s, "GET", "/api/v1/metrics", &s.ops, "text/plain", "").await;
    assert_eq!(st, 200);
    for series in [
        "strata_memory_tracked_bytes{region=\"ingest\"}",
        "strata_memory_limit_bytes{region=\"query\"}",
        "strata_memory_budget_bytes 1073741824",
        "strata_memory_resident_bytes ",
        "strata_memory_untracked_bytes ",
        "strata_cache_pool_bytes{kind=\"min\"} ",
        "strata_cache_pool_shrinks_total{reason=\"demand\"} ",
        "strata_memory_pressure 0",
    ] {
        assert!(text.contains(series), "missing {series}");
    }
    let resident: u64 = text
        .lines()
        .find_map(|l| l.strip_prefix("strata_memory_resident_bytes "))
        .unwrap()
        .parse()
        .unwrap();
    assert!(resident > 0);
}
