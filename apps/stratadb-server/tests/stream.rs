//! Streamed query results over HTTP (spec STRATA-SYS-06-002, ADR-0047).
//! - A large result with `"stream": true` starts while the query runs
//!   (chunked, `x-stratadb-streamed`), with the same rows as the whole
//!   response.
//! - A small one is answered exactly as without streaming.
//! - Errors before the first block keep their status codes; an error after
//!   rows were sent ends the body with `"partial": true` and `"error"`.
//! - A client that goes away cancels the query.
//! - A sorted result larger than the query's memory comes from disk.

#![allow(clippy::unwrap_used, clippy::expect_used)] // test code: panics are failures

use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use stratadb_common::TenantId;
use stratadb_server::auth::{Permission, TokenStore};
use stratadb_server::memory::{MemorySettings, ServerMemory};
use stratadb_server::{router, AppState, Quotas, ServerConfig};
use stratadb_storage::{Durability, Engine, EngineOptions};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

struct Srv {
    addr: std::net::SocketAddr,
    token: String,
    dir: tempfile::TempDir,
}

async fn start(rows: usize) -> Srv {
    let cfg = ServerConfig {
        max_query_rows: 1_000_000,
        ..ServerConfig::default()
    };
    start_with(rows, cfg, None).await
}

/// `per_query`: memory limit of a query.
async fn start_with(rows: usize, cfg: ServerConfig, per_query: Option<u64>) -> Srv {
    let dir = tempfile::tempdir().unwrap();
    let mut store = TokenStore::load(dir.path()).unwrap();
    let token = store
        .create(
            TenantId::new("s").unwrap(),
            [Permission::Ingest, Permission::Query]
                .into_iter()
                .collect::<BTreeSet<_>>(),
            None,
            None,
        )
        .unwrap()
        .1;
    let mut o = EngineOptions::new(dir.path().join("data"));
    o.wal.durability = Durability::Async;
    o.background = false;
    let engine = Arc::new(Engine::open(o).unwrap());
    let mut state = AppState::new(
        Arc::clone(&engine),
        TokenStore::load(dir.path()).unwrap(),
        cfg,
    );
    if let Some(bytes) = per_query {
        let settings = MemorySettings {
            max_server_memory_bytes: Some(1 << 30),
            ..MemorySettings::default()
        };
        let mut plan = settings.plan(None).unwrap();
        plan.per_query = bytes;
        state = state.with_memory(ServerMemory::new(plan, Quotas::default()));
    }
    let app = router(state);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let srv = Srv { addr, token, dir };
    for chunk in (0..rows).collect::<Vec<_>>().chunks(2000) {
        let lines: Vec<String> = chunk
            .iter()
            .map(|i| {
                format!(
                    r#"{{"body":"line {i} with some text","service":"svc-{}"}}"#,
                    i % 7
                )
            })
            .collect();
        let (st, _, b) = post(&srv, "/api/v1/ingest", &format!("[{}]", lines.join(","))).await;
        assert_eq!(st, 200, "{b}");
        if per_query.is_some() {
            engine.flush().unwrap(); // a segment is read whole: keep them small
        }
    }
    engine.flush().unwrap();
    srv
}

/// (status, lower-cased head, body with chunked encoding removed)
async fn post(s: &Srv, path: &str, body: &str) -> (u16, String, String) {
    let mut c = tokio::net::TcpStream::connect(s.addr).await.unwrap();
    let msg = format!(
        "POST {path} HTTP/1.1\r\nHost: x\r\nConnection: close\r\nAuthorization: Bearer {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
        s.token,
        body.len()
    );
    c.write_all(msg.as_bytes()).await.unwrap();
    let mut buf = Vec::new();
    c.read_to_end(&mut buf).await.unwrap();
    let split = buf.windows(4).position(|w| w == b"\r\n\r\n").unwrap();
    let head = String::from_utf8_lossy(&buf[..split]).to_ascii_lowercase();
    let raw = &buf[split + 4..];
    let body = if head.contains("transfer-encoding: chunked") {
        dechunk(raw)
    } else {
        raw.to_vec()
    };
    let status = head[9..12].parse().unwrap();
    (status, head, String::from_utf8(body).unwrap())
}

fn dechunk(mut b: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    loop {
        let eol = b.windows(2).position(|w| w == b"\r\n").unwrap();
        let n = usize::from_str_radix(std::str::from_utf8(&b[..eol]).unwrap().trim(), 16).unwrap();
        b = &b[eol + 2..];
        if n == 0 {
            return out;
        }
        out.extend_from_slice(&b[..n]);
        b = &b[n + 2..];
    }
}

fn q(sql: &str, stream: bool, max_rows: usize) -> String {
    json!({"query": sql, "stream": stream, "max_rows": max_rows}).to_string()
}

#[tokio::test(flavor = "multi_thread")]
async fn large_results_stream_and_equal_the_whole_response() {
    let s = start(30_000).await;
    for sql in [
        "SELECT body, service FROM logs",
        "SELECT body FROM logs WHERE service = 'svc-3'",
        // Sorted: computed whole, then sent in blocks.
        "SELECT body FROM logs ORDER BY body DESC LIMIT 20000",
    ] {
        let (st, head, whole) = post(&s, "/api/v1/query", &q(sql, false, 100_000)).await;
        assert_eq!(st, 200, "{whole}");
        assert!(!head.contains("x-stratadb-streamed"));
        let (st, head, streamed) = post(&s, "/api/v1/query", &q(sql, true, 100_000)).await;
        assert_eq!(st, 200, "{streamed}");
        assert!(head.contains("transfer-encoding: chunked"), "{head}");
        assert!(head.contains("x-stratadb-streamed: true"), "{head}");
        let (w, v): (Value, Value) = (
            serde_json::from_str(&whole).unwrap(),
            serde_json::from_str(&streamed).unwrap(),
        );
        assert_eq!(v["rows"], w["rows"], "{sql}");
        assert_eq!(v["columns"], w["columns"]);
        assert_eq!(v["partial"], false);
        assert!(
            v["stats"]["elapsed_ms"].as_f64().is_some(),
            "{}",
            v["stats"]
        );
        if !sql.contains("ORDER BY") {
            assert!(
                v["stats"]["rows_streamed"].as_u64().unwrap() > 0,
                "{}",
                v["stats"]
            );
        }
    }
    // A small result is answered whole even when streaming is asked for.
    let sql = "SELECT body FROM logs LIMIT 10";
    let (_, head, small) = post(&s, "/api/v1/query", &q(sql, true, 100)).await;
    assert!(!head.contains("x-stratadb-streamed") && head.contains("content-length"));
    let (_, _, plain) = post(&s, "/api/v1/query", &q(sql, false, 100)).await;
    let (a, b): (Value, Value) = (
        serde_json::from_str(&small).unwrap(),
        serde_json::from_str(&plain).unwrap(),
    );
    assert_eq!(a["rows"], b["rows"]);
}

/// A sorted result over the query's memory limit comes from temporary files,
/// block by block (ADR-0066).
#[tokio::test(flavor = "multi_thread")]
async fn a_sorted_result_over_the_memory_limit_streams_from_disk() {
    let cfg = ServerConfig {
        spill_max_bytes_per_query: 64 << 20,
        spill_max_bytes_total: 64 << 20,
        ..ServerConfig::default()
    };
    let s = start_with(30_000, cfg, Some(2 << 20)).await;
    let sql = "SELECT body FROM logs ORDER BY body";
    let (st, _, b) = post(&s, "/api/v1/query", &q(sql, false, 100_000)).await;
    assert_eq!(st, 429, "{b}");
    assert!(b.contains("request it as a stream"), "{b}");
    let (st, head, b) = post(&s, "/api/v1/query", &q(sql, true, 100_000)).await;
    assert_eq!(st, 200, "{b}");
    assert!(head.contains("x-stratadb-streamed: true"), "{head}");
    let v: Value = serde_json::from_str(&b).unwrap();
    assert_eq!(v["partial"], false, "{}", v["error"]);
    let mut want: Vec<String> = (0..30_000)
        .map(|i| format!("line {i} with some text"))
        .collect();
    want.sort();
    let want: Vec<Value> = want.into_iter().map(|b| json!({"body": b})).collect();
    let got = v["rows"].as_array().unwrap();
    assert_eq!(got.len(), want.len());
    for (g, w) in got.iter().zip(&want) {
        assert_eq!(g, w);
    }
    assert!(v["stats"]["spill_runs"].as_u64().unwrap() > 1);
    assert!(v["stats"]["rows_streamed"].as_u64().unwrap() > 0);
    let left = std::fs::read_dir(s.dir.path().join("data/spill")).unwrap();
    assert_eq!(left.count(), 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn errors_keep_status_before_rows_and_mark_partial_after() {
    let s = start(30_000).await;
    // Too many rows, detected before the first block: a plain 413/4xx.
    let (st, head, b) = post(&s, "/api/v1/query", &q("SELECT body FROM logs", true, 100)).await;
    assert!((400..500).contains(&st), "{st} {b}");
    assert!(!head.contains("x-stratadb-streamed"));
    let v: Value = serde_json::from_str(&b).unwrap();
    assert_eq!(v["error"], "resource_exhausted", "{v}");
    // The same query would fail again: not retryable, and no hint to retry.
    assert_eq!((st, &v["retryable"]), (429, &json!(false)), "{v}");
    assert!(!head.contains("retry-after"), "{head}");
    // Too many rows after two blocks were sent: 200, partial, with the error.
    let (st, head, b) = post(
        &s,
        "/api/v1/query",
        &q("SELECT body FROM logs", true, 10_000),
    )
    .await;
    assert_eq!(st, 200, "{b}");
    assert!(head.contains("x-stratadb-streamed: true"));
    let v: Value = serde_json::from_str(&b).unwrap();
    assert_eq!(v["partial"], true, "{}", &b[b.len().saturating_sub(300)..]);
    assert_eq!(v["error"]["error"], "resource_exhausted");
    assert_eq!(v["error"]["retryable"], false);
    let n = v["rows"].as_array().unwrap().len();
    assert!(n > 0 && n <= 10_000, "{n}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_client_that_goes_away_cancels_the_query() {
    let s = start(200_000).await;
    let started = Instant::now();
    let mut c = tokio::net::TcpStream::connect(s.addr).await.unwrap();
    let body = q("SELECT body, service FROM logs", true, 1_000_000);
    let msg = format!(
        "POST /api/v1/query HTTP/1.1\r\nHost: x\r\nConnection: close\r\nAuthorization: Bearer {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
        s.token,
        body.len()
    );
    c.write_all(msg.as_bytes()).await.unwrap();
    // Read the first bytes (streaming started), then hang up.
    let mut first = [0u8; 512];
    let n = c.read(&mut first).await.unwrap();
    assert!(String::from_utf8_lossy(&first[..n]).contains("200"));
    drop(c);
    // The query leaves the registry: it was cancelled (or had finished).
    let mut c2 = tokio::net::TcpStream::connect(s.addr).await.unwrap();
    let get = format!(
        "GET /api/v1/queries HTTP/1.1\r\nHost: x\r\nConnection: close\r\nAuthorization: Bearer {}\r\n\r\n",
        s.token
    );
    let _ = &mut c2;
    loop {
        let mut c = tokio::net::TcpStream::connect(s.addr).await.unwrap();
        c.write_all(get.as_bytes()).await.unwrap();
        let mut buf = Vec::new();
        c.read_to_end(&mut buf).await.unwrap();
        let text = String::from_utf8_lossy(&buf);
        let body = text.split_once("\r\n\r\n").map(|x| x.1).unwrap_or("");
        let v: Value = serde_json::from_str(body).unwrap_or(Value::Null);
        if v["queries"].as_array().is_some_and(|q| q.is_empty()) {
            break;
        }
        assert!(
            started.elapsed() < Duration::from_secs(20),
            "query still running: {v}"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    // The server still answers queries.
    let (st, _, _) = post(
        &s,
        "/api/v1/query",
        &q("SELECT count(*) FROM logs", false, 10),
    )
    .await;
    assert_eq!(st, 200);
}

/// Time to first byte and total time of a large result, streamed vs
/// whole (HTTP, loopback). Run with `cargo test --release -p
/// stratadb-server --test stream stream_ab -- --ignored --nocapture`.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "timing measurement"]
async fn stream_ab() {
    let s = start(300_000).await;
    let mut t = [Vec::new(), Vec::new()];
    for round in 0..7 {
        for k in 0..2 {
            let stream = (round + k) % 2 == 0;
            let body = q("SELECT body, service FROM logs", stream, 1_000_000);
            let msg = format!(
                "POST /api/v1/query HTTP/1.1\r\nHost: x\r\nConnection: close\r\nAuthorization: Bearer {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
                s.token,
                body.len()
            );
            let started = Instant::now();
            let mut c = tokio::net::TcpStream::connect(s.addr).await.unwrap();
            c.write_all(msg.as_bytes()).await.unwrap();
            let mut buf = vec![0u8; 1 << 16];
            let n = c.read(&mut buf).await.unwrap();
            assert!(n > 0);
            let first = started.elapsed();
            let mut total = n;
            loop {
                let n = c.read(&mut buf).await.unwrap();
                if n == 0 {
                    break;
                }
                total += n;
            }
            t[usize::from(stream)].push((first, started.elapsed(), total));
        }
    }
    let [whole, streamed] = &mut t;
    for (name, v) in [("whole", whole), ("streamed", streamed)] {
        v.drain(..1);
        let mut firsts: Vec<_> = v.iter().map(|x| x.0).collect();
        let mut totals: Vec<_> = v.iter().map(|x| x.1).collect();
        firsts.sort();
        totals.sort();
        println!(
            "{name:9} first byte {:8.2} ms, complete {:8.2} ms, {} bytes",
            firsts[firsts.len() / 2].as_secs_f64() * 1e3,
            totals[totals.len() / 2].as_secs_f64() * 1e3,
            v[0].2
        );
    }
}
