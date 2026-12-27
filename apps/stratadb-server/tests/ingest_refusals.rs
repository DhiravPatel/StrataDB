//! Ingest requests that are not committed (ADR-0073): memory is reserved
//! before it is used, and status, `retryable` and `Retry-After` of every
//! refusal agree, as the table in docs/api/ingestion.md says.

#![allow(clippy::unwrap_used, clippy::expect_used)] // test code: panics are failures

use std::collections::BTreeSet;
use std::io::Write;
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use stratadb_common::memory::{MemoryTracker, Reservation};
use stratadb_common::TenantId;
use stratadb_schema::Event;
use stratadb_server::auth::{Permission, TokenStore};
use stratadb_server::net::{self, ClientListener, ConnLimits};
use stratadb_server::{router, AppState, Quotas, ServerConfig, TenantQuota};
use stratadb_storage::{Durability, Engine, EngineOptions};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const NDJSON: &str = "/api/v1/ingest";
const OTLP: &str = "/v1/logs";
const JSON: &str = "Content-Type: application/json\r\n";
const LINES: &str = "Content-Type: application/x-ndjson\r\n";
const PROTO: &str = "Content-Type: application/x-protobuf\r\n";
const GZIP: &str = "Content-Encoding: gzip\r\n";

struct Srv {
    addr: std::net::SocketAddr,
    rw: String,
    query_only: String,
    engine: Arc<Engine>,
    _dir: tempfile::TempDir,
}

async fn start(cfg: ServerConfig, tweak: impl FnOnce(&mut EngineOptions)) -> Srv {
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
    let query_only = mk(&[Permission::Query]);
    let mut o = EngineOptions::new(dir.path().join("data"));
    o.wal.durability = Durability::Sync;
    o.background = false;
    o.write_stall_timeout = Duration::from_millis(200);
    tweak(&mut o);
    let engine = Arc::new(Engine::open(o).unwrap());
    let tokens = TokenStore::load(dir.path()).unwrap();
    let limits = cfg.conn.clone();
    let state = AppState::new(Arc::clone(&engine), tokens, cfg);
    let stats = state.conn_stats();
    let app = router(state);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    // As the server does: a request may be refused before its body arrived.
    tokio::spawn(async move {
        let clients = ClientListener::new(listener, &limits, Arc::clone(&stats));
        net::serve(clients, app, &limits, &stats, std::future::pending()).await
    });
    Srv {
        addr,
        rw,
        query_only,
        engine,
        _dir: dir,
    }
}

struct Answer {
    status: u16,
    head: String,
    body: Vec<u8>,
}

impl Answer {
    fn json(&self) -> Value {
        serde_json::from_slice(&self.body)
            .unwrap_or_else(|e| panic!("{e}: {}", String::from_utf8_lossy(&self.body)))
    }

    fn retry_after(&self) -> Option<u64> {
        let line = self.head.lines().find(|l| l.starts_with("retry-after: "))?;
        Some(line["retry-after: ".len()..].parse().unwrap())
    }
}

/// `len`: the length announced, if it is not that of `body`.
async fn send(
    s: &Srv,
    path: &str,
    token: &str,
    headers: &str,
    body: &[u8],
    len: Option<usize>,
) -> Answer {
    let mut c = tokio::net::TcpStream::connect(s.addr).await.unwrap();
    let head = format!(
        "POST {path} HTTP/1.1\r\nHost: x\r\nConnection: close\r\nAuthorization: Bearer {token}\r\n{headers}Content-Length: {}\r\n\r\n",
        len.unwrap_or(body.len())
    );
    c.write_all(head.as_bytes()).await.unwrap();
    // A request that is refused early may not be read to its end.
    let _ = c.write_all(body).await;
    let mut buf = Vec::new();
    let _ = c.read_to_end(&mut buf).await;
    let at = buf.windows(4).position(|w| w == b"\r\n\r\n").unwrap();
    let head = String::from_utf8(buf[..at].to_vec()).unwrap();
    Answer {
        status: head[9..12].parse().unwrap(),
        head,
        body: buf[at + 4..].to_vec(),
    }
}

async fn post(s: &Srv, path: &str, headers: &str, body: &[u8]) -> Answer {
    send(s, path, &s.rw, headers, body, None).await
}

fn gzip(b: &[u8]) -> Vec<u8> {
    let mut e = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    e.write_all(b).unwrap();
    e.finish().unwrap()
}

/// An OTLP request of `n` empty records under a resource attribute of `size`
/// bytes.
fn wide_resource(size: usize, n: usize) -> String {
    let attributes = json!([{"key": "k", "value": {"stringValue": "x".repeat(size)}}]);
    json!({"resourceLogs": [{"resource": {"attributes": attributes},
           "scopeLogs": [{"logRecords": vec![json!({}); n]}]}]})
    .to_string()
}

fn regions(limit: u64) -> (Arc<MemoryTracker>, Arc<MemoryTracker>) {
    let root = MemoryTracker::root("process", 0);
    let ingest = root.child("ingest", limit);
    (root, ingest)
}

/// Requests that are small when they arrive and would take hundreds of
/// megabytes once read are refused at the region's limit, before the memory is
/// used, and for good.
#[tokio::test(flavor = "multi_thread")]
async fn a_request_that_grows_beyond_ingest_memory_is_refused_first() {
    const LIMIT: u64 = 24 << 20;
    let (_root, ingest) = regions(LIMIT);
    let s = start(ServerConfig::default(), |o| {
        o.memory = Some(Arc::clone(&ingest))
    })
    .await;
    // 200 KB copied 1000 times.
    let otlp = wide_resource(200_000, 1000);
    // Events of 3 bytes in a body of 16 MiB that arrives as 16 KiB.
    let lines = gzip("{}\n".repeat(16 << 20 >> 2).as_bytes());
    let document = gzip(format!("[{}{{}}]", "{},".repeat(4 << 20)).as_bytes());
    // One record of many small values; protobuf records of 2 bytes.
    let values = gzip(format!("[[{}0]]", "0,".repeat(4 << 20)).as_bytes());
    let mut records = vec![0x0a, 0x80, 0x80, 0x80, 0x04]; // resource_logs, 8 MiB
    let inner = (8 << 20) - 5;
    records.push(0x12); // scope_logs
    records.extend([(inner & 0x7f) as u8 | 0x80, (inner >> 7) as u8 | 0x80]);
    records.extend([(inner >> 14) as u8 | 0x80, (inner >> 21) as u8]);
    records.extend([0x12, 0].repeat(inner / 2)); // log_records
    records.resize(5 + (8 << 20), 0x10);
    let records = gzip(&records);
    let json_gz = format!("{JSON}{GZIP}");
    for (name, path, headers, body) in [
        ("shared fields", OTLP, JSON.to_owned(), otlp.into_bytes()),
        ("lines", NDJSON, format!("{LINES}{GZIP}"), lines),
        ("document", NDJSON, json_gz.clone(), document),
        ("values", NDJSON, json_gz, values),
        ("records", OTLP, format!("{PROTO}{GZIP}"), records),
    ] {
        assert!(body.len() < 1 << 20, "{name}: {}", body.len());
        let a = post(&s, path, &headers, &body).await;
        assert_eq!(a.status, 413, "{name}: {}", a.head);
        assert_eq!(a.retry_after(), None, "{name}");
        let text = String::from_utf8_lossy(&a.body).into_owned();
        assert!(text.contains("send smaller batches"), "{name}: {text}");
        assert_eq!(ingest.used(), 0, "{name}: all is given back");
        assert!(ingest.peak() <= LIMIT, "{name}");
    }
    assert_eq!(s.engine.stats().write_rejections, 5);
    // What fits is taken, and then only the memtable holds memory.
    let small = wide_resource(20_000, 100);
    let a = post(&s, OTLP, JSON, small.as_bytes()).await;
    assert_eq!(a.status, 200, "{}", String::from_utf8_lossy(&a.body));
    let a = post(&s, NDJSON, LINES, "{\"a\":1}\n".repeat(500).as_bytes()).await;
    assert_eq!(a.status, 200, "{}", String::from_utf8_lossy(&a.body));
    let st = s.engine.stats();
    assert_eq!(st.active_rows, 600);
    assert_eq!(ingest.used(), st.active_bytes as u64);
    // A refused record gives its share back too.
    let a = post(&s, NDJSON, LINES, b"{\"ingest_time\":1}\n{\"b\":[1,2]}\n").await;
    assert_eq!(a.json()["rejected"], 1);
    assert_eq!(ingest.used(), s.engine.stats().active_bytes as u64);
}

/// While the region is full with what others hold, a request waits as long as a
/// write may stall; then it is refused, but worth repeating.
#[tokio::test(flavor = "multi_thread")]
async fn a_request_waits_for_ingest_memory_and_is_then_refused_for_now() {
    const LIMIT: u64 = 8 << 20;
    let (_root, ingest) = regions(LIMIT);
    let s = start(ServerConfig::default(), |o| {
        o.memory = Some(Arc::clone(&ingest));
        o.write_stall_timeout = Duration::from_secs(2);
    })
    .await;
    let body = "{\"body\":\"hello\",\"a\":1}\n".repeat(2000);
    let other = Reservation::new(&ingest, LIMIT - 1000, Duration::ZERO).unwrap();
    for (path, headers, body) in [
        (NDJSON, LINES, body.clone()),
        (OTLP, JSON, wide_resource(2000, 200)),
    ] {
        let started = Instant::now();
        let a = post(&s, path, headers, body.as_bytes()).await;
        assert!(started.elapsed() >= Duration::from_secs(2));
        assert_eq!((a.status, a.retry_after()), (429, Some(1)), "{path}");
        let text = String::from_utf8_lossy(&a.body).into_owned();
        assert!(text.contains("ingest memory is full"), "{text}");
        assert_eq!(
            ingest.used(),
            other.bytes(),
            "nothing is held while waiting"
        );
    }
    let st = s.engine.stats();
    assert!(st.write_stalls >= 2 && st.write_rejections == 2, "{st:?}");
    // Released in time: committed.
    let release = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(300)).await;
        drop(other);
    });
    let a = post(&s, NDJSON, LINES, body.as_bytes()).await;
    assert_eq!(a.status, 200, "{}", String::from_utf8_lossy(&a.body));
    release.await.unwrap();
}

/// Credentials come first (ADR-0068): a client without them neither waits for
/// ingest memory nor takes any, and need not send its body to be told so.
#[tokio::test(flavor = "multi_thread")]
async fn a_client_without_permission_has_nothing_to_do_with_ingest_memory() {
    const LIMIT: u64 = 8 << 20;
    let (_root, ingest) = regions(LIMIT);
    let s = start(ServerConfig::default(), |o| {
        o.memory = Some(Arc::clone(&ingest));
        o.write_stall_timeout = Duration::from_secs(3600);
    })
    .await;
    // Any request that asks for memory now waits for an hour.
    let all = Reservation::new(&ingest, LIMIT, Duration::ZERO).unwrap();
    for path in [NDJSON, OTLP] {
        for (token, status) in [("sdb_x_y", 401), (&s.query_only, 403)] {
            for body in [&b"{}"[..], b""] {
                let a = send(&s, path, token, JSON, body, Some(4 << 20)).await;
                assert_eq!(a.status, status, "{path}: {}", a.head);
            }
        }
    }
    let st = s.engine.stats();
    assert_eq!((st.write_stalls, st.write_rejections), (0, 0));
    assert_eq!((ingest.used(), ingest.peak()), (LIMIT, LIMIT));
    drop(all);
    let a = post(&s, NDJSON, LINES, b"{\"a\":1}\n").await;
    assert_eq!(a.status, 200, "{}", a.head);
}

/// What memtables hold is flushed for a request that needs the room.
#[tokio::test(flavor = "multi_thread")]
async fn a_full_region_is_flushed_for_the_next_request() {
    const LIMIT: u64 = 16 << 20;
    let (_root, ingest) = regions(LIMIT);
    let s = start(ServerConfig::default(), |o| {
        o.memory = Some(Arc::clone(&ingest));
        o.background = true;
        o.write_stall_timeout = Duration::from_secs(60);
    })
    .await;
    let tenant = TenantId::new("t").unwrap();
    let now = stratadb_common::time::now_unix_nanos();
    let mut e = Event::new(tenant.clone(), now, now);
    e.body = Some("x".repeat(100_000).into());
    while ingest.used() < LIMIT * 9 / 10 {
        s.engine.write_batch(&tenant, vec![e.clone(); 8]).unwrap();
    }
    let a = post(&s, OTLP, JSON, wide_resource(50_000, 100).as_bytes()).await;
    assert_eq!(a.status, 200, "{}", String::from_utf8_lossy(&a.body));
    // (The flush is counted a moment after it made the room.)
    assert!(s.engine.stats().segments >= 1);
}

/// One row of the table in docs/api/ingestion.md.
struct Row {
    /// Start of the row's first cell.
    cause: &'static str,
    ingest: u16,
    otlp: u16,
    retry: bool,
}

const fn row(cause: &'static str, ingest: u16, otlp: u16, retry: bool) -> Row {
    Row {
        cause,
        ingest,
        otlp,
        retry,
    }
}

/// The status decides: 408, 429 and 503 are worth repeating, and only they have
/// `Retry-After` and `"retryable": true`. This is what the StrataDB SDKs do
/// without a `retryable` in the body and what OTLP exporters do (which repeat
/// 429, 502, 503 and 504, but not 408).
fn check(a: &Answer, path: &str, r: &Row) {
    let status = if path == OTLP { r.otlp } else { r.ingest };
    let what = format!("{} on {path}: {}", r.cause, a.head);
    assert_eq!(a.status, status, "{what}");
    assert_eq!(a.retry_after().is_some(), r.retry, "{what}");
    let repeated: &[u16] = if path == OTLP {
        &[429, 502, 503, 504]
    } else {
        &[408, 429, 502, 503, 504]
    };
    assert_eq!(repeated.contains(&status), r.retry, "{what}");
    // OTLP errors after authentication are a `google.rpc.Status`.
    let login = matches!(status, 401 | 403) || r.cause.contains("logins");
    if path != OTLP || login {
        let v = a.json();
        assert_eq!(v["retryable"], r.retry, "{what}: {v}");
        assert!(v["error"].is_string() && v["message"].is_string(), "{v}");
    } else if status != 200 {
        let v = a.json();
        assert!(v["code"].is_u64() && v["message"].is_string(), "{v}");
    }
    let doc = include_str!("../../../docs/api/ingestion.md");
    let line = doc
        .lines()
        .find(|l| l.starts_with(&format!("| {}", r.cause)))
        .unwrap_or_else(|| panic!("no row `{}` in the table", r.cause));
    let cells: Vec<&str> = line.split('|').map(str::trim).collect();
    let cell = |n: u16| cells[2 + usize::from(path == OTLP)].starts_with(&n.to_string());
    assert!(cell(status), "{status}: {line}");
    assert!(
        cells[4].starts_with(if r.retry { "yes" } else { "no" }),
        "{line}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn status_retryable_and_retry_after_agree_for_every_refusal() {
    let event = json!({"body": "x"}).to_string();
    let logs = json!({"resourceLogs": [{"scopeLogs": [{"logRecords": [{"body": {"stringValue": "x"}}]}]}]})
        .to_string();
    let good = |path: &str| if path == OTLP { &logs } else { &event }.clone();
    let both = [NDJSON, OTLP];

    // Refused for what they are.
    let cfg = ServerConfig {
        max_body_bytes: 10_000,
        max_decompressed_bytes: 20_000,
        conn: ConnLimits {
            body_timeout: Duration::from_millis(200),
            ..ConnLimits::default()
        },
        ..ServerConfig::default()
    };
    let s = start(cfg, |_| {}).await;
    for path in both {
        let body = good(path);
        let a = send(&s, path, "sdb_x_y", JSON, body.as_bytes(), None).await;
        check(&a, path, &row("no valid token", 401, 401, false));
        let a = send(&s, path, &s.query_only, JSON, body.as_bytes(), None).await;
        check(
            &a,
            path,
            &row("token without the `ingest`", 403, 403, false),
        );
        let a = post(&s, path, JSON, &[b' '; 10_001]).await;
        check(
            &a,
            path,
            &row("body over `max_body_bytes`", 413, 413, false),
        );
        let a = send(&s, path, &s.rw, JSON, b"{", Some(500)).await;
        check(&a, path, &row("body not received in time", 408, 503, true));
        let gz = format!("{JSON}{GZIP}");
        let encoding = row("body that cannot be decoded", 400, 400, false);
        let a = post(&s, path, &gz, b"not gzip").await;
        check(&a, path, &encoding);
        let a = post(&s, path, &gz, &gzip(&[b' '; 20_001])).await;
        check(&a, path, &encoding);
        let br = format!("{JSON}Content-Encoding: br\r\n");
        check(&post(&s, path, &br, b"x").await, path, &encoding);
        let a = post(&s, path, JSON, b"{\"a\":").await;
        check(&a, path, &row("not JSON", 400, 400, false));
        let key = format!("{JSON}Idempotency-Key: has space\r\n");
        let a = post(&s, path, &key, body.as_bytes()).await;
        check(&a, path, &row("invalid `Idempotency-Key`", 400, 400, false));
        let key = format!("{JSON}Idempotency-Key: once\r\n");
        assert_eq!(
            post(&s, path, &key, body.as_bytes()).await.status,
            if path == OTLP { 409 } else { 200 }
        );
        let a = post(&s, path, &key, format!("{body} ").as_bytes()).await;
        check(
            &a,
            path,
            &row("`Idempotency-Key` used before", 409, 409, false),
        );
    }
    let none = row("no valid record", 422, 200, false);
    let a = post(&s, NDJSON, LINES, b"{\"ingest_time\":1}\n").await;
    check(&a, NDJSON, &none);
    assert_eq!(a.json()["rejected"], 1);
    let bad = json!({"resourceLogs": [{"scopeLogs": [{"logRecords": [{"traceId": "x"}]}]}]});
    let a = post(&s, OTLP, JSON, bad.to_string().as_bytes()).await;
    check(&a, OTLP, &none);
    assert_eq!(a.json()["partialSuccess"]["rejectedLogRecords"], "1");
    let empty = row("no record at all", 400, 200, false);
    check(&post(&s, NDJSON, LINES, b"\n").await, NDJSON, &empty);
    check(&post(&s, OTLP, JSON, b"{}").await, OTLP, &empty);
    let a = post(&s, OTLP, "Content-Type: text/plain\r\n", b"x").await;
    assert_eq!((a.status, a.retry_after()), (415, None));

    // Refused for the moment.
    let cfg = ServerConfig {
        max_concurrent_ingest: 0,
        auth_failures_per_sec: 0,
        auth_failures_per_client_per_sec: 0,
        ..ServerConfig::default()
    };
    let s = start(cfg, |_| {}).await;
    for path in both {
        let a = send(&s, path, "sdb_x_y", JSON, b"{}", None).await;
        check(&a, path, &row("too many failed logins", 429, 429, true));
        let a = post(&s, path, JSON, good(path).as_bytes()).await;
        check(&a, path, &row("too many ingest requests", 429, 429, true));
    }
    let s = start(ServerConfig::default(), |o| o.disk_reserve_bytes = u64::MAX).await;
    for path in both {
        let a = post(&s, path, JSON, good(path).as_bytes()).await;
        check(&a, path, &row("free disk space below", 429, 429, true));
    }

    // Quotas.
    let limited = |q: TenantQuota| ServerConfig {
        quotas: Quotas {
            default: q,
            ..Quotas::default()
        },
        ..ServerConfig::default()
    };
    let s = start(
        limited(TenantQuota {
            ingest_events_per_sec: Some(0.01),
            ingest_burst_events: Some(1.0),
            ..TenantQuota::default()
        }),
        |_| {},
    )
    .await;
    assert_eq!(post(&s, NDJSON, JSON, event.as_bytes()).await.status, 200);
    for path in both {
        let a = post(&s, path, JSON, good(path).as_bytes()).await;
        check(&a, path, &row("event rate quota", 429, 429, true));
        // One event in 100 s: a second would be too soon.
        assert!((2..=100).contains(&a.retry_after().unwrap()), "{}", a.head);
    }
    let two = json!([{"body": 1}, {"body": 2}]).to_string();
    let a = post(&s, NDJSON, JSON, two.as_bytes()).await;
    check(
        &a,
        NDJSON,
        &row("more events than the burst", 400, 400, false),
    );
    let s = start(
        limited(TenantQuota {
            storage_bytes: Some(1),
            ..TenantQuota::default()
        }),
        |_| {},
    )
    .await;
    assert_eq!(post(&s, NDJSON, JSON, event.as_bytes()).await.status, 200);
    for path in both {
        let a = post(&s, path, JSON, good(path).as_bytes()).await;
        check(&a, path, &row("storage quota", 429, 429, true));
    }

    // Memory: more than there is, or more than there is now.
    let (_root, ingest) = regions(1 << 20);
    let s = start(ServerConfig::default(), |o| {
        o.memory = Some(Arc::clone(&ingest))
    })
    .await;
    let large = json!({"a": "x".repeat(2 << 20)}).to_string();
    for path in both {
        let a = post(&s, path, JSON, large.as_bytes()).await;
        let r = row("more ingest memory than there is", 413, 413, false);
        check(&a, path, &r);
        let _all = Reservation::new(&ingest, 1 << 20, Duration::ZERO).unwrap();
        let a = post(&s, path, JSON, good(path).as_bytes()).await;
        check(&a, path, &row("ingest memory is full", 429, 429, true));
    }
}
