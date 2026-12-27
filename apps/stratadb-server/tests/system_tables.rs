//! System tables over HTTP (ADR-0067): a tenant reads its own rows; tables
//! of server-wide numbers need the permission of the endpoint with the same
//! numbers and fail like it; the numbers are the endpoint's; no answer names
//! another tenant, a path or a token; results are not cached; the schema
//! endpoint lists the tables.

#![allow(clippy::unwrap_used, clippy::expect_used)] // test code: panics are failures

use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::Duration;

use serde_json::{json, Value};
use stratadb_common::TenantId;
use stratadb_server::audit::AuditLog;
use stratadb_server::auth::{Permission, TokenStore};
use stratadb_server::query_log::{QueryLog, QueryLogConfig};
use stratadb_server::{router, AppState, ServerConfig};
use stratadb_storage::{Durability, Engine, EngineOptions};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const SERVER_WIDE: [(&str, &str); 3] = [
    ("system.snapshots", "/api/v1/admin/snapshots"),
    ("system.workload_stats", "/api/v1/admin/workload"),
    ("system.metrics", "/api/v1/metrics"),
];

struct Srv {
    addr: std::net::SocketAddr,
    engine: Arc<Engine>,
    log: Arc<QueryLog>,
    /// Tokens: `query` and `ingest` for two tenants; `query` and
    /// `cluster.read` for a third; `cluster.read` alone.
    a: String,
    b: String,
    ops: String,
    reader: String,
    /// `query` and one more for the third tenant: every one but `cluster.read`.
    others: Vec<String>,
    task: tokio::task::JoinHandle<()>,
    dir: tempfile::TempDir,
}

impl Drop for Srv {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn start() -> Srv {
    use Permission::{ClusterRead, Ingest, Query};
    let dir = tempfile::tempdir().unwrap();
    let mut store = TokenStore::load(dir.path()).unwrap();
    let mut mk = |t: &str, p: &[Permission]| {
        let p = p.iter().copied().collect::<BTreeSet<_>>();
        store
            .create(TenantId::new(t).unwrap(), p, None, None)
            .unwrap()
            .1
    };
    let a = mk("tenant-a", &[Ingest, Query]);
    let b = mk("tenant-b", &[Ingest, Query]);
    let ops = mk("operator", &[Query, ClusterRead]);
    let reader = mk("reader", &[ClusterRead]);
    let others = Permission::ALL
        .into_iter()
        .filter(|p| *p != ClusterRead)
        .map(|p| mk("operator", &[Query, p]))
        .collect();
    let mut o = EngineOptions::new(dir.path().join("data"));
    o.wal.durability = Durability::Sync;
    o.background = false;
    let cfg = QueryLogConfig {
        flush_interval: Duration::from_millis(20),
        ..QueryLogConfig::default()
    };
    let log = Arc::new(QueryLog::open(&dir.path().join("data"), &o, &cfg).unwrap());
    let engine = Arc::new(Engine::open(o).unwrap());
    let st = AppState::new(
        Arc::clone(&engine),
        TokenStore::load(dir.path()).unwrap(),
        ServerConfig {
            result_cache_bytes: 1 << 20,
            partial_cache_bytes: 1 << 20,
            spill_max_bytes_per_query: 1 << 20,
            spill_max_bytes_total: 4 << 20,
            ..ServerConfig::default()
        },
    )
    .with_query_log(Arc::clone(&log))
    .with_audit(AuditLog::open(dir.path()).unwrap());
    let app = router(st);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    Srv {
        addr,
        engine,
        log,
        a,
        b,
        ops,
        reader,
        others,
        task,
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
    let (_, body) = text.split_once("\r\n\r\n").unwrap();
    (text[9..12].parse().unwrap(), body.to_owned())
}

async fn query(s: &Srv, token: &str, sql: &str) -> (u16, Value) {
    let body = json!({"query": sql, "use_query_cache": true}).to_string();
    let (st, body) = http(s, "POST", "/api/v1/query", token, &body).await;
    let v = serde_json::from_str(&body).unwrap_or_else(|e| panic!("{e}: {body}"));
    (st, v)
}

async fn rows(s: &Srv, token: &str, sql: &str) -> Vec<Value> {
    let (st, v) = query(s, token, sql).await;
    assert_eq!(st, 200, "{sql}: {v}");
    v["rows"].as_array().unwrap().clone()
}

async fn get(s: &Srv, path: &str, token: &str) -> Value {
    let (st, body) = http(s, "GET", path, token, "").await;
    assert_eq!(st, 200, "{path}: {body}");
    serde_json::from_str(&body).unwrap()
}

/// `n` events of the token's tenant, flushed.
async fn ingest(s: &Srv, token: &str, n: usize) {
    let line = |i| json!({"event_time": "2026-11-26T10:00:00Z", "body": format!("line {i}")});
    let events: Value = (0..n).map(line).collect();
    let (st, body) = http(s, "POST", "/api/v1/ingest", token, &events.to_string()).await;
    assert_eq!(st, 200, "{body}");
    s.engine.flush().unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_tenant_reads_its_own_parts() {
    let s = start().await;
    ingest(&s, &s.a, 11).await;
    ingest(&s, &s.b, 7).await;
    ingest(&s, &s.a, 13).await;
    let sql = "SELECT rows FROM system.parts WHERE table_name = 'logs' ORDER BY id";
    assert_eq!(
        rows(&s, &s.a, sql).await,
        [json!({"rows": 11}), json!({"rows": 13})]
    );
    assert_eq!(rows(&s, &s.b, sql).await, [json!({"rows": 7})]);
    // An operator is a tenant like any other here.
    assert!(rows(&s, &s.ops, sql).await.is_empty());
    let sum = "SELECT count(*) AS n, sum(rows) AS rows, max(encrypted) AS enc FROM system.parts \
               WHERE table_name = 'logs' AND bytes > 0 AND id > 0";
    assert_eq!(
        rows(&s, &s.a, sum).await,
        [json!({"n": 2, "rows": 24, "enc": false})]
    );
    // Every text of an answer to `a`: no other tenant, no path.
    let (_, all) = query(&s, &s.a, "SELECT * FROM system.parts").await;
    let all = all.to_string();
    assert!(!all.contains("tenant-b"), "{all}");
    assert!(!all.contains(s.dir.path().to_str().unwrap()), "{all}");
}

/// The segments of the query log are listed under its name, and only those
/// of the tenant that ran the queries.
#[tokio::test(flavor = "multi_thread")]
async fn parts_of_the_query_log_are_told_apart() {
    let s = start().await;
    ingest(&s, &s.a, 11).await;
    rows(&s, &s.a, "SELECT count(*) FROM logs").await;
    let recorded = s.log.engine();
    for _ in 0..200 {
        if recorded.stats().events_written >= 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    recorded.flush().unwrap();
    let sql = "SELECT table_name, rows FROM system.parts ORDER BY table_name";
    assert_eq!(
        rows(&s, &s.a, sql).await,
        [
            json!({"table_name": "logs", "rows": 11}),
            json!({"table_name": "system.query_log", "rows": 1})
        ]
    );
    assert!(rows(&s, &s.b, sql).await.is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn server_wide_tables_need_the_permission_of_their_endpoint() {
    let s = start().await;
    for (table, path) in SERVER_WIDE {
        let (status, body) = http(&s, "GET", path, &s.a, "").await;
        let endpoint: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(status, 403, "{body}");
        for sql in [
            format!("SELECT * FROM {table}"),
            format!("SELECT count(*) FROM {table}"),
            format!("EXPLAIN SELECT * FROM {table}"),
        ] {
            assert_eq!(
                query(&s, &s.a, &sql).await,
                (403, endpoint.clone()),
                "{sql}"
            );
            assert_eq!(query(&s, &s.ops, &sql).await.0, 200, "{sql}");
            // `cluster.read` without `query` is refused as for any query.
            let (st, e) = query(&s, &s.reader, &sql).await;
            assert_eq!(st, 403);
            assert!(e["message"].as_str().unwrap().contains("`query`"), "{e}");
        }
        // A plan another token has put into the plan cache changes nothing.
        assert_eq!(
            query(&s, &s.a, &format!("SELECT * FROM {table}")).await.0,
            403
        );
    }
    for table in ["build_info", "columns", "parts"] {
        assert_eq!(
            query(&s, &s.a, &format!("SELECT * FROM system.{table}"))
                .await
                .0,
            200
        );
    }
    // Each refusal is audited like the endpoint's: one GET and four queries
    // for each table. The audit log is written in the background.
    let denied = || {
        let log = std::fs::read_to_string(AuditLog::path_for(s.dir.path())).unwrap_or_default();
        log.lines()
            .filter(|l| l.contains("permission_denied") && l.contains("cluster.read"))
            .count()
    };
    for _ in 0..200 {
        if denied() >= 15 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(denied(), 15);
}

/// No other permission opens a server-wide table, nor does the cursor of a
/// token that may read it; a cursor is good for one query of one tenant.
#[tokio::test(flavor = "multi_thread")]
async fn no_other_permission_and_no_cursor_opens_them() {
    let s = start().await;
    let page = |sql: &str, cursor: &Value| {
        let mut body = json!({"query": sql, "page_size": 3});
        if !cursor.is_null() {
            body["cursor"] = cursor.clone();
        }
        body.to_string()
    };
    let read = async |token: &str, body: String| {
        let (st, v) = http(&s, "POST", "/api/v1/query", token, &body).await;
        (st, serde_json::from_str::<Value>(&v).unwrap())
    };
    let metrics = "SELECT * FROM system.metrics";
    let (st, v) = read(&s.ops, page(metrics, &Value::Null)).await;
    let cursor = v["next_cursor"].clone();
    assert!(st == 200 && cursor.is_string(), "{v}");
    assert_eq!(read(&s.ops, page(metrics, &cursor)).await.0, 200);
    for token in &s.others {
        for (table, _) in SERVER_WIDE {
            let (st, e) = query(&s, token, &format!("SELECT * FROM {table}")).await;
            assert_eq!((st, &e["error"]), (403, &json!("permission_denied")));
        }
        assert_eq!(read(token, page(metrics, &cursor)).await.0, 403);
    }
    let columns = "SELECT * FROM system.columns";
    let (_, v) = read(&s.a, page(columns, &Value::Null)).await;
    let of_a = v["next_cursor"].clone();
    assert!(of_a.is_string(), "{v}");
    for (token, sql, cursor) in [
        (&s.ops, columns, &cursor),
        (&s.a, "SELECT * FROM logs", &of_a),
        (&s.b, columns, &of_a),
    ] {
        let (st, e) = read(token, page(sql, cursor)).await;
        assert_eq!(st, 400, "{e}");
        let text = e["message"].as_str().unwrap();
        assert!(text.contains("different query or tenant"), "{text}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn snapshots_hide_other_tenants() {
    let s = start().await;
    ingest(&s, &s.b, 3).await;
    let t = |t: &str| TenantId::new(t).unwrap();
    let other = s.engine.snapshot(&t("tenant-b"));
    other.set_holder("query:secret-of-b");
    let own = s.engine.snapshot(&t("operator"));
    own.set_holder("query:mine");
    let sql = "SELECT * FROM system.snapshots WHERE table_name = 'logs' ORDER BY id";
    let (_, answer) = query(&s, &s.ops, sql).await;
    let text = answer.to_string();
    assert!(
        !text.contains("tenant-b") && !text.contains("secret-of-b"),
        "{text}"
    );
    let open = get(&s, "/api/v1/admin/snapshots", &s.ops).await["logs"]["open"].clone();
    let endpoint: Vec<Value> = open
        .as_array()
        .unwrap()
        .iter()
        .map(|o| o["id"].clone())
        .collect();
    let r = answer["rows"].as_array().unwrap();
    assert_eq!(r.len(), 2, "{text}");
    assert_eq!(endpoint.len(), 2);
    assert_eq!(
        (
            &r[0]["id"],
            &r[0]["own"],
            &r[0]["tenant"],
            &r[0]["holder"],
            &r[0]["segments"]
        ),
        (
            &json!(other.id()),
            &json!(false),
            &Value::Null,
            &Value::Null,
            &json!(1)
        )
    );
    assert_eq!(
        (&r[1]["id"], &r[1]["own"], &r[1]["tenant"], &r[1]["holder"]),
        (
            &json!(own.id()),
            &json!(true),
            &json!("operator"),
            &json!("query:mine")
        )
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn the_numbers_are_those_of_the_endpoints() {
    let s = start().await;
    ingest(&s, &s.a, 5).await;
    // Metrics: the same series, in the same order. The first query adds the
    // series of its own fingerprint.
    let sql = "SELECT name, labels FROM system.metrics";
    rows(&s, &s.ops, sql).await;
    let (_, text) = http(&s, "GET", "/api/v1/metrics", &s.ops, "").await;
    let series: Vec<String> = text
        .lines()
        .filter(|l| !l.starts_with('#') && !l.is_empty())
        .map(|l| l.rsplit_once(' ').unwrap().0.to_owned())
        .collect();
    let table = rows(&s, &s.ops, sql).await;
    let of_table: Vec<String> = table
        .iter()
        .map(
            |r| match (r["name"].as_str().unwrap(), r["labels"].as_str().unwrap()) {
                (name, "") => name.to_owned(),
                (name, labels) => format!("{name}{{{labels}}}"),
            },
        )
        .collect();
    assert!(series.len() > 100);
    assert_eq!(of_table, series);
    // Those of every part of the server.
    for name in [
        "strata_net_connections",
        "strata_net_timeouts_total",
        "strata_auth_failures_total",
        "strata_spill_bytes_in_use",
        "stratadb_maintenance_deferred_memory_total",
        "stratadb_retention_segments_dropped_total",
        "stratadb_write_stalls_total",
    ] {
        let there = table.iter().any(|r| r["name"] == name);
        assert!(there, "{name} is not in system.metrics");
    }
    let written = "SELECT value FROM system.metrics WHERE name = 'stratadb_events_written_total'";
    assert_eq!(rows(&s, &s.ops, written).await, [json!({"value": 5.0})]);
    // Opting in to the result cache does not keep an old answer.
    ingest(&s, &s.a, 4).await;
    assert_eq!(rows(&s, &s.ops, written).await, [json!({"value": 9.0})]);
    // No tenant (they have written and queried) and no path in a label.
    let all = json!(table).to_string();
    for hidden in ["tenant-a", "tenant-b", s.dir.path().to_str().unwrap()] {
        assert!(!all.contains(hidden), "{hidden}");
    }

    // Workload: the report of the endpoint, one row for each class.
    let report = get(&s, "/api/v1/admin/workload", &s.ops).await;
    let classes = report["classes"].as_array().unwrap();
    let table = rows(&s, &s.ops, "SELECT * FROM system.workload_stats").await;
    assert_eq!(table.len(), classes.len());
    let steady = [
        "class",
        "configured_slots",
        "rejected_queue_full_total",
        "demoted_total",
    ];
    for (row, class) in table.iter().zip(classes) {
        let mut names: BTreeSet<&str> = class
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        for k in steady {
            assert_eq!(row[k], class[k], "{k}");
        }
        for (k, _) in row.as_object().unwrap() {
            if !k.starts_with("server_") {
                assert!(names.remove(k.as_str()), "{k} is not in the endpoint");
            }
        }
        assert!(names.is_empty(), "not in the table: {names:?}");
        assert_eq!(
            row["server_max_concurrent_queries"],
            report["max_concurrent_queries"]
        );
        assert_eq!(row["server_queue_max"], report["queue_max"]);
    }
    let version = get(&s, "/api/v1/version", &s.a).await["server"].clone();
    let info = rows(&s, &s.a, "SELECT version FROM system.build_info").await;
    assert_eq!(info, [json!({"version": version})]);
}

#[tokio::test(flavor = "multi_thread")]
async fn the_schema_lists_the_tables_and_who_may_read_them() {
    let s = start().await;
    for (token, wide) in [(&s.a, false), (&s.ops, true)] {
        let schema = get(&s, "/api/v1/schema", token).await;
        let tables = schema["tables"].as_array().unwrap();
        let names: Vec<&str> = tables.iter().map(|t| t["name"].as_str().unwrap()).collect();
        assert_eq!(
            names,
            [
                "logs",
                "system.query_log",
                "system.build_info",
                "system.parts",
                "system.snapshots",
                "system.workload_stats",
                "system.metrics",
                "system.columns"
            ]
        );
        for t in tables {
            let name = t["name"].as_str().unwrap();
            let server_wide = SERVER_WIDE.iter().any(|(n, _)| *n == name);
            assert_eq!(t["enabled"], json!(!server_wide || wide), "{name}");
            assert_eq!(t.get("requires").is_some(), server_wide, "{name}");
            assert!(!t["description"].as_str().unwrap().is_empty(), "{name}");
            // What the endpoint says is what a query accepts, and what
            // system.columns says.
            let columns = t["columns"].as_array().unwrap();
            let sql = format!(
                "SELECT name, type, description FROM system.columns \
                 WHERE table_name = '{name}' ORDER BY position"
            );
            assert_eq!(&rows(&s, token, &sql).await, columns);
            if t["enabled"] == json!(true) {
                let list: Vec<&str> = columns
                    .iter()
                    .map(|c| c["name"].as_str().unwrap())
                    .collect();
                let sql = format!("SELECT {} FROM {name} LIMIT 1", list.join(", "));
                let (st, v) = query(&s, token, &sql).await;
                assert_eq!((st, &v["columns"]), (200, &json!(list)), "{v}");
            }
        }
    }
}

/// These queries are queries: recorded, paginated and streamed like others.
#[tokio::test(flavor = "multi_thread")]
async fn they_are_recorded_and_paginated() {
    let s = start().await;
    rows(&s, &s.a, "SELECT count(*) FROM system.parts").await;
    query(&s, &s.a, "SELECT count(*) FROM system.metrics").await;
    let sql = "SELECT attributes['table'] AS t, attributes['status'] AS s FROM system.query_log \
               WHERE body LIKE '%system.%' ORDER BY event_time";
    let mut log = Vec::new();
    for _ in 0..200 {
        log = rows(&s, &s.a, sql).await;
        if log.len() >= 2 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(log[0], json!({"t": "system.parts", "s": "ok"}));
    assert_eq!(log[1], json!({"s": "permission_denied"}));

    let sql = "SELECT table_name, name FROM system.columns";
    let all = rows(&s, &s.a, sql).await;
    let (mut paged, mut cursor) = (Vec::new(), Value::Null);
    loop {
        let mut body = json!({"query": sql, "page_size": 10});
        if !cursor.is_null() {
            body["cursor"] = cursor;
        }
        let (st, v) = http(&s, "POST", "/api/v1/query", &s.a, &body.to_string()).await;
        assert_eq!(st, 200, "{v}");
        let v: Value = serde_json::from_str(&v).unwrap();
        paged.extend(v["rows"].as_array().unwrap().clone());
        cursor = v["next_cursor"].clone();
        if cursor.is_null() {
            break;
        }
    }
    assert_eq!(paged, all);
    let body = json!({"query": sql, "stream": true}).to_string();
    let (st, v) = http(&s, "POST", "/api/v1/query", &s.a, &body).await;
    assert_eq!(st, 200, "{v}");
}
