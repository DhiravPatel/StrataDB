//! `GET /api/v1/admin/snapshots` and the snapshot metrics (spec
//! STRATA-SYS-17-005): operators see open snapshots and the obsolete bytes
//! retained; tenants cannot.

#![allow(clippy::unwrap_used, clippy::expect_used)] // test code: panics are failures

use std::collections::BTreeSet;
use std::sync::Arc;

use serde_json::Value;
use stratadb_common::TenantId;
use stratadb_server::auth::{Permission, TokenStore};
use stratadb_server::memory::{MemorySettings, ServerMemory};
use stratadb_server::{router, AppState, Quotas, ServerConfig};
use stratadb_storage::{Durability, Engine, EngineOptions};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

/// (status, headers, body)
async fn req(
    addr: std::net::SocketAddr,
    method: &str,
    path: &str,
    token: &str,
    body: &str,
) -> (u16, String, String) {
    let mut c = tokio::net::TcpStream::connect(addr).await.unwrap();
    let msg = format!(
        "{method} {path} HTTP/1.1\r\nHost: x\r\nConnection: close\r\nAuthorization: Bearer {token}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    );
    c.write_all(msg.as_bytes()).await.unwrap();
    let mut buf = Vec::new();
    c.read_to_end(&mut buf).await.unwrap();
    let text = String::from_utf8_lossy(&buf).into_owned();
    let status = text[9..12].parse().unwrap();
    let (head, body) = text.split_once("\r\n\r\n").unwrap_or((&text, ""));
    (status, head.to_ascii_lowercase(), body.to_owned())
}

#[tokio::test(flavor = "multi_thread")]
async fn operators_see_open_snapshots_and_retained_bytes() {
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
    let rw = mk("t", &[Permission::Ingest, Permission::Query]);
    let ops = mk("ops", &[Permission::ClusterRead]);
    let mut o = EngineOptions::new(dir.path().join("data"));
    o.wal.durability = Durability::Async;
    o.background = false;
    let engine = Arc::new(Engine::open(o).unwrap());
    // A snapshot held outside the API shows up with its holder.
    let held = engine.snapshot(&TenantId::new("t").unwrap());
    held.set_holder("query:report-1");
    let state = AppState::new(
        Arc::clone(&engine),
        TokenStore::load(dir.path()).unwrap(),
        ServerConfig::default(),
    );
    let app = router(state);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let (st, _, _) = req(addr, "GET", "/api/v1/admin/snapshots", &rw, "").await;
    assert_eq!(st, 403, "tenants cannot list other tenants' snapshots");
    let (st, _, b) = req(addr, "GET", "/api/v1/admin/snapshots", &ops, "").await;
    assert_eq!(st, 200, "{b}");
    let v: Value = serde_json::from_str(&b).unwrap();
    let open = v["logs"]["open"].as_array().unwrap();
    assert_eq!(open.len(), 1, "{v}");
    assert_eq!(open[0]["holder"], "query:report-1");
    assert_eq!(open[0]["tenant"], "t");
    for k in [
        "obsolete_segments",
        "obsolete_bytes",
        "disk_total_bytes",
        "obsolete_ratio",
        "warn",
    ] {
        assert!(!v["logs"][k].is_null(), "{k} in {v}");
    }
    let (_, _, text) = req(addr, "GET", "/api/v1/metrics", &ops, "").await;
    assert!(text.contains("strata_snapshots_open 1"), "metrics");
    assert!(text.contains("strata_obsolete_retained_bytes 0"));
    drop(held);
    let (_, _, text) = req(addr, "GET", "/api/v1/metrics", &ops, "").await;
    assert!(text.contains("strata_snapshots_open 0"));
}

#[tokio::test(flavor = "multi_thread")]
async fn repeated_queries_are_served_from_the_plan_cache() {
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
    let a = mk("a", &[Permission::Ingest, Permission::Query]);
    let b = mk("b", &[Permission::Ingest, Permission::Query]);
    let ops = mk("ops", &[Permission::ClusterRead]);
    let mut o = EngineOptions::new(dir.path().join("data"));
    o.wal.durability = Durability::Async;
    o.background = false;
    let engine = Arc::new(Engine::open(o).unwrap());
    let app = router(AppState::new(
        engine,
        TokenStore::load(dir.path()).unwrap(),
        ServerConfig::default(),
    ));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    for (tok, n) in [(&a, 3), (&b, 1)] {
        for i in 0..n {
            let (st, _, _) = req(
                addr,
                "POST",
                "/api/v1/ingest",
                tok,
                &format!(r#"{{"body":"x{i}"}}"#),
            )
            .await;
            assert_eq!(st, 200);
        }
    }
    let q = r#"{"query":"SELECT count(body) FROM logs"}"#;
    let run = |tok: String| async move {
        let (st, _, body) = req(addr, "POST", "/api/v1/query", &tok, q).await;
        assert_eq!(st, 200, "{body}");
        serde_json::from_str::<Value>(&body).unwrap()
    };
    let first = run(a.clone()).await;
    assert_eq!(first["stats"]["plan_cache"], "miss");
    let second = run(a.clone()).await;
    assert_eq!(second["stats"]["plan_cache"], "hit");
    assert_eq!(second["stats"]["plan_us"], 0.0);
    // Shared across tenants, but each runs on its own snapshot.
    let other = run(b.clone()).await;
    assert_eq!(other["stats"]["plan_cache"], "hit");
    assert_eq!(first["rows"][0]["count(body)"], 3);
    assert_eq!(other["rows"][0]["count(body)"], 1);
    // So is a query that only is written differently.
    let respelt = r#"{"query":"select COUNT( body )\n from logs -- again"}"#;
    let (_, _, body) = req(addr, "POST", "/api/v1/query", &b, respelt).await;
    let respelt: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(respelt["stats"]["plan_cache"], "hit", "{body}");
    assert_eq!(respelt["rows"], other["rows"]);
    let (st, _, body) = req(addr, "GET", "/api/v1/admin/caches", &ops, "").await;
    assert_eq!(st, 200, "{body}");
    let c: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(
        (
            c["plan_cache"]["hits"].as_u64(),
            c["plan_cache"]["misses"].as_u64()
        ),
        (Some(3), Some(1))
    );
    assert_eq!(c["plan_cache"]["top_fingerprints"][0]["hits"], 3);
    let (_, _, text) = req(addr, "GET", "/api/v1/metrics", &ops, "").await;
    assert!(text.contains("strata_plan_cache_hits_total 3"));
    // Estimated vs actual rows (STRATA-SYS-12-004): 3 memtable rows,
    // estimated exactly.
    assert_eq!(first["stats"]["est_rows"], 3);
    assert_eq!(first["stats"]["q_error"], 1.0);
    assert!(text.contains("strata_query_estimate_q_error_count 4"));
    // Per-operator cardinality estimates (STRATA-SYS-12-003/004,
    // ADR-0049): no filter, so the filter estimate is the row count; one
    // group without GROUP BY.
    assert_eq!(first["stats"]["est_rows_matched"], 3);
    assert_eq!(first["stats"]["est_groups"], 1);
    assert_eq!(first["stats"]["q_error_matched"], 1.0);
    assert_eq!(first["stats"]["q_error_groups"], 1.0);
    assert!(
        text.contains("strata_query_operator_q_error_count{operator=\"filter\"} 4"),
        "{text}"
    );
    assert!(text.contains("strata_query_operator_q_error_count{operator=\"aggregate\"} 4"));
}

/// A cursor belongs to the text it was given for. A page served with a plan
/// made for another spelling of the query neither takes that spelling's
/// cursors nor gives any that only that spelling could use.
#[tokio::test(flavor = "multi_thread")]
async fn a_cached_plan_keeps_cursors_with_the_text_of_their_query() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = TokenStore::load(dir.path()).unwrap();
    let rw = [Permission::Ingest, Permission::Query];
    let t = store
        .create(
            TenantId::new("t").unwrap(),
            rw.into_iter().collect::<BTreeSet<_>>(),
            None,
            None,
        )
        .unwrap()
        .1;
    let mut o = EngineOptions::new(dir.path().join("data"));
    o.wal.durability = Durability::Async;
    o.background = false;
    let engine = Arc::new(Engine::open(o).unwrap());
    let serve = |entries: usize| {
        let cfg = ServerConfig {
            plan_cache_entries: entries,
            ..ServerConfig::default()
        };
        router(AppState::new(
            Arc::clone(&engine),
            TokenStore::load(dir.path()).unwrap(),
            cfg,
        ))
    };
    // One server with a plan cache and one without, over the same data.
    let mut addrs = Vec::new();
    for app in [serve(100), serve(0)] {
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        addrs.push(l.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
    }
    let events: Vec<String> = (0..5).map(|i| format!(r#"{{"body":"x{i}"}}"#)).collect();
    let events = format!("[{}]", events.join(","));
    let (st, _, _) = req(addrs[0], "POST", "/api/v1/ingest", &t, &events).await;
    assert_eq!(st, 200);
    let page = |at: usize, sql: &str, cursor: Option<&str>| {
        let body = serde_json::json!({"query": sql, "page_size": 2, "cursor": cursor}).to_string();
        let (addr, t) = (addrs[at], t.clone());
        async move {
            let (st, _, b) = req(addr, "POST", "/api/v1/query", &t, &body).await;
            (st, serde_json::from_str::<Value>(&b).unwrap())
        }
    };
    let (upper, lower) = ("SELECT body FROM logs", "select body from logs");
    let (_, a) = page(0, upper, None).await;
    let (_, b) = page(0, lower, None).await;
    assert_eq!(a["stats"]["plan_cache"], "miss");
    assert_eq!(b["stats"]["plan_cache"], "hit");
    let (a, b) = (
        a["next_cursor"].as_str().unwrap(),
        b["next_cursor"].as_str().unwrap(),
    );
    // With the plan cached or not, each text continues with its own cursor.
    for at in [0, 1] {
        for (sql, own, foreign) in [(upper, a, b), (lower, b, a)] {
            let (st, v) = page(at, sql, Some(own)).await;
            assert_eq!(st, 200, "{v}");
            let want = serde_json::json!([{"body": "x2"}, {"body": "x3"}]);
            assert_eq!(v["rows"], want);
            let (st, v) = page(at, sql, Some(foreign)).await;
            assert_eq!((st, &v["error"]), (400, &Value::from("invalid_input")));
        }
    }
}

/// Queries answered from metadata scan nothing and are estimated to: the
/// estimate is of the rows they count. `EXPLAIN` runs nothing to compare.
#[tokio::test(flavor = "multi_thread")]
async fn estimates_of_queries_that_scan_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = TokenStore::load(dir.path()).unwrap();
    let mut mk = |p: &[Permission]| {
        let p = p.iter().copied().collect::<BTreeSet<_>>();
        store
            .create(TenantId::new("t").unwrap(), p, None, None)
            .unwrap()
            .1
    };
    let rw = mk(&[Permission::Ingest, Permission::Query]);
    let ops = mk(&[Permission::ClusterRead]);
    let mut o = EngineOptions::new(dir.path().join("data"));
    o.wal.durability = Durability::Async;
    o.background = false;
    let engine = Arc::new(Engine::open(o).unwrap());
    let app = router(AppState::new(
        Arc::clone(&engine),
        TokenStore::load(dir.path()).unwrap(),
        ServerConfig::default(),
    ));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    for flushed in [true, false] {
        let events: Vec<String> = (0..200)
            .map(|i| format!(r#"{{"body":"x{i}","event_time":"2026-11-20T10:00:00Z"}}"#))
            .collect();
        let events = format!("[{}]", events.join(","));
        let (st, _, b) = req(addr, "POST", "/api/v1/ingest", &rw, &events).await;
        assert_eq!(st, 200, "{b}");
        if flushed {
            engine.flush().unwrap();
        }
    }
    let run = |sql: &str| {
        let body = serde_json::json!({"query": sql}).to_string();
        let rw = rw.clone();
        async move {
            let (st, _, b) = req(addr, "POST", "/api/v1/query", &rw, &body).await;
            assert_eq!(st, 200, "{b}");
            serde_json::from_str::<Value>(&b).unwrap()["stats"].clone()
        }
    };
    let s = run("SELECT count(*) FROM logs").await;
    // The segment and each window of the memtable.
    assert!(s["sources_from_metadata"].as_u64() >= Some(2), "{s}");
    assert_eq!((&s["est_rows"], &s["rows_scanned"]), (&0.into(), &0.into()));
    assert_eq!(s["est_rows_matched"], 400, "{s}");
    assert_eq!(
        (&s["q_error"], &s["q_error_matched"]),
        (&1.0.into(), &1.0.into())
    );
    // Every source is out of the time range.
    let old = "FROM logs WHERE event_time < TIMESTAMP '2026-11-01T00:00:00Z'";
    for sql in [
        format!("SELECT body {old}"),
        format!("SELECT service, count(*) {old} GROUP BY service"),
    ] {
        let s = run(&sql).await;
        assert_eq!(
            (&s["est_rows"], &s["rows_scanned"]),
            (&0.into(), &0.into()),
            "{sql}: {s}"
        );
        assert_eq!(s["est_rows_matched"], 0, "{sql}: {s}");
        assert_eq!(
            (&s["q_error"], &s["q_error_matched"]),
            (&1.0.into(), &1.0.into()),
            "{sql}: {s}"
        );
    }
    let (_, _, before) = req(addr, "GET", "/api/v1/metrics", &ops, "").await;
    assert!(before.contains("strata_query_estimate_q_error_count 3"));
    let s = run("EXPLAIN SELECT body FROM logs").await;
    assert_eq!(s["est_rows"], 400, "{s}");
    assert!(
        s["q_error"].is_null() && s["q_error_matched"].is_null(),
        "{s}"
    );
    let (_, _, after) = req(addr, "GET", "/api/v1/metrics", &ops, "").await;
    assert!(after.contains("strata_query_estimate_q_error_count 3"));
}

/// `[limits] partial_cache_bytes` (ADR-0045): a repeated aggregate is
/// answered from cached per-segment partials, with identical results, and
/// the cache is visible in `/admin/caches` and the metrics.
#[tokio::test(flavor = "multi_thread")]
async fn repeated_aggregates_reuse_cached_segment_partials() {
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
    let rw = mk("t", &[Permission::Ingest, Permission::Query]);
    let ops = mk("ops", &[Permission::ClusterRead]);
    let mut o = EngineOptions::new(dir.path().join("data"));
    o.wal.durability = Durability::Async;
    o.background = false;
    let engine = Arc::new(Engine::open(o).unwrap());
    let cfg = ServerConfig {
        partial_cache_bytes: 16 << 20,
        ..ServerConfig::default()
    };
    let state = AppState::new(
        Arc::clone(&engine),
        TokenStore::load(dir.path()).unwrap(),
        cfg,
    );
    let app = router(state);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    for k in 0..3 {
        let lines: Vec<String> = (0..200)
            .map(|i| format!(r#"{{"body":"b{i}","service":"s{}"}}"#, (i + k) % 4))
            .collect();
        let body = format!("[{}]", lines.join(","));
        let (st, _, b) = req(addr, "POST", "/api/v1/ingest", &rw, &body).await;
        assert_eq!(st, 200, "{b}");
        engine.flush().unwrap();
    }
    let q = r#"{"query":"SELECT service, count(*) FROM logs GROUP BY service ORDER BY service"}"#;
    let (_, _, first) = req(addr, "POST", "/api/v1/query", &rw, q).await;
    let (_, _, second) = req(addr, "POST", "/api/v1/query", &rw, q).await;
    let (a, b): (Value, Value) = (
        serde_json::from_str(&first).unwrap(),
        serde_json::from_str(&second).unwrap(),
    );
    assert_eq!(a["rows"], b["rows"]);
    assert_eq!(a["stats"]["partials_from_cache"], 0, "{a}");
    assert_eq!(b["stats"]["partials_from_cache"], 3, "{b}");
    assert_eq!(b["stats"]["rows_from_cache"], 600);
    // The estimate was right, whoever scanned the rows.
    assert_eq!(
        (&b["stats"]["est_rows"], &b["stats"]["q_error"]),
        (&600.into(), &1.0.into())
    );
    let (_, _, caches) = req(addr, "GET", "/api/v1/admin/caches", &ops, "").await;
    let c: Value = serde_json::from_str(&caches).unwrap();
    assert_eq!(c["partial_cache"]["entries"], 3, "{c}");
    assert!(c["partial_cache"]["hits"].as_u64().unwrap() >= 3);
    let (_, _, text) = req(addr, "GET", "/api/v1/metrics", &ops, "").await;
    assert!(text.contains("strata_partial_cache_entries 3"), "metrics");
}

/// `[limits] spill_max_bytes_per_query` (ADR-0066): off by default; with it a
/// query over its memory limit gives the rows it gives with enough memory,
/// says so in `stats`, and the files are gone when it is answered.
#[tokio::test(flavor = "multi_thread")]
async fn queries_over_their_memory_limit_spill_when_allowed() {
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
    let rw = mk("t", &[Permission::Ingest, Permission::Query]);
    let ops = mk("ops", &[Permission::ClusterRead]);
    let mut o = EngineOptions::new(dir.path().join("data"));
    o.wal.durability = Durability::Async;
    o.background = false;
    let engine = Arc::new(Engine::open(o).unwrap());
    // Queries may hold 1 MiB; everything else is ample.
    let settings = MemorySettings {
        max_server_memory_bytes: Some(1 << 30),
        ..MemorySettings::default()
    };
    let mut plan = settings.plan(None).unwrap();
    plan.per_query = 1 << 20;
    let mut addrs = Vec::new();
    for (per_query, total, limited) in [(0, 0, false), (0, 0, true), (64 << 20, 128 << 20, true)] {
        let cfg = ServerConfig {
            spill_max_bytes_per_query: per_query,
            spill_max_bytes_total: total,
            ..ServerConfig::default()
        };
        let mut state = AppState::new(
            Arc::clone(&engine),
            TokenStore::load(dir.path()).unwrap(),
            cfg,
        );
        if limited {
            state = state.with_memory(ServerMemory::new(plan.clone(), Quotas::default()));
        }
        let app = router(state);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        addrs.push(listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    }
    for k in 0..5 {
        let lines: Vec<String> = (0..3000)
            .map(|i| format!(r#"{{"body":"request {i} of {k}","service":"s{}"}}"#, i % 4))
            .collect();
        let body = format!("[{}]", lines.join(","));
        let (st, _, b) = req(addrs[0], "POST", "/api/v1/ingest", &rw, &body).await;
        assert_eq!(st, 200, "{b}");
        engine.flush().unwrap();
    }
    let q = r#"{"query":"SELECT body, count(*) AS n FROM logs GROUP BY body ORDER BY body DESC LIMIT 3000"}"#;
    let (st, _, b) = req(addrs[0], "POST", "/api/v1/query", &rw, q).await;
    assert_eq!(st, 200, "{b}");
    let want: Value = serde_json::from_str(&b).unwrap();
    assert_eq!(want["rows"].as_array().unwrap().len(), 3000);
    assert_eq!(want["stats"]["spill_bytes"], 0);
    let (st, _, b) = req(addrs[1], "POST", "/api/v1/query", &rw, q).await;
    assert_eq!(st, 429, "off by default: {b}");
    let (_, _, text) = req(addrs[1], "GET", "/api/v1/metrics", &ops, "").await;
    assert!(!text.contains("strata_spill_"), "metrics of a feature off");
    let (st, _, b) = req(addrs[2], "POST", "/api/v1/query", &rw, q).await;
    assert_eq!(st, 200, "{b}");
    let got: Value = serde_json::from_str(&b).unwrap();
    assert_eq!(got["rows"], want["rows"]);
    let s = &got["stats"];
    assert!(s["spill_bytes"].as_u64().unwrap() > 0, "{s}");
    assert!(s["spill_partitions"].as_u64().unwrap() > 0, "{s}");
    let (_, _, text) = req(addrs[2], "GET", "/api/v1/metrics", &ops, "").await;
    for line in ["strata_spill_bytes_in_use 0", "strata_spill_files_open 0"] {
        assert!(text.contains(line), "{line}");
    }
    assert!(
        !text.contains("strata_spill_written_bytes_total 0"),
        "{text}"
    );
    let left = std::fs::read_dir(engine.data_dir().join("spill")).unwrap();
    assert_eq!(left.count(), 0);
}

/// `[limits] result_cache_bytes` with the per-request opt-in (ADR-0046):
/// only opted-in queries use the cache, a write invalidates it, and the
/// cache shows in `/admin/caches` and the metrics.
#[tokio::test(flavor = "multi_thread")]
async fn opted_in_queries_reuse_cached_results() {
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
    let rw = mk("t", &[Permission::Ingest, Permission::Query]);
    let ops = mk("ops", &[Permission::ClusterRead]);
    let mut o = EngineOptions::new(dir.path().join("data"));
    o.wal.durability = Durability::Async;
    o.background = false;
    let engine = Arc::new(Engine::open(o).unwrap());
    let cfg = ServerConfig {
        result_cache_bytes: 16 << 20,
        ..ServerConfig::default()
    };
    let state = AppState::new(
        Arc::clone(&engine),
        TokenStore::load(dir.path()).unwrap(),
        cfg,
    );
    let app = router(state);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let ingest = |n: usize| {
        let lines: Vec<String> = (0..n)
            .map(|i| format!(r#"{{"body":"b{i}","service":"s{}"}}"#, i % 3))
            .collect();
        format!("[{}]", lines.join(","))
    };
    let (st, _, b) = req(addr, "POST", "/api/v1/ingest", &rw, &ingest(30)).await;
    assert_eq!(st, 200, "{b}");
    let sql = "SELECT service, count(*) AS n FROM logs GROUP BY service ORDER BY service";
    let q = |opt: bool| {
        serde_json::json!({"query": sql, "use_query_cache": opt, "query_cache_ttl_ms": 30000})
            .to_string()
    };
    let get = |b: &str| -> Value { serde_json::from_str(b).unwrap() };
    let (_, _, a) = req(addr, "POST", "/api/v1/query", &rw, &q(true)).await;
    let (_, _, b) = req(addr, "POST", "/api/v1/query", &rw, &q(true)).await;
    let (_, _, c) = req(addr, "POST", "/api/v1/query", &rw, &q(false)).await;
    let (a, b, c) = (get(&a), get(&b), get(&c));
    assert_eq!(a["stats"]["result_from_cache"], false, "{a}");
    assert_eq!(b["stats"]["result_from_cache"], true, "{b}");
    assert!(b["stats"]["result_cache_age_ms"].as_f64().is_some());
    assert_eq!(c["stats"]["result_from_cache"], false, "not opted in");
    assert_eq!(a["rows"], b["rows"]);
    assert_eq!(b["rows"], c["rows"]);
    // A write changes what the tenant sees: the next opted-in run misses.
    let (st, _, _) = req(addr, "POST", "/api/v1/ingest", &rw, &ingest(3)).await;
    assert_eq!(st, 200);
    let (_, _, d) = req(addr, "POST", "/api/v1/query", &rw, &q(true)).await;
    let d = get(&d);
    assert_eq!(d["stats"]["result_from_cache"], false, "{d}");
    assert_ne!(d["rows"], a["rows"]);
    let (_, _, caches) = req(addr, "GET", "/api/v1/admin/caches", &ops, "").await;
    let cs: Value = serde_json::from_str(&caches).unwrap();
    assert_eq!(cs["result_cache"]["hits"], 1, "{cs}");
    let (_, _, text) = req(addr, "GET", "/api/v1/metrics", &ops, "").await;
    assert!(text.contains("strata_result_cache_hits_total 1"), "metrics");
}

/// `approx_count_distinct` over HTTP (ADR-0050): `stats.distinct_estimated`
/// tells which results are estimates; values within the exact range are
/// exact.
#[tokio::test(flavor = "multi_thread")]
async fn approximate_distinct_counts_are_flagged_in_stats() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = TokenStore::load(dir.path()).unwrap();
    let a = store
        .create(
            TenantId::new("a").unwrap(),
            [Permission::Ingest, Permission::Query]
                .into_iter()
                .collect(),
            None,
            None,
        )
        .unwrap()
        .1;
    let mut o = EngineOptions::new(dir.path().join("data"));
    o.wal.durability = Durability::Async;
    o.background = false;
    let app = router(AppState::new(
        Arc::new(Engine::open(o).unwrap()),
        TokenStore::load(dir.path()).unwrap(),
        ServerConfig::default(),
    ));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let batch: Vec<String> = (0..400)
        .map(|i| format!(r#"{{"body":"m{i}","service":"s{}"}}"#, i % 3))
        .collect();
    let (st, _, body) = req(
        addr,
        "POST",
        "/api/v1/ingest",
        &a,
        &format!("[{}]", batch.join(",")),
    )
    .await;
    assert_eq!(st, 200, "{body}");
    let q = r#"{"query":"SELECT approx_count_distinct(body) AS b, approx_count_distinct(service) AS s FROM logs"}"#;
    let (st, _, body) = req(addr, "POST", "/api/v1/query", &a, q).await;
    assert_eq!(st, 200, "{body}");
    let v: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(v["rows"][0]["s"], 3, "{body}");
    let b = v["rows"][0]["b"].as_i64().unwrap();
    assert!((b - 400).abs() <= 26, "{b}");
    assert_eq!(v["stats"]["distinct_estimated"], 1, "{body}");
    // Both arguments are columns, read in place (ADR-0051).
    assert!(v["stats"]["args_in_place"].as_u64().unwrap() >= 2, "{body}");
}
