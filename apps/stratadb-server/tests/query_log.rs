//! `system.query_log` over HTTP (spec STRATA-SYS-01-007, -11-006, -13-009):
//! every query is recorded with its fingerprint, queue/plan/exec/CPU times
//! and work counters; each tenant reads only its own entries; top-N by CPU
//! per fingerprint works with the normal executor; failures are recorded;
//! timing headers are returned; literal values are not stored; entries of
//! an older release, which lack newer attributes, stay readable.

#![allow(clippy::unwrap_used, clippy::expect_used)] // test code: panics are failures

use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::Duration;

use serde_json::{json, Value};
use stratadb_common::TenantId;
use stratadb_server::auth::{Permission, TokenStore};
use stratadb_server::memory::{MemorySettings, ServerMemory};
use stratadb_server::query_log::{QueryLog, QueryLogConfig};
use stratadb_server::{router, AppState, Quotas, ServerConfig};
use stratadb_storage::{Durability, Engine, EngineOptions};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

struct Srv {
    addr: std::net::SocketAddr,
    a: String,
    b: String,
    ops: String,
    log: Option<Arc<QueryLog>>,
    task: tokio::task::JoinHandle<()>,
    _dir: tempfile::TempDir,
}

async fn start(enabled: bool, dir: Option<tempfile::TempDir>) -> Srv {
    start_with(enabled, dir, ServerConfig::default(), None).await
}

/// `per_query`: memory limit of a query.
async fn start_with(
    enabled: bool,
    dir: Option<tempfile::TempDir>,
    cfg: ServerConfig,
    per_query: Option<u64>,
) -> Srv {
    let dir = dir.unwrap_or_else(|| tempfile::tempdir().unwrap());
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
    let a = mk("tenant-a", &[Permission::Ingest, Permission::Query]);
    let b = mk("tenant-b", &[Permission::Ingest, Permission::Query]);
    let ops = mk("ops", &[Permission::ClusterRead]);
    let data = dir.path().join("data");
    let mut o = EngineOptions::new(&data);
    o.wal.durability = Durability::Sync;
    o.background = false;
    let log = enabled.then(|| {
        let cfg = QueryLogConfig {
            flush_interval: Duration::from_millis(20),
            ..QueryLogConfig::default()
        };
        Arc::new(QueryLog::open(&data, &o, &cfg).unwrap())
    });
    let engine = Arc::new(Engine::open(o).unwrap());
    let mut st = AppState::new(engine, TokenStore::load(dir.path()).unwrap(), cfg);
    if let Some(bytes) = per_query {
        let settings = MemorySettings {
            max_server_memory_bytes: Some(1 << 30),
            ..MemorySettings::default()
        };
        let mut plan = settings.plan(None).unwrap();
        plan.per_query = bytes;
        st = st.with_memory(ServerMemory::new(plan, Quotas::default()));
    }
    if let Some(l) = &log {
        st = st.with_query_log(Arc::clone(l));
    }
    let app = router(st);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    Srv {
        addr,
        a,
        b,
        ops,
        log,
        task,
        _dir: dir,
    }
}

/// (status, response head, body).
async fn http(
    s: &Srv,
    method: &str,
    path: &str,
    token: &str,
    ctype: &str,
    body: &str,
) -> (u16, String, String) {
    let mut c = tokio::net::TcpStream::connect(s.addr).await.unwrap();
    let msg = format!(
        "{method} {path} HTTP/1.1\r\nHost: x\r\nConnection: close\r\nAuthorization: Bearer {token}\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    );
    c.write_all(msg.as_bytes()).await.unwrap();
    let mut buf = Vec::new();
    c.read_to_end(&mut buf).await.unwrap();
    let text = String::from_utf8_lossy(&buf).into_owned();
    let (head, body) = text.split_once("\r\n\r\n").unwrap();
    (
        text[9..12].parse().unwrap(),
        head.to_ascii_lowercase(),
        body.to_owned(),
    )
}

async fn query(s: &Srv, token: &str, sql: &str) -> (u16, String, Value) {
    let (st, head, body) = http(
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
        head,
        serde_json::from_str(&body).unwrap_or_else(|e| panic!("{e}: {body}")),
    )
}

fn header(head: &str, name: &str) -> Option<String> {
    head.lines()
        .find_map(|l| l.strip_prefix(&format!("{name}: ")).map(str::to_owned))
}

/// Query `system.query_log` until it has at least `n` rows (the writer
/// flushes every 20 ms here).
async fn log_rows(s: &Srv, token: &str, sql: &str, n: usize) -> Value {
    for _ in 0..200 {
        let (st, _, v) = query(s, token, sql).await;
        assert_eq!(st, 200, "{v}");
        if v["rows"].as_array().unwrap().len() >= n {
            return v;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("query log never reached {n} rows for {sql}");
}

#[tokio::test(flavor = "multi_thread")]
async fn queries_are_logged_per_tenant_with_fingerprints_and_timings() {
    let s = start(true, None).await;
    let events: String = (0..300)
        .map(|i| json!({"service": format!("svc{}", i % 3), "body": format!("event {i}"), "attributes": {"secret_code": format!("c{i}")}}).to_string() + "\n")
        .collect();
    let (st, _, b) = http(
        &s,
        "POST",
        "/api/v1/ingest/batch",
        &s.a,
        "application/x-ndjson",
        &events,
    )
    .await;
    assert_eq!(st, 200, "{b}");

    // Same shape, different literals: one fingerprint.
    let mut fps = BTreeSet::new();
    for svc in ["svc0", "svc1", "svc2"] {
        let (st, head, v) = query(
            &s,
            &s.a,
            &format!("SELECT count(*) FROM logs WHERE service = '{svc}'"),
        )
        .await;
        assert_eq!(st, 200, "{v}");
        let fp = header(&head, "x-stratadb-fingerprint").unwrap();
        assert_eq!(fp, v["fingerprint"].as_str().unwrap());
        assert_eq!(
            header(&head, "x-stratadb-query-id").unwrap(),
            v["query_id"].as_str().unwrap()
        );
        for h in [
            "x-stratadb-queue-us",
            "x-stratadb-plan-us",
            "x-stratadb-exec-us",
            "x-stratadb-cpu-us",
        ] {
            header(&head, h)
                .unwrap()
                .parse::<u64>()
                .unwrap_or_else(|e| panic!("{h}: {e}"));
        }
        fps.insert(fp);
    }
    assert_eq!(fps.len(), 1);
    // A heavier, different shape.
    let (st, _, v) = query(
        &s,
        &s.a,
        "SELECT service, count(*) FROM logs GROUP BY service ORDER BY service",
    )
    .await;
    assert_eq!(st, 200, "{v}");
    let heavy = v["fingerprint"].as_str().unwrap().to_owned();
    assert_ne!(fps.first().unwrap(), &heavy);
    // A failing query is logged too, with its error kind.
    let (st, head, v) = query(&s, &s.a, "SELECT nope FROM logs WHERE service = 'svc0'").await;
    assert_eq!(st, 400, "{v}");
    assert!(header(&head, "x-stratadb-fingerprint").is_some());
    // Tenant b runs one query of its own.
    let (st, _, _) = query(&s, &s.b, "SELECT count(*) FROM logs").await;
    assert_eq!(st, 200);

    // Top-N by total CPU per fingerprint (spec Part IV runbook query).
    let top = log_rows(
        &s,
        &s.a,
        "SELECT attributes['fingerprint'] AS fp, count(*) AS n, sum(attributes['cpu_us']) AS cpu \
         FROM system.query_log WHERE attributes['table'] = 'logs' \
         GROUP BY attributes['fingerprint'] ORDER BY n DESC",
        2,
    )
    .await;
    let rows = top["rows"].as_array().unwrap();
    assert_eq!(rows.len(), 2, "{top}");
    assert_eq!(rows[0]["fp"], json!(fps.first().unwrap()));
    assert_eq!(rows[0]["n"], 3);
    assert!(rows[0]["cpu"].as_i64().unwrap() > 0, "{top}");
    assert_eq!(rows[1]["fp"], json!(heavy));

    // One entry per query, with the separated phase timings and work.
    let all = log_rows(
        &s,
        &s.a,
        "SELECT event_id, severity, body, attributes FROM system.query_log \
         WHERE attributes['table'] = 'logs' OR attributes['status'] != 'ok' ORDER BY event_time",
        5,
    )
    .await;
    let rows = all["rows"].as_array().unwrap();
    assert_eq!(rows.len(), 5, "{all}");
    for r in &rows[..4] {
        let a = &r["attributes"];
        assert_eq!(a["status"], "ok");
        for k in [
            "queue_us",
            "parse_us",
            "plan_us",
            "exec_us",
            "cpu_us",
            "elapsed_us",
            "rows_scanned",
            "rows_materialized",
            "result_rows",
            // Per-operator estimate (STRATA-SYS-12-004, ADR-0049).
            "est_rows_matched",
        ] {
            assert!(a[k].is_i64(), "{k} missing: {r}");
        }
        assert_eq!(a["rows_scanned"], 300);
    }
    let failed = &rows[4];
    assert_eq!(failed["severity"], "ERROR");
    assert_eq!(failed["attributes"]["status"], "invalid_input");
    assert!(failed["attributes"].get("exec_us").is_none());
    // Literals are not stored: neither the filtered value nor any data.
    let text = all.to_string();
    assert!(!text.contains("svc0") && !text.contains("svc1"), "{text}");
    assert_eq!(
        rows[0]["body"],
        "select count(*) from logs where service = ?"
    );

    // Tenant b sees only its own query (plus the query log reads it makes).
    let b_rows = log_rows(
        &s,
        &s.b,
        "SELECT attributes['table'] AS t FROM system.query_log",
        1,
    )
    .await;
    let b_rows = b_rows["rows"].as_array().unwrap();
    assert!(
        b_rows.iter().filter(|r| r["t"] == "logs").count() == 1,
        "{b_rows:?}"
    );

    // Counters.
    let (st, _, m) = http(&s, "GET", "/api/v1/metrics", &s.ops, "text/plain", "").await;
    assert_eq!(st, 200);
    let recorded: u64 = m
        .lines()
        .find_map(|l| l.strip_prefix("strata_query_log_entries_total "))
        .unwrap()
        .parse()
        .unwrap();
    assert!(recorded >= 8, "{recorded}");
    assert!(m.contains("strata_query_log_dropped_total 0"), "{m}");
}

#[tokio::test(flavor = "multi_thread")]
async fn disabled_query_log_and_restart() {
    let s = start(false, None).await;
    let (st, _, v) = query(&s, &s.a, "SELECT count(*) FROM system.query_log").await;
    assert_eq!(st, 400, "{v}");
    assert!(v["message"].as_str().unwrap().contains("disabled"), "{v}");
    // Unknown tables are rejected by the parser.
    let (st, _, v) = query(&s, &s.a, "SELECT * FROM system.nothing").await;
    assert_eq!(st, 400, "{v}");

    // Entries survive a restart (written and fsynced by the writer).
    let s = start(true, None).await;
    // Its directories are for the owner only, like the main engine's.
    for d in ["data", "data/system", "data/system/query_log"] {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(s._dir.path().join(d))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o700, "{d}");
    }
    let (st, _, _) = query(&s, &s.a, "SELECT count(*) FROM logs").await;
    assert_eq!(st, 200);
    log_rows(
        &s,
        &s.a,
        "SELECT event_id FROM system.query_log WHERE attributes['table'] = 'logs'",
        1,
    )
    .await;
    // Stop the server (its state holds the query log), then close the log.
    let Srv {
        _dir: dir,
        task,
        log,
        ..
    } = s;
    task.abort();
    let _ = task.await;
    Arc::into_inner(log.unwrap()).unwrap().close().unwrap();
    let s = start(true, Some(dir)).await;
    let v = log_rows(
        &s,
        &s.a,
        "SELECT event_id FROM system.query_log WHERE attributes['table'] = 'logs'",
        1,
    )
    .await;
    assert_eq!(v["rows"].as_array().unwrap().len(), 1, "{v}");
}

/// `rows_materialized` (ADR-0063) in the response, `EXPLAIN ANALYZE` and the
/// log. An entry written before the attribute existed reads as missing, not
/// as 0: aggregates skip it.
#[tokio::test(flavor = "multi_thread")]
async fn rows_read_in_full_are_reported_and_older_entries_lack_them() {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("data");
    let old = {
        let id = "q-of-an-older-release";
        let fingerprint = stratadb_query::fingerprint("SELECT body FROM logs");
        let stats = stratadb_query::QueryStats {
            table: "logs",
            ..Default::default()
        };
        let mut e = stratadb_server::query_log::Entry {
            tenant: &TenantId::new("tenant-a").unwrap(),
            started_unix_ns: stratadb_common::time::now_unix_nanos() - 1_000_000_000,
            query_id: id,
            fingerprint: &fingerprint,
            status: "ok",
            queue: Duration::ZERO,
            elapsed: Duration::ZERO,
            serialize: Duration::ZERO,
            stats: Some(&stats),
            result_rows: 0,
            estimate: None,
        }
        .to_event();
        assert!(e.attributes.remove("rows_materialized").is_some());
        let o = stratadb_server::query_log::engine_options(&data);
        std::fs::create_dir_all(&o.data_dir).unwrap();
        let engine = Engine::open(o).unwrap();
        let tenant = e.tenant_id.clone();
        engine.write_batch(&tenant, vec![e]).unwrap();
        engine.close().unwrap();
        id
    };
    let s = start(true, Some(dir)).await;
    let events: String = (0..300)
        .map(|i| {
            json!({"severity": if i % 100 == 0 { "ERROR" } else { "INFO" }, "body": format!("event {i}")})
                .to_string()
                + "\n"
        })
        .collect();
    let (st, _, b) = http(
        &s,
        "POST",
        "/api/v1/ingest/batch",
        &s.a,
        "application/x-ndjson",
        &events,
    )
    .await;
    assert_eq!(st, 200, "{b}");
    let sql = "SELECT body, event_id FROM logs WHERE severity = 'ERROR'";
    let (_, _, v) = query(&s, &s.a, sql).await;
    assert_eq!(v["rows"].as_array().unwrap().len(), 3, "{v}");
    let work = |v: &Value| {
        let s = &v["stats"];
        (s["rows_scanned"].as_u64(), s["rows_materialized"].as_u64())
    };
    assert_eq!(work(&v), (Some(300), Some(3)), "{v}");
    // Nothing is read in stages: 0, though all rows are read.
    let (_, _, v) = query(&s, &s.a, "SELECT count(body) FROM logs").await;
    assert_eq!(work(&v), (Some(300), Some(0)), "{v}");
    let (_, _, v) = query(&s, &s.a, &format!("EXPLAIN ANALYZE {sql}")).await;
    let text = v["explain"].as_str().unwrap();
    assert!(text.contains("3 of 300 row(s) read in full"), "{text}");

    let count = "attributes['rows_materialized']";
    let logged = log_rows(
        &s,
        &s.a,
        &format!(
            "SELECT event_id, {count} AS n FROM system.query_log \
             WHERE attributes['table'] = 'logs' ORDER BY event_time"
        ),
        4,
    )
    .await;
    let n: Vec<Option<i64>> = logged["rows"].as_array().unwrap()[..4]
        .iter()
        .map(|r| r.get("n").map(|n| n.as_i64().unwrap()))
        .collect();
    assert_eq!(n, [None, Some(3), Some(0), Some(3)], "{logged}");
    assert_eq!(logged["rows"][0]["event_id"], old);
    let (_, _, v) = query(
        &s,
        &s.a,
        &format!(
            "SELECT count(*) AS entries, count({count}) AS counted, sum({count}) AS total, \
             avg({count}) AS mean FROM system.query_log WHERE attributes['table'] = 'logs'"
        ),
    )
    .await;
    assert_eq!(
        v["rows"][0],
        json!({"entries": 4, "counted": 3, "total": 6, "mean": 2.0}),
        "{v}"
    );
    let (_, _, v) = query(
        &s,
        &s.a,
        &format!(
            "SELECT event_id FROM system.query_log \
             WHERE attributes['table'] = 'logs' AND {count} IS MISSING"
        ),
    )
    .await;
    assert_eq!(v["rows"], json!([{"event_id": old}]), "{v}");
}

/// `count(DISTINCT x)` (ADR-0064) and `approx_top_k(x, k)` (ADR-0065) over
/// HTTP: the shape of the list, the stats, `EXPLAIN` and the log entry.
#[tokio::test(flavor = "multi_thread")]
async fn distinct_counts_and_top_values_over_http() {
    let s = start(true, None).await;
    // 1500 different bodies; the status 200 (as an integer and as a float)
    // twice as often as 500, and "up" once.
    let events: String = (0..1500)
        .map(|i| {
            let status = match i % 3 {
                0 if i == 0 => "\"up\"",
                0 => "200",
                1 => "200.0",
                _ => "500",
            };
            format!("{{\"body\":\"m{i}\",\"attributes\":{{\"status\":{status}}}}}\n")
        })
        .collect();
    let (st, _, b) = http(
        &s,
        "POST",
        "/api/v1/ingest/batch",
        &s.a,
        "application/x-ndjson",
        &events,
    )
    .await;
    assert_eq!(st, 200, "{b}");
    let sql = "SELECT count(DISTINCT body) AS n, count(DISTINCT attributes['status']) AS s, \
               approx_top_k(attributes['status'], 2) AS top, approx_top_k(body, 1) AS b FROM logs";
    let (st, _, v) = query(&s, &s.a, sql).await;
    assert_eq!(st, 200, "{v}");
    let r = &v["rows"][0];
    assert_eq!((&r["n"], &r["s"]), (&json!(1500), &json!(3)), "{v}");
    assert_eq!(
        r["top"],
        json!([
            {"value": 200, "count": 999, "error": 0},
            {"value": 500, "count": 500, "error": 0}
        ]),
        "{v}"
    );
    assert!(r["b"][0]["error"].as_i64().unwrap() <= 1500 / 513, "{v}");
    assert_eq!(v["stats"]["distinct_values_held"], 1503, "{v}");
    assert_eq!(v["stats"]["top_k_estimated"], 1, "{v}");
    let print = v["fingerprint"].as_str().unwrap().to_owned();
    let (st, _, v) = query(&s, &s.a, &format!("EXPLAIN ANALYZE {sql}")).await;
    assert_eq!(st, 200, "{v}");
    let text = v.to_string();
    assert!(text.contains("; 1503 values held"), "{text}");
    assert!(text.contains("approx_top_k: 1 results estimated"), "{text}");
    // Another `k` is the same query shape; the log counts its runs.
    let (st, _, v) = query(&s, &s.a, &sql.replace("body, 1)", "body, 3)")).await;
    assert_eq!(st, 200, "{v}");
    assert_eq!(v["fingerprint"], json!(print));
    let runs = format!(
        "SELECT attributes['fingerprint'] AS f, count(DISTINCT event_id) AS runs, \
         approx_top_k(attributes['status'], 1) AS status FROM system.query_log \
         WHERE attributes['fingerprint'] = '{print}' GROUP BY attributes['fingerprint']"
    );
    for _ in 0..200 {
        let v = log_rows(&s, &s.a, &runs, 1).await;
        if v["rows"][0]["runs"] == 2 {
            assert_eq!(v["rows"][0]["status"][0]["value"], "ok", "{v}");
            return;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("the log never had both runs");
}

/// A query over its memory limit (ADR-0066) whose groups hold values
/// (ADR-0064, ADR-0065) and pass a `HAVING` (ADR-0074): its rows are those of
/// a server with more memory; what it held and wrote is in `stats`, in
/// `EXPLAIN ANALYZE` and in the log.
#[tokio::test(flavor = "multi_thread")]
async fn what_a_query_held_and_wrote_to_disk_is_logged() {
    let cfg = ServerConfig {
        spill_max_bytes_per_query: 64 << 20,
        spill_max_bytes_total: 64 << 20,
        ..ServerConfig::default()
    };
    let ample = start(true, None).await;
    let small = start_with(true, None, cfg, Some(1 << 20)).await;
    let events: String = (0..12_000)
        .map(|i| {
            let n = i % 7 + i / 6000;
            format!(
                "{{\"body\":\"request {}\",\"attributes\":{{\"n\":{n}}}}}\n",
                i % 5000
            )
        })
        .collect();
    let sql = "SELECT body, count(DISTINCT attributes['n']) AS d, \
               approx_top_k(attributes['n'], 2) AS top FROM logs GROUP BY 1 \
               HAVING count(*) BETWEEN 3 AND 9 AND d > 1 ORDER BY body LIMIT 500";
    let mut answers = Vec::new();
    for s in [&ample, &small] {
        let path = "/api/v1/ingest/batch";
        let (st, _, b) = http(s, "POST", path, &s.a, "application/x-ndjson", &events).await;
        assert_eq!(st, 200, "{b}");
        let (st, _, v) = query(s, &s.a, sql).await;
        assert_eq!(st, 200, "{v}");
        assert_eq!(v["rows"].as_array().unwrap().len(), 500, "{v}");
        answers.push(v);
    }
    assert_eq!(answers[0]["rows"], answers[1]["rows"]);
    let stats = |i: usize| &answers[i]["stats"];
    for k in ["distinct_values_held", "top_k_estimated", "rows_matched"] {
        assert!(stats(0)[k].is_u64(), "{k}");
        assert_eq!(stats(0)[k], stats(1)[k], "{k}");
    }
    assert!(stats(0)["distinct_values_held"].as_u64().unwrap() >= 10_000);
    let (_, _, v) = query(&small, &small.a, &format!("EXPLAIN ANALYZE {sql}")).await;
    let text = v["explain"].as_str().unwrap();
    for part in [
        "\nHaving: ",
        "\nSpill: ",
        " values held\n",
        "partitioned on disk",
    ] {
        assert!(text.contains(part), "{part}: {text}");
    }

    let docs = include_str!("../../../docs/api/http.md");
    for (s, answer) in [&ample, &small].into_iter().zip(&answers) {
        let id = answer["query_id"].as_str().unwrap();
        let entry = format!("SELECT attributes FROM system.query_log WHERE event_id = '{id}'");
        let logged = log_rows(s, &s.a, &entry, 1).await;
        let logged = logged["rows"][0]["attributes"].as_object().unwrap().clone();
        let stats = answer["stats"].as_object().unwrap();
        for k in [
            "distinct_values_held",
            "top_k_estimated",
            "rows_materialized",
            "spill_bytes",
            "spill_partitions",
            "spill_runs",
        ] {
            assert_eq!(logged.get(k), stats.get(k), "{k}");
            assert!(logged[k].is_u64(), "{k}");
            assert!(docs.contains(&format!("`{k}`")), "{k} is not documented");
        }
        let spilled = std::ptr::eq(s, &small);
        for k in ["spill_bytes", "spill_partitions", "spill_us"] {
            assert_eq!(logged[k].as_u64().unwrap() > 0, spilled, "{k}");
        }
    }
}
